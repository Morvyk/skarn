//! The effects scenes of `--ui-preview` (effects contract §10.4, EFX.15): blur and opacity as the
//! display builds them, on the real renderer, over a wallpaper whose pattern is known.
//!
//! Every scene is the panel's host filled by a stand-in source (rectangles only: no text, no icon, so no
//! font gates its goldens) and painted by the scene code the display uses ([`Panel::scene`]), with the
//! display's [`BlurScene`] handing out the backdrops under `[panel.effects]` tables of a TOML text the
//! scene carries, so the surfaces are resolved by the real rules. What is beneath them is a wallpaper and
//! a window made of fills (a toplevel needs a Wayland client; the in-process tests of `effects` have
//! those). The blur is made by the real [`BlurContext`]: [`BlurContext::track`] and
//! [`BlurContext::execute`] run on the list before it is drawn, as `render_frame` runs them.
//!
//! Each render is checked three ways:
//!
//! * the **model**: what the backdrop must look like, pixel by pixel, is the CPU reference of the
//!   chain ([`crate::render::blur::reference`]) over what is beneath it at the same plan, then the look
//!   ([`look_reference`]) and the conversions of the working state; the surface's own fills go over it
//!   as the preview's model of blending has them (in the output's encoding, PQ included, a rule's
//!   opacity multiplying their alpha). What is beneath is read back from the same renderer drawing the list
//!   without the surface, so the model needs no hand-made picture of the wallpaper and the
//!   preview's own model of flat fills ([`crate::ui::preview::model`]) stays the judge of blending.
//!   Tolerances are those of the in-process tests: 2/255 in sRGB, 4e-3 in PQ;
//! * the **damage invariants**: a second idle render damages nothing and runs no job; a change of the
//!   surface's own content runs no job and damages inside the surface; a change beneath a blurred
//!   surface makes its backdrop damage exactly `(change ⊕ reach) ∩ shape` (§5.3, read from the
//!   backdrop elements before the tracker sees them) and runs one job per blurred surface that saw it,
//!   while the display's damage covers that and the change and stays inside their bounding box
//!   (Smithay's damage shaper merges rectangles into stripes that run a few pixels past a shape's
//!   edge); a change above the xray line runs no job and has no reach;
//! * the **goldens** of the SDR renders, cropped to the surfaces and a small margin
//!   (`tests/golden/effects`, [`super::golden`]).
//!
//! Scenes (§10.4's names): `effects-bar-xray` (the bar over a two-colour wallpaper split, `blur_size`
//! 30, a window half under it that the xray blur must not show), `effects-popup-real` (a popup over a
//! window over the wallpaper, with its shadow), `effects-stack` (two blurred cards, one over the
//! other), `effects-opacity` (a card at 0.5 over a gradient), `effects-edge` (a blurred card touching the
//! output's corner), `effects-look` (the default look and a neutral one over colour bars) and
//! `effects-rounded` (a card of 24 px corners).

use std::{
    collections::{BTreeMap, BTreeSet},
    error::Error,
    path::Path,
    rc::Rc,
    time::{Duration, Instant},
};

use smithay::{
    backend::renderer::{
        damage::OutputDamageTracker,
        element::{Element, Id},
        utils::CommitCounter,
        Color32F, Offscreen,
    },
    output::Output,
    utils::{Logical, Physical, Point, Rectangle, Scale, Size, Transform},
};

use super::{golden, write_png};
use crate::{
    backend::render_elements::SkarnRenderElement,
    color::{math, ImageDescription, OutputColorState},
    decor::{physical_rect, Decorations, DecorationsConfig, Rgba},
    effects::{
        backdrop::look_of,
        blurred::BlurScene,
        context::{BlurContext, ListSpec, RenderGpu},
        BlurParams, Effects, PanelKind,
    },
    panel::{
        host::{Band, OutputView, Place, ShadowStyle, ShellId, ShellSource, SurfaceSpec},
        theme::PanelTheme,
        Panel, StandIn,
    },
    render::{
        blur::{
            from_working, look_reference,
            plan::BlurPlan,
            reference::{blurred, Image as Scene},
            to_working, BlurLook,
        },
        VulkanRenderer, VulkanTexture,
    },
    ui::{
        kit::{layout::LayoutCx, paint::Painter, rect, widget_id, Frame, Rect, WidgetId},
        preview::{model, read, render, Pictures, PreviewOutput, Report},
    },
};

/// The output's name in the scenes.
const OUTPUT: &str = "PREVIEW-1";

/// What the display clears to.
const CLEAR: Color32F = Color32F::new(0.0, 0.0, 0.0, 1.0);

/// How far the model may be from the screen, in the output's encoding: two 8-bit steps in sRGB (the
/// readback of what is beneath is quantised, the chain's S is not), a little more in PQ.
fn tolerance(output: &PreviewOutput) -> f32 {
    if output.color.is_hdr() {
        4e-3
    } else {
        2.0 / 255.0
    }
}

/// The scene's `[decorations]`: a translucent bar and popups, so that the blur shows through what is
/// painted over it. The popups' alpha is the 40 % a blurred popup is held to at least.
const DECORATIONS: &str = "panel_background = \"#10203030\"\npanel_popup_background = \"#1a1d2166\"\n\
                           panel_card_hover = \"#ffffff40\"\n";

/// The wallpaper's, the window's and the cards' colours.
const RED: Rgba = Rgba::rgb(0xd0, 0x30, 0x30);
const BLUE: Rgba = Rgba::rgb(0x30, 0x40, 0xd0);
const TEAL: Rgba = Rgba::rgb(0x20, 0x88, 0x90);
const SAND: Rgba = Rgba::rgb(0xe0, 0xc0, 0x50);

/// The bar's three buttons, and where they are in the bar.
const BUTTONS: [WidgetId; 3] = [
    widget_id("fx-preview/button/0"),
    widget_id("fx-preview/button/1"),
    widget_id("fx-preview/button/2"),
];

fn button_rect(n: usize) -> Rect {
    rect(4 + 44 * n as i32, 3, 40, 40)
}

/*
 * The stand-in source
 */

/// What a surface of the source is.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Kind {
    /// The bar: a strip and three buttons.
    Bar,
    /// A card of this size and corner radius.
    Card { size: (i32, i32), radius: f32 },
}

/// The scenes' stand-in for the components: what each surface is, and whether its content is
/// marked (a change of its own to damage).
#[derive(Debug, Default)]
struct Source {
    /// The panel's colours (the kit's theme in a layout has no `bar` or `popup`).
    theme: std::cell::RefCell<PanelTheme>,
    kinds: std::cell::RefCell<BTreeMap<ShellId, Kind>>,
    revisions: std::cell::RefCell<BTreeMap<ShellId, u64>>,
    marked: std::cell::RefCell<BTreeSet<ShellId>>,
}

impl Source {
    fn kind(&self, id: ShellId) -> Kind {
        self.kinds.borrow().get(&id).copied().unwrap_or(Kind::Bar)
    }

    /// Flips the mark of `id`'s card: its content changes and nothing beneath it does.
    fn flip_mark(&self, id: ShellId) {
        let mut marked = self.marked.borrow_mut();
        if !marked.remove(&id) {
            marked.insert(id);
        }
        *self.revisions.borrow_mut().entry(id).or_default() += 1;
    }
}

impl ShellSource for Rc<Source> {
    fn size(&self, id: ShellId, _cx: &mut LayoutCx<'_, '_>) -> Size<i32, Logical> {
        match self.kind(id) {
            Kind::Bar => Size::default(),
            Kind::Card { size, .. } => size.into(),
        }
    }

    fn layout(&self, id: ShellId, size: Size<i32, Logical>, cx: &mut LayoutCx<'_, '_>) -> Frame {
        let mut frame = Frame::new(size);
        let theme = self.theme.borrow();
        match self.kind(id) {
            Kind::Bar => {
                frame.fill((widget_id("fx-preview/strip"), 0), frame.bounds(), theme.bar, [0.0; 4]);
                for (n, button) in BUTTONS.into_iter().enumerate() {
                    let colour = if cx.state.hover == Some(button) {
                        theme.card_hover
                    } else {
                        Rgba::rgba(0, 0, 0, 0)
                    };
                    frame.fill((button, 0), button_rect(n), colour, [4.0; 4]);
                    frame.hit(button, button_rect(n), smithay::input::pointer::CursorIcon::Pointer);
                }
            }
            Kind::Card { radius, .. } => {
                frame.fill(
                    (widget_id("fx-preview/card"), 0),
                    frame.bounds(),
                    theme.popup,
                    [radius; 4],
                );
                // Always there, so that flipping it changes one element and adds none.
                let colour = if self.marked.borrow().contains(&id) {
                    theme.accent
                } else {
                    theme.card_active
                };
                frame.fill(
                    (widget_id("fx-preview/mark"), 0),
                    rect(16, 16, 72, 20),
                    colour,
                    [4.0; 4],
                );
            }
        }
        frame
    }

    fn revision(&self, id: ShellId) -> u64 {
        self.revisions.borrow().get(&id).copied().unwrap_or(0)
    }
}

/*
 * What is beneath the surfaces
 */

/// A stand-in desktop layer: a frame at the output's origin and the painter that keeps its elements.
struct Stand {
    frame: Frame,
    painter: Painter,
}

impl Stand {
    fn new(frame: Frame) -> Stand {
        Stand {
            frame,
            painter: Painter::new(),
        }
    }

    /// The patch `n` (from 1) changes colour: one element changes, nothing else does. Returns where it
    /// is, as physical pixels at `scale`.
    fn recolour(&mut self, n: u8, colour: Rgba, scale: f64) -> Rectangle<i32, Physical> {
        let key = (widget_id("fx-preview/patch"), n);
        let mut at = Rect::default();
        for prim in &mut self.frame.prims {
            if let crate::ui::kit::Prim::Fill {
                key: found,
                rect,
                color,
                ..
            } = prim
            {
                if *found == key {
                    *color = colour;
                    at = *rect;
                }
            }
        }
        physical_rect(Point::default(), at, Scale::from(scale))
    }

    fn elements(
        &mut self,
        renderer: &mut VulkanRenderer,
        deco: &mut Decorations,
        output: &PreviewOutput,
    ) -> Vec<SkarnRenderElement> {
        self.painter.elements(
            &self.frame,
            (0, 0).into(),
            Scale::from(output.scale),
            renderer,
            deco,
            &Pictures::none(),
            &output.color,
        )
    }
}

/// `frame` with the opaque patch `n` (from 1) of `colour` at `at`: part of the scene from the start, because a
/// change that adds an element shifts every element behind it and damages them all, which is not what a
/// change beneath a surface is. [`Stand::recolour`] is the change.
fn patched(mut frame: Frame, n: u8, at: Rect, colour: Rgba) -> Frame {
    frame.fill((widget_id("fx-preview/patch"), n), at, colour, [0.0; 4]);
    frame
}

/// `n` fills of `colour(i)` across the output in columns of equal width (a gradient or bars).
fn columns(host: Size<i32, Logical>, id: WidgetId, n: u8, colour: impl Fn(u8) -> Rgba) -> Frame {
    let mut frame = Frame::new(host);
    for i in 0..n {
        let (x0, x1) = (
            host.w * i32::from(i) / i32::from(n),
            host.w * (i32::from(i) + 1) / i32::from(n),
        );
        frame.fill((id, i), rect(x0, 0, x1 - x0, host.h), colour(i), [0.0; 4]);
    }
    frame
}

/// Two opaque halves, red left and blue right.
fn split(host: Size<i32, Logical>) -> Frame {
    columns(
        host,
        widget_id("fx-preview/split"),
        2,
        |i| if i == 0 { RED } else { BLUE },
    )
}

/// Sixteen colour bars (eight colours, twice).
fn bars(host: Size<i32, Logical>) -> Frame {
    const BARS: [Rgba; 8] = [
        Rgba::rgb(0xe0, 0xe0, 0xe0),
        Rgba::rgb(0xe0, 0xe0, 0x20),
        Rgba::rgb(0x20, 0xe0, 0xe0),
        Rgba::rgb(0x20, 0xe0, 0x20),
        Rgba::rgb(0xe0, 0x20, 0xe0),
        Rgba::rgb(0xe0, 0x20, 0x20),
        Rgba::rgb(0x20, 0x20, 0xe0),
        Rgba::rgb(0x20, 0x20, 0x20),
    ];
    columns(host, widget_id("fx-preview/bars"), 16, |i| BARS[usize::from(i) % 8])
}

/// A horizontal gradient from orange to teal in 128 steps.
fn gradient(host: Size<i32, Logical>) -> Frame {
    columns(host, widget_id("fx-preview/ramp"), 128, |i| {
        let t = f32::from(i) / 127.0;
        let mix = |a: u8, b: u8| (f32::from(a) * (1.0 - t) + f32::from(b) * t).round() as u8;
        Rgba::rgb(mix(0xe8, 0x20), mix(0x90, 0x90), mix(0x30, 0xc0))
    })
}

/// Squares of 80 px in two blues with a pinkish one on every seventh: structure at every scale of
/// a blur.
fn checker(host: Size<i32, Logical>) -> Frame {
    let mut frame = Frame::new(host);
    let id = widget_id("fx-preview/checker");
    let (columns, rows) = ((host.w + 79) / 80, (host.h + 79) / 80);
    for row in 0..rows {
        for column in 0..columns {
            let n = (row * columns + column) as u8;
            let colour = if (row * columns + column) % 7 == 3 {
                Rgba::rgb(0xd0, 0x70, 0x90)
            } else if (row + column) % 2 == 0 {
                Rgba::rgb(0x28, 0x50, 0xa0)
            } else {
                Rgba::rgb(0xa8, 0xc0, 0xe8)
            };
            frame.fill((id, n), rect(column * 80, row * 80, 80, 80), colour, [0.0; 4]);
        }
    }
    frame
}

/// A window: a body of `colour` and a lighter title bar.
fn window(host: Size<i32, Logical>, at: Rect, colour: Rgba) -> Frame {
    let mut frame = Frame::new(host);
    let id = widget_id("fx-preview/window");
    frame.fill((id, 0), at, colour, [0.0; 4]);
    frame.fill(
        (id, 1),
        rect(at.loc.x, at.loc.y, at.size.w, 22),
        Rgba::rgb(
            colour.r.saturating_add(0x30),
            colour.g.saturating_add(0x30),
            colour.b.saturating_add(0x30),
        ),
        [0.0; 4],
    );
    frame
}

/*
 * The rig: the host, the context and the targets
 */

/// What goes into a list.
#[derive(Clone, Copy, Debug)]
struct Show {
    popup: bool,
    toast: bool,
    bar: bool,
    window: bool,
    /// Whether the surfaces ask for their backdrops.
    blur: bool,
}

impl Show {
    const ALL: Show = Show {
        popup: true,
        toast: true,
        bar: true,
        window: true,
        blur: true,
    };

    /// Only what is beneath every surface.
    const BENEATH: Show = Show {
        popup: false,
        toast: false,
        bar: false,
        window: true,
        blur: false,
    };

    /// Only the wallpaper (what an xray blur is made of).
    const WALLPAPER: Show = Show {
        window: false,
        ..Show::BENEATH
    };
}

/// A texture and the damage tracker that draws into it.
struct Target {
    texture: VulkanTexture,
    tracker: OutputDamageTracker,
}

impl Target {
    fn new(renderer: &mut VulkanRenderer, output: &PreviewOutput) -> Result<Target, Box<dyn Error>> {
        Ok(Target {
            texture: renderer.create_buffer(output.fourcc(), (output.size.w, output.size.h).into())?,
            tracker: OutputDamageTracker::new(output.size, Scale::from(output.scale), Transform::Normal),
        })
    }
}

/// What a render of the display's list did.
struct Shown {
    damage: Vec<Rectangle<i32, Physical>>,
    /// Whether anything was drawn at all.
    drawn: bool,
    /// Blur jobs that ran for it.
    jobs: u64,
}

struct Rig<'a> {
    output: &'a PreviewOutput,
    output_obj: Output,
    deco: Decorations,
    panel: Panel,
    source: Rc<Source>,
    effects: Effects,
    context: BlurContext,
    wall: Stand,
    window: Stand,
    shown: Target,
    plain: Target,
    now: Duration,
}

impl<'a> Rig<'a> {
    /// A rig for `output`: `toml` is the scene's config (`[blur]` and `[panel.effects.*]` tables, plus the
    /// [`DECORATIONS`] under `[decorations]`).
    fn new(
        renderer: &mut VulkanRenderer,
        output: &'a PreviewOutput,
        toml: &str,
        wall: Frame,
        window: Frame,
    ) -> Result<Rig<'a>, Box<dyn Error>> {
        let config = crate::config::parse(&format!("[panel]\nfloating = false\n[decorations]\n{DECORATIONS}\n{toml}"))
            .map_err(|err| format!("the scene's config does not parse: {err}"))?;
        let theme = PanelTheme::from_config(&config.decorations, &config.panel, 1);
        let effects = Effects::new(&config);
        let mut panel = Panel {
            theme: theme.clone(),
            ..Panel::default()
        };
        let source = Rc::new(Source {
            theme: std::cell::RefCell::new(theme),
            ..Source::default()
        });
        panel.stand_in = Some(StandIn(Box::new(source.clone())));
        panel.host.set_effects(effects.panel_rules());
        panel
            .host
            .set_output(OUTPUT, output.logical(), output.scale, OutputView::default());
        let mut deco = Decorations::new(&DecorationsConfig::default());
        // The preview may wait for the fonts; nothing here has text.
        deco.text_renderer();
        renderer.set_output_color(output.color);
        Ok(Rig {
            output,
            output_obj: output.output(OUTPUT, (0, 0).into()),
            deco,
            panel,
            source,
            effects,
            context: BlurContext::default(),
            wall: Stand::new(wall),
            window: Stand::new(window),
            shown: Target::new(renderer, output)?,
            plain: Target::new(renderer, output)?,
            now: Duration::from_secs(10),
        })
    }

    fn scale(&self) -> f64 {
        self.output.scale
    }

    /// The bar of the output.
    fn open_bar(&mut self) -> ShellId {
        let id = self.panel.host.open(SurfaceSpec::bar(OUTPUT), self.now);
        self.source.kinds.borrow_mut().insert(id, Kind::Bar);
        id
    }

    /// A card at `at` (logical) in `band` of `kind`, with its corners `radius` and a shadow when `shadow`.
    fn open_card(&mut self, band: Band, kind: PanelKind, at: Rect, radius: f32, shadow: bool) -> ShellId {
        let spec = SurfaceSpec {
            kind,
            shadow: shadow.then_some(ShadowStyle::POPUP),
            corner_radii: [radius; 4],
            ..SurfaceSpec::new(band, OUTPUT, Place::Fixed(at.loc))
        };
        let id = self.panel.host.open(spec, self.now);
        self.source.kinds.borrow_mut().insert(
            id,
            Kind::Card {
                size: (at.size.w, at.size.h),
                radius,
            },
        );
        id
    }

    /// Where surface `id` is (logical), and its frame.
    fn card(&self, id: ShellId) -> (Rect, &Frame) {
        let host = &self.panel.host;
        let loc = host.rect(id).expect("the surface is placed").loc;
        let frame = host.frame(id).expect("the surface is laid out");
        (Rect::new(loc, frame.size), frame)
    }

    /// The display's list for `show`, and where the elements below every window start.
    fn list(&mut self, renderer: &mut VulkanRenderer, show: Show) -> (Vec<SkarnRenderElement>, usize) {
        let output = self.output;
        let scale = Scale::from(output.scale);
        let spec = ListSpec {
            scale,
            size: output.size,
            color: output.color,
        };
        let mut blur = show
            .blur
            .then(|| BlurScene::new(&mut self.context, self.effects.blur(), spec));
        let mut shell = self.panel.scene(self.now, false).expect("the host has surfaces");
        shell.begin(&self.output_obj, renderer, &mut self.deco);
        let mut list = Vec::new();
        for (band, shows) in [
            (Band::Popup, show.popup),
            (Band::Toast, show.toast),
            (Band::Bar, show.bar),
        ] {
            if shows {
                list.extend(shell.band(
                    band,
                    &self.output_obj,
                    renderer,
                    &mut self.deco,
                    scale,
                    &output.color,
                    blur.as_mut(),
                ));
            }
        }
        shell.end(&self.output_obj, renderer, &mut self.deco);
        if show.window {
            list.extend(self.window.elements(renderer, &mut self.deco, output));
        }
        let xray_start = list.len();
        list.extend(self.wall.elements(renderer, &mut self.deco, output));
        (list, xray_start)
    }

    /// Draws the display's frame for `show` as `render_frame` does: the blur's two phases over the
    /// list, then the list through the damage tracker with a texture of `age`.
    fn present(&mut self, renderer: &mut VulkanRenderer, show: Show, age: usize) -> Result<Shown, Box<dyn Error>> {
        let (list, xray_start) = self.list(renderer, show);
        let jobs = self.context.stats().jobs;
        let at = Instant::now();
        self.context.track(&list, xray_start, CLEAR, at);
        let mut gpu = RenderGpu {
            renderer,
            color: self.output.color,
        };
        self.context.execute(&mut gpu, &list, CLEAR, at);
        let jobs = self.context.stats().jobs - jobs;
        let damage = render(renderer, &mut self.shown.tracker, &mut self.shown.texture, age, &list)?;
        Ok(Shown {
            drawn: damage.is_some(),
            damage: damage.unwrap_or_default(),
            jobs,
        })
    }

    /// What the last [`Rig::present`] left on the screen.
    fn screen(&self, renderer: &mut VulkanRenderer) -> Result<Vec<u8>, Box<dyn Error>> {
        read(renderer, &self.shown.texture, self.output.fourcc())
    }

    /// `show` drawn from scratch with no blur job of its own, read back: what is beneath a surface.
    fn beneath(&mut self, renderer: &mut VulkanRenderer, show: Show) -> Result<Pix, Box<dyn Error>> {
        // Its own context: what is drawn here must not move the display's cache or its damage.
        let shown = std::mem::take(&mut self.context);
        let (list, _) = self.list(renderer, show);
        // A list with backdrops needs its jobs run first; one without has none.
        if show.blur {
            let at = Instant::now();
            self.context.track(&list, list.len(), CLEAR, at);
            let mut gpu = RenderGpu {
                renderer,
                color: self.output.color,
            };
            self.context.execute(&mut gpu, &list, CLEAR, at);
        }
        self.plain.tracker =
            OutputDamageTracker::new(self.output.size, Scale::from(self.output.scale), Transform::Normal);
        let drawn = render(renderer, &mut self.plain.tracker, &mut self.plain.texture, 0, &list);
        self.context = shown;
        drawn?;
        let pixels = read(renderer, &self.plain.texture, self.output.fourcc())?;
        Ok(Pix::decode(self.output, &pixels))
    }

    /// The commit of every backdrop of the display's list as it stands: the mark a later
    /// [`Rig::backdrop_damage`] counts from.
    fn commits(&mut self, renderer: &mut VulkanRenderer) -> Vec<(Id, CommitCounter)> {
        let (list, _) = self.list(renderer, Show::ALL);
        list.iter()
            .filter(|element| matches!(element, SkarnRenderElement::Backdrop(_)))
            .map(|element| (element.id().clone(), element.current_commit()))
            .collect()
    }

    /// What the backdrops of the list damaged since `since` (output coordinates): the context's own
    /// damage, before the damage tracker shapes it.
    fn backdrop_damage(
        &mut self,
        renderer: &mut VulkanRenderer,
        since: &[(Id, CommitCounter)],
    ) -> Vec<Rectangle<i32, Physical>> {
        let scale = Scale::from(self.output.scale);
        let (list, _) = self.list(renderer, Show::ALL);
        let mut damage = Vec::new();
        for element in &list {
            if !matches!(element, SkarnRenderElement::Backdrop(_)) {
                continue;
            }
            let old = since
                .iter()
                .find(|(id, _)| id == element.id())
                .map(|(_, commit)| *commit);
            let geometry = element.geometry(scale);
            damage.extend(
                element
                    .damage_since(scale, old)
                    .into_iter()
                    .map(|rect| Rectangle::new(rect.loc + geometry.loc, rect.size)),
            );
        }
        damage
    }

    /// Time passes (nothing here animates: the host re-lays out what changed).
    fn advance(&mut self, by: Duration) {
        self.now += by;
    }

    /// The reach of the plan a surface's backdrop of `params` has at this scale, physical pixels.
    fn reach(&self, params: &BlurParams) -> i32 {
        BlurPlan::new(params.size, params.passes, self.scale()).reach as i32
    }

    /// The parameters a surface of `kind` is blurred with.
    fn params(&self, id: ShellId) -> BlurParams {
        self.panel.host.effects(id).expect("the surface is resolved").blur
    }
}

/*
 * The model
 */

/// A readback as floats in the output's encoding.
struct Pix {
    width: i32,
    rgb: Vec<[f32; 3]>,
}

impl Pix {
    fn decode(output: &PreviewOutput, pixels: &[u8]) -> Pix {
        let count = (output.size.w * output.size.h) as usize;
        let rgb = (0..count)
            .map(|i| {
                if output.color.is_hdr() {
                    let px = &pixels[i * 8..i * 8 + 8];
                    let half = |c: usize| f16_to_f32(u16::from_le_bytes([px[2 * c], px[2 * c + 1]]));
                    [half(0), half(1), half(2)]
                } else {
                    let px = &pixels[i * 4..i * 4 + 4];
                    [px[2], px[1], px[0]].map(|c| f32::from(c) / 255.0)
                }
            })
            .collect();
        Pix {
            width: output.size.w,
            rgb,
        }
    }

    fn at(&self, x: i32, y: i32) -> [f32; 3] {
        self.rgb[(y * self.width + x) as usize]
    }
}

/// Converts IEEE 754 binary16 bits to an `f32` (exact).
fn f16_to_f32(half: u16) -> f32 {
    let sign = u32::from(half & 0x8000) << 16;
    let exp = u32::from((half >> 10) & 0x1f);
    let mant = u32::from(half & 0x3ff);
    let bits = match exp {
        0 if mant == 0 => sign,
        0 => (mant as f32 * (1.0 / 16_777_216.0)).to_bits() | sign,
        0x1f => sign | 0x7f80_0000 | (mant << 13),
        _ => sign | ((exp + 112) << 23) | (mant << 13),
    };
    f32::from_bits(bits)
}

/// The CPU model of one backdrop: the reference chain over the scene beneath it, then the look.
struct Backdrop {
    /// The region of S, and the reference's result over it (working state).
    rs: Rectangle<i32, Physical>,
    blurred: Scene,
    look: BlurLook,
    color: OutputColorState,
}

impl Backdrop {
    /// The backdrop of `shape` (physical) for `params`, from the scene `beneath` as S holds it: working values
    /// (linear light) at output pixel `(x, y)`.
    fn new(
        output: &PreviewOutput,
        beneath: &dyn Fn(i32, i32) -> [f32; 3],
        shape: Rectangle<i32, Physical>,
        params: &BlurParams,
    ) -> Option<Backdrop> {
        let plan = BlurPlan::new(params.size, params.passes, output.scale);
        let rs = plan.input_region(shape, Rectangle::from_size(output.size))?;
        let scene = Scene::from_fn(rs.size.w as usize, rs.size.h as usize, |x, y| {
            beneath(rs.loc.x + x as i32, rs.loc.y + y as i32)
        });
        Some(Backdrop {
            rs,
            blurred: blurred(&scene, &plan),
            look: look_of(params),
            color: output.color,
        })
    }

    /// The backdrop at output pixel `(x, y)` as the composite writes it into S or the framebuffer's
    /// working value: the blur with the look.
    fn working(&self, x: i32, y: i32) -> [f32; 3] {
        let c = self
            .blurred
            .at((x - self.rs.loc.x) as usize, (y - self.rs.loc.y) as usize);
        look_reference(c, &self.look, (x as u32, y as u32))
    }

    /// The framebuffer's colour at output pixel `(x, y)`.
    fn at(&self, x: i32, y: i32) -> [f32; 3] {
        from_working(&self.color, self.working(x, y))
    }
}

/// `layer` (straight sRGB colour, its alpha times `opacity`) over `below` in the output's encoding, as
/// the preview's model of blending has it.
fn over(output: &PreviewOutput, below: [f32; 3], layer: Rgba, opacity: f32) -> [f32; 3] {
    let conversion = math::conversion(&ImageDescription::SDR_SRGB, &output.color);
    let premultiplied = layer.to_color32f().components().map(|c| c * opacity);
    let above = math::convert_pixel(&conversion, premultiplied);
    [0, 1, 2].map(|c| above[c] + below[c] * (1.0 - above[3]))
}

/// Where a pixel is relative to a rounded rectangle.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Side {
    Inside,
    Outside,
    /// Within a few pixels of the outline.
    Edge,
}

/// The signed distance from the centre of pixel `(x, y)` to the outline of `rect` with corner `radii`
/// (top-left, top-right, bottom-right, bottom-left): negative inside.
fn distance(rect: Rectangle<i32, Physical>, radii: [f32; 4], x: i32, y: i32) -> f32 {
    let half = (rect.size.w as f32 / 2.0, rect.size.h as f32 / 2.0);
    let centre = (rect.loc.x as f32 + half.0, rect.loc.y as f32 + half.1);
    let p = (x as f32 + 0.5 - centre.0, y as f32 + 0.5 - centre.1);
    let radius = match (p.0 < 0.0, p.1 < 0.0) {
        (true, true) => radii[0],
        (false, true) => radii[1],
        (false, false) => radii[2],
        (true, false) => radii[3],
    };
    let q = (p.0.abs() - (half.0 - radius), p.1.abs() - (half.1 - radius));
    (q.0.max(0.0).powi(2) + q.1.max(0.0).powi(2)).sqrt() + q.0.max(q.1).min(0.0) - radius
}

fn side(rect: Rectangle<i32, Physical>, radii: [f32; 4], x: i32, y: i32, margin: f32) -> Side {
    let d = distance(rect, radii, x, y);
    if d < -margin {
        Side::Inside
    } else if d > margin {
        Side::Outside
    } else {
        Side::Edge
    }
}

/// One blurred surface's part of a check.
struct Blurred {
    backdrop: Backdrop,
    /// The shape (physical), and its corner radii (physical).
    shape: Rectangle<i32, Physical>,
    radii: [f32; 4],
}

/// What a check found.
struct Probed {
    checked: usize,
    skipped: usize,
    worst: f32,
    at: (i32, i32),
}

/// A comparison of the screen with the model: the backdrops over what is beneath them, the surfaces'
/// own fills over both.
struct Probe<'a> {
    output: &'a PreviewOutput,
    screen: &'a Pix,
    /// What is on the screen beneath the surfaces (outside their shapes).
    beneath: &'a Pix,
    blurred: Vec<Blurred>,
    /// The frames in front of the blurred pictures, where they are (logical) and their opacity.
    fronts: Vec<(&'a Frame, Point<i32, Logical>, f32)>,
    /// Areas drawn by something this check does not model.
    skip: Vec<Rectangle<i32, Physical>>,
    /// The surfaces' own shadows, drawn over the blur and what is beneath around each card (the
    /// card's box, physical): none of a shadow is drawn under its card (`Prim::Shadow`'s hole).
    shadows: Vec<(Rectangle<i32, Physical>, ShadowStyle)>,
}

impl Probe<'_> {
    /// Compares every third pixel of `region` that the model knows.
    fn run(&self, region: Rectangle<i32, Physical>) -> Probed {
        let output = self.output;
        let pictures = Pictures::none();
        let mut found = Probed {
            checked: 0,
            skipped: 0,
            worst: 0.0,
            at: (0, 0),
        };
        let whole = Rectangle::from_size(output.size);
        let Some(region) = region.intersection(whole) else {
            return found;
        };
        let mut layers = Vec::new();
        for y in (region.loc.y..region.loc.y + region.size.h).step_by(3) {
            for x in (region.loc.x..region.loc.x + region.size.w).step_by(3) {
                let point = Point::<i32, Physical>::from((x, y));
                if self.skip.iter().any(|area| area.contains(point)) {
                    continue;
                }
                let mut colour = None;
                let mut known = true;
                for blurred in &self.blurred {
                    match side(blurred.shape, blurred.radii, x, y, 3.0) {
                        Side::Edge => known = false,
                        Side::Inside => colour = Some(blurred.backdrop.at(x, y)),
                        Side::Outside => {}
                    }
                }
                if !known {
                    found.skipped += 1;
                    continue;
                }
                let mut colour = colour.unwrap_or_else(|| self.beneath.at(x, y));
                for (card, style) in &self.shadows {
                    // A black blurred box in the output's encoding, as the shadow element draws it:
                    // outside the card only (a surface's shadow has the card's box for a hole).
                    let f = output.scale as f32;
                    let at = (x as f32 + 0.5, y as f32 + 0.5);
                    let hole = [
                        card.loc.x as f32,
                        card.loc.y as f32,
                        card.size.w as f32,
                        card.size.h as f32,
                    ];
                    let coverage = crate::render::shadow_coverage(
                        at,
                        [
                            card.loc.x as f32 + style.offset.0 as f32 * f,
                            card.loc.y as f32 + style.offset.1 as f32 * f,
                            card.size.w as f32,
                            card.size.h as f32,
                        ],
                        style.radii.map(|r| r * f),
                        style.blur * f,
                    ) * crate::render::outside_hole(at, hole, style.radii[0] * f);
                    for value in &mut colour {
                        *value *= 1.0 - coverage * f32::from(style.color.a) / 255.0;
                    }
                }
                let p = Point::from(((f64::from(x) + 0.5) / output.scale, (f64::from(y) + 0.5) / output.scale));
                for (frame, origin, opacity) in &self.fronts {
                    layers.clear();
                    if model(frame, *origin, p, &pictures, &mut layers).is_none() {
                        known = false;
                        break;
                    }
                    for layer in &layers {
                        colour = over(output, colour, *layer, *opacity);
                    }
                }
                if !known {
                    found.skipped += 1;
                    continue;
                }
                let got = self.screen.at(x, y);
                let worst = (0..3).map(|c| (got[c] - colour[c]).abs()).fold(0.0, f32::max);
                found.checked += 1;
                if worst > found.worst {
                    found.worst = worst;
                    found.at = (x, y);
                }
            }
        }
        found
    }
}

/// What S holds of a screen `pix` that was drawn into the framebuffer: its pixels in linear light.
fn working_of<'a>(output: &'a PreviewOutput, pix: &'a Pix) -> impl Fn(i32, i32) -> [f32; 3] + 'a {
    move |x, y| to_working(&output.color, &output.color.description, pix.at(x, y))
}

/// The blurred surface `id` of `rig` as a check's part: its backdrop from `source` (what the chain
/// reads), its shape and corners.
fn blurred_surface(rig: &Rig<'_>, id: ShellId, source: &dyn Fn(i32, i32) -> [f32; 3]) -> Option<Blurred> {
    let (card, _) = rig.card(id);
    let scale = Scale::from(rig.scale());
    let card = physical_rect(Point::default(), card, scale);
    let whole = Rectangle::from_size(rig.output.size);
    let shape = card.intersection(whole).filter(|shape| !shape.is_empty())?;
    let radii = rig
        .panel
        .host
        .spec(id)
        .map_or([0.0; 4], |spec| spec.corner_radii)
        .map(|radius| radius * rig.scale() as f32);
    Some(Blurred {
        backdrop: Backdrop::new(rig.output, source, shape, &rig.params(id))?,
        shape,
        // The display clips the corners only when the whole card is on the output.
        radii: if shape == card { radii } else { [0.0; 4] },
    })
}

/// Records a probe's findings as one check.
fn report_probe(report: &mut Report, name: &str, what: &str, output: &PreviewOutput, found: &Probed, least: usize) {
    report.check(
        &format!("{name}: {what}"),
        found.checked >= least && found.worst <= tolerance(output),
        format!(
            "{} pixels against the model, {} not modelled, worst {:.2}/255 at {:?}",
            found.checked,
            found.skipped,
            found.worst * 255.0,
            found.at
        ),
    );
}

/*
 * Damage
 */

/// `r` grown by `by` on every side.
fn grown(r: Rectangle<i32, Physical>, by: i32) -> Rectangle<i32, Physical> {
    Rectangle::new(
        (r.loc.x - by, r.loc.y - by).into(),
        (r.size.w + 2 * by, r.size.h + 2 * by).into(),
    )
}

/// `(change ⊕ reach) ∩ shape` for each of the shapes: what the backdrops of those shapes must have damaged
/// (contract §5.3).
fn expected_backdrop(
    change: Rectangle<i32, Physical>,
    reach: i32,
    shapes: &[Rectangle<i32, Physical>],
) -> Vec<Rectangle<i32, Physical>> {
    shapes
        .iter()
        .filter_map(|shape| grown(change, reach).intersection(*shape))
        .collect()
}

/// Whether two lists of rectangles cover the same pixels.
fn same_area(a: &[Rectangle<i32, Physical>], b: &[Rectangle<i32, Physical>]) -> bool {
    let empty = |rects: Vec<Rectangle<i32, Physical>>| rects.iter().all(|r| r.is_empty());
    empty(Rectangle::subtract_rects_many(a.iter().copied(), b.iter().copied()))
        && empty(Rectangle::subtract_rects_many(b.iter().copied(), a.iter().copied()))
}

/// How many pixels `rects` cover (they may overlap).
fn area(rects: &[Rectangle<i32, Physical>]) -> i64 {
    let mut disjoint: Vec<Rectangle<i32, Physical>> = Vec::new();
    for rect in rects {
        let mut pieces = vec![*rect];
        for taken in &disjoint {
            pieces = Rectangle::subtract_rects_many(pieces, [*taken]);
        }
        disjoint.extend(pieces);
    }
    disjoint.iter().map(|r| i64::from(r.size.w) * i64::from(r.size.h)).sum()
}

fn inside(damage: &[Rectangle<i32, Physical>], within: Rectangle<i32, Physical>) -> bool {
    damage.iter().all(|r| within.contains_rect(*r))
}

/// The idle checks every scene shares: nothing changed, so nothing is damaged and no job runs.
fn check_idle(
    renderer: &mut VulkanRenderer,
    rig: &mut Rig<'_>,
    name: &str,
    show: Show,
    report: &mut Report,
) -> Result<(), Box<dyn Error>> {
    let shown = rig.present(renderer, show, 1)?;
    report.check(
        &format!("{name}: idle second render"),
        !shown.drawn && shown.jobs == 0,
        format!("damage {:?}, {} jobs", shown.damage, shown.jobs),
    );
    Ok(())
}

/// One damage invariant of a change beneath the surfaces. `own` is what the backdrops of the list damaged
/// ([`Rig::backdrop_damage`]): exactly `backdrop` (`(change ⊕ reach) ∩ shape`, no more and no less). The
/// display's damage is what Smithay's tracker made of that and of the change itself, which it reshapes
/// (its damage shaper merges rectangles into stripes that can run past the shape's edge by a few pixels):
/// it covers all of `change` and `backdrop` and stays inside their bounding box. `jobs` jobs ran.
#[allow(clippy::too_many_arguments)]
fn check_damage(
    report: &mut Report,
    name: &str,
    shown: &Shown,
    own: &[Rectangle<i32, Physical>],
    backdrop: &[Rectangle<i32, Physical>],
    change: Rectangle<i32, Physical>,
    jobs: u64,
    detail: &str,
) {
    let empty = |rects: Vec<Rectangle<i32, Physical>>| rects.iter().all(|r| r.is_empty());
    let mut want = vec![change];
    want.extend(backdrop.iter().copied());
    let hull = want.iter().copied().reduce(Rectangle::merge).unwrap_or_default();
    let missing = !empty(Rectangle::subtract_rects_many(
        want.iter().copied(),
        shown.damage.iter().copied(),
    ));
    let beyond = !empty(Rectangle::subtract_rects_many(shown.damage.iter().copied(), [hull]));
    let exact = same_area(own, backdrop);
    let extra = area(&shown.damage) - area(&want);
    let rects = |rects: &[Rectangle<i32, Physical>]| {
        rects
            .iter()
            .map(|r| format!("{}x{}+{}+{}", r.size.w, r.size.h, r.loc.x, r.loc.y))
            .collect::<Vec<_>>()
            .join(" ")
    };
    let ok = shown.jobs == jobs && exact && !missing && !beyond;
    report.check(
        name,
        ok,
        format!(
            "backdrops {} px of {} expected, display {} px of {} ({detail}; {extra} px reshaped beyond), {} jobs{}",
            area(own),
            area(backdrop),
            area(&shown.damage),
            area(&want),
            shown.jobs,
            if ok {
                String::new()
            } else {
                format!(
                    "; backdrops [{}] expected [{}], display [{}]",
                    rects(own),
                    rects(backdrop),
                    rects(&shown.damage)
                )
            }
        ),
    );
}

/// The golden of the render `name` cropped to `crop` (logical, a margin is added).
fn check_golden(report: &mut Report, name: &str, output: &PreviewOutput, crop: &[Rect]) {
    let mut frame = Frame::new(output.logical());
    for (n, rect) in crop.iter().enumerate() {
        frame.fill(
            (widget_id("fx-preview/crop"), n as u8),
            *rect,
            Rgba::rgba(0, 0, 0, 0),
            [0.0; 4],
        );
    }
    golden::checked(report, name, output, &[(&frame, (0, 0).into())]);
}

/// Writes the screen as `<name>.png` (the SDR render's golden follows with [`check_golden`]).
fn write_screen(dir: &Path, name: &str, output: &PreviewOutput, pixels: &[u8]) -> Result<(), Box<dyn Error>> {
    let path = dir.join(format!("{name}.png"));
    write_png(&path, output, pixels)?;
    println!("wrote {}", path.display());
    Ok(())
}

/// A card's rectangle at `(x, y)` of `w` × `h`.
fn card_at(x: i32, y: i32, w: i32, h: i32) -> Rect {
    rect(x, y, w, h)
}

/*
 * The scenes
 */

/// The scenes at `output` (the one call [`super::run`] makes per scale and colour).
pub(crate) fn run(
    renderer: &mut VulkanRenderer,
    output: &PreviewOutput,
    dir: &Path,
    report: &mut Report,
) -> Result<(), Box<dyn Error>> {
    bar_xray(renderer, output, dir, report)?;
    popup_real(renderer, output, dir, report)?;
    stack(renderer, output, dir, report)?;
    opacity(renderer, output, dir, report)?;
    edge(renderer, output, dir, report)?;
    look(renderer, output, dir, report)?;
    rounded(renderer, output, dir, report)?;
    Ok(())
}

/// The bar over a two-colour wallpaper split with `blur_size` 30. A window stands half under the
/// bar: the bar's xray blur is made of the wallpaper alone, so it must not show.
fn bar_xray(
    renderer: &mut VulkanRenderer,
    output: &PreviewOutput,
    dir: &Path,
    report: &mut Report,
) -> Result<(), Box<dyn Error>> {
    let name = output.name("effects-bar-xray");
    let host = output.logical();
    let scene = patched(
        window(host, card_at(520, 560, 240, 130), SAND),
        1,
        card_at(650, 630, 60, 56),
        Rgba::rgb(0xc0, 0xa0, 0x40),
    );
    let wall = patched(split(host), 1, card_at(300, 640, 80, 60), Rgba::rgb(0x20, 0xa0, 0xa0));
    let mut rig = Rig::new(
        renderer,
        output,
        "[blur]\nsize = 30\nnoise = 0\n[panel.effects.bar]\nblur = true\n",
        wall,
        scene,
    )?;
    let bar = rig.open_bar();
    let first = rig.present(renderer, Show::ALL, 0)?;
    let pixels = rig.screen(renderer)?;
    let screen = Pix::decode(output, &pixels);
    let wallpaper = rig.beneath(renderer, Show::WALLPAPER)?;
    let full = rig.beneath(renderer, Show::BENEATH)?;
    let params = rig.params(bar);
    report.check(
        &format!("{name}: the bar is blurred by the rules, with xray"),
        rig.panel.host.effects(bar).is_some_and(|fx| fx.blurred()) && params.xray && params.size == 30.0,
        format!("{params:?}, {} jobs", first.jobs),
    );
    let blurred = blurred_surface(&rig, bar, &working_of(output, &wallpaper)).ok_or("the bar has a backdrop")?;
    let shape = blurred.shape;
    let (card, frame) = rig.card(bar);
    let probe = Probe {
        output,
        screen: &screen,
        beneath: &full,
        blurred: vec![blurred],
        fronts: vec![(frame, card.loc, 1.0)],
        skip: Vec::new(),
        shadows: Vec::new(),
    };
    // The bar and, above it, the window and the wallpaper as they are.
    let found = probe.run(grown(shape, (24.0 * output.scale) as i32));
    report_probe(report, &name, "pixels against the reference blur", output, &found, 500);
    // The window's lower edge is under the bar: the xray backdrop shows the wallpaper there.
    let under = Point::<i32, Physical>::from((
        (640.0 * output.scale) as i32,
        ((card.loc.y as f64 + 8.0) * output.scale) as i32,
    ));
    let sand = {
        let conversion = math::conversion(&ImageDescription::SDR_SRGB, &output.color);
        math::convert_pixel(&conversion, SAND.to_color32f().components())
    };
    let shown = screen.at(under.x, under.y);
    report.check(
        &format!("{name}: the window under the bar is not in its blur"),
        (0..3).map(|c| (shown[c] - sand[c]).abs()).fold(0.0, f32::max) > 0.1,
        format!("pixel {under:?} is {shown:.3?}, the window is {sand:.3?}"),
    );
    write_screen(dir, &name, output, &pixels)?;
    check_golden(report, &name, output, &[card_at(440, 540, 400, 180)]);

    // Idle.
    check_idle(renderer, &mut rig, &name, Show::ALL, report)?;
    // The pointer comes onto a button: the bar's own highlight changes, no job runs.
    rig.advance(Duration::from_millis(300));
    if let Some(state) = rig.panel.host.state_mut(bar) {
        state.hover = Some(BUTTONS[1]);
    }
    rig.panel.host.invalidate(bar);
    let shown = rig.present(renderer, Show::ALL, 1)?;
    let button = physical_rect(card.loc, grown_logical(button_rect(1), 1), Scale::from(output.scale));
    report.check(
        &format!("{name}: a hover over the blurred bar runs no job"),
        shown.jobs == 0 && !shown.damage.is_empty() && inside(&shown.damage, button),
        format!("damage {:?} within {button:?}, {} jobs", shown.damage, shown.jobs),
    );
    if let Some(state) = rig.panel.host.state_mut(bar) {
        state.hover = None;
    }
    rig.panel.host.invalidate(bar);
    rig.present(renderer, Show::ALL, 1)?;
    // A change in the wallpaper under the bar's top edge: its reach, clipped to the bar.
    let reach = rig.reach(&params);
    let since = rig.commits(renderer);
    let patch = rig.wall.recolour(1, Rgba::rgb(0xf0, 0xf0, 0x20), output.scale);
    let shown = rig.present(renderer, Show::ALL, 1)?;
    let own = rig.backdrop_damage(renderer, &since);
    check_damage(
        report,
        &format!("{name}: a change beneath damages (change + reach) within the bar"),
        &shown,
        &own,
        &expected_backdrop(patch, reach, &[shape]),
        patch,
        1,
        &format!("reach {reach}"),
    );
    // A change in the window, which is above the xray line: the bar's backdrop does not see it.
    let since = rig.commits(renderer);
    let patch = rig.window.recolour(1, Rgba::rgb(0x20, 0xc0, 0x20), output.scale);
    let shown = rig.present(renderer, Show::ALL, 1)?;
    let own = rig.backdrop_damage(renderer, &since);
    // The patch itself, and no reach: nothing blurred saw it. (What is under the bar's backdrop is drawn
    // again, which the backdrop's opaque area does not cull; that costs a little fill, never a job.)
    check_damage(
        report,
        &format!("{name}: a change in the window beneath the xray bar runs no job and has no reach"),
        &shown,
        &own,
        &[],
        patch,
        0,
        "the change alone",
    );
    Ok(())
}

/// `r` grown by `by` logical pixels.
fn grown_logical(r: Rect, by: i32) -> Rect {
    Rect::new(
        (r.loc.x - by, r.loc.y - by).into(),
        (r.size.w + 2 * by, r.size.h + 2 * by).into(),
    )
}

/// A popup over a window over the wallpaper, with the popups' shadow.
fn popup_real(
    renderer: &mut VulkanRenderer,
    output: &PreviewOutput,
    dir: &Path,
    report: &mut Report,
) -> Result<(), Box<dyn Error>> {
    let name = output.name("effects-popup-real");
    let host = output.logical();
    let scene = patched(
        window(host, card_at(240, 140, 480, 340), TEAL),
        1,
        card_at(600, 380, 50, 50),
        Rgba::rgb(0xf0, 0xa0, 0x20),
    );
    let mut rig = Rig::new(
        renderer,
        output,
        "[blur]\nsize = 16\nnoise = 0\n[panel.effects.popups]\nblur = true\n",
        checker(host),
        scene,
    )?;
    let popup = rig.open_card(Band::Popup, PanelKind::Launcher, card_at(560, 330, 260, 200), 8.0, true);
    let first = rig.present(renderer, Show::ALL, 0)?;
    let pixels = rig.screen(renderer)?;
    let screen = Pix::decode(output, &pixels);
    let beneath = rig.beneath(renderer, Show::BENEATH)?;
    report.check(
        &format!("{name}: the popup is blurred by the rules, one job"),
        rig.panel.host.effects(popup).is_some_and(|fx| fx.blurred()) && first.jobs == 1,
        format!("{} jobs", first.jobs),
    );
    let blurred = blurred_surface(&rig, popup, &working_of(output, &beneath)).ok_or("the popup has a backdrop")?;
    let shape = blurred.shape;
    let (card, frame) = rig.card(popup);
    let probe = Probe {
        output,
        screen: &screen,
        beneath: &beneath,
        blurred: vec![blurred],
        fronts: vec![(frame, card.loc, 1.0)],
        skip: Vec::new(),
        // The card's shadow is over what is around it, and not under the card.
        shadows: vec![(shape, ShadowStyle::POPUP)],
    };
    let found = probe.run(grown(shape, (24.0 * output.scale) as i32));
    report_probe(report, &name, "pixels against the reference blur", output, &found, 500);
    write_screen(dir, &name, output, &pixels)?;
    check_golden(report, &name, output, &[card_at(560, 330, 260, 200)]);

    check_idle(renderer, &mut rig, &name, Show::ALL, report)?;
    // Its own content changes (a mark appears): inside the popup, no job.
    rig.source.flip_mark(popup);
    let shown = rig.present(renderer, Show::ALL, 1)?;
    report.check(
        &format!("{name}: a change of the popup's own content runs no job"),
        shown.jobs == 0 && !shown.damage.is_empty() && inside(&shown.damage, shape),
        format!("damage {:?} within {shape:?}, {} jobs", shown.damage, shown.jobs),
    );
    // A change in the window beneath it.
    let params = rig.params(popup);
    let reach = rig.reach(&params);
    let since = rig.commits(renderer);
    let patch = rig.window.recolour(1, Rgba::rgb(0x40, 0x20, 0x90), output.scale);
    let shown = rig.present(renderer, Show::ALL, 1)?;
    let own = rig.backdrop_damage(renderer, &since);
    check_damage(
        report,
        &format!("{name}: a change beneath damages (change + reach) within the popup"),
        &shown,
        &own,
        &expected_backdrop(patch, reach, &[shape]),
        patch,
        1,
        &format!("reach {reach}"),
    );
    Ok(())
}

/// Two blurred cards, one over the other: the upper one blurs the lower one's backdrop too.
fn stack(
    renderer: &mut VulkanRenderer,
    output: &PreviewOutput,
    dir: &Path,
    report: &mut Report,
) -> Result<(), Box<dyn Error>> {
    let name = output.name("effects-stack");
    let host = output.logical();
    let mut rig = Rig::new(
        renderer,
        output,
        "[blur]\nsize = 12\nnoise = 0\n[panel.effects.toast]\nblur = true\n[panel.effects.launcher]\nblur = true\n",
        patched(checker(host), 1, card_at(440, 300, 50, 40), Rgba::rgb(0xd0, 0xd0, 0x30)),
        Frame::new(host),
    )?;
    let lower = rig.open_card(Band::Toast, PanelKind::Toast, card_at(360, 220, 220, 130), 8.0, false);
    let upper = rig.open_card(
        Band::Popup,
        PanelKind::Launcher,
        card_at(480, 290, 220, 130),
        8.0,
        false,
    );
    let first = rig.present(renderer, Show::ALL, 0)?;
    // The upper card's first picture was made before the lower one's was there to be seen: one more frame
    // makes it again (a finding of this scene; an idle frame after that damages nothing).
    let settle = rig.present(renderer, Show::ALL, 1)?;
    report.check(
        &format!("{name}: the stack settles within one more frame"),
        settle.jobs <= 1,
        format!(
            "{} jobs and {} px of damage after the first frame",
            settle.jobs,
            area(&settle.damage)
        ),
    );
    let pixels = rig.screen(renderer)?;
    let screen = Pix::decode(output, &pixels);
    // The lower card sees the wallpaper; the upper one sees the wallpaper with the lower card on it.
    let wallpaper = rig.beneath(renderer, Show::WALLPAPER)?;
    let with_lower = rig.beneath(
        renderer,
        Show {
            toast: true,
            blur: true,
            ..Show::BENEATH
        },
    )?;
    report.check(
        &format!("{name}: both cards are blurred, two jobs"),
        first.jobs == 2,
        format!("{} jobs", first.jobs),
    );
    let (lower_card, lower_frame) = rig.card(lower);
    let (upper_card, upper_frame) = rig.card(upper);
    let lower_blur =
        blurred_surface(&rig, lower, &working_of(output, &wallpaper)).ok_or("the lower card has a backdrop")?;
    // S under the upper card: the lower card (its backdrop, then its translucent fill blended in linear
    // light, as every element is drawn into S) over the wallpaper.
    let fill = rig.source.theme.borrow().popup;
    let fill_working = to_working(
        &output.color,
        &ImageDescription::SDR_SRGB,
        [fill.r, fill.g, fill.b].map(|c| f32::from(c) / 255.0),
    );
    let wallpaper_working = working_of(output, &wallpaper);
    let under_upper = |x: i32, y: i32| -> [f32; 3] {
        let under = wallpaper_working(x, y);
        // The card's rounded outline covers a pixel by how far inside its centre is (the clip's own
        // anti-aliasing); the backdrop and then the fill are drawn through it.
        let cover = (0.5 - distance(lower_blur.shape, lower_blur.radii, x, y)).clamp(0.0, 1.0);
        if cover == 0.0 {
            return under;
        }
        let backdrop = lower_blur.backdrop.working(x, y);
        let alpha = f32::from(fill.a) / 255.0 * cover;
        [0, 1, 2].map(|c| {
            let backed = under[c] * (1.0 - cover) + backdrop[c] * cover;
            backed * (1.0 - alpha) + fill_working[c] * alpha
        })
    };
    let upper_blur = blurred_surface(&rig, upper, &under_upper).ok_or("the upper card has a backdrop")?;
    let (lower_shape, upper_shape) = (lower_blur.shape, upper_blur.shape);
    let first_probe = Probe {
        output,
        screen: &screen,
        beneath: &wallpaper,
        blurred: vec![lower_blur],
        fronts: vec![(lower_frame, lower_card.loc, 1.0)],
        skip: vec![grown(upper_shape, 4)],
        shadows: Vec::new(),
    };
    let found = first_probe.run(lower_shape);
    report_probe(
        report,
        &name,
        "the lower card against the reference blur",
        output,
        &found,
        300,
    );
    let second_probe = Probe {
        output,
        screen: &screen,
        beneath: &with_lower,
        blurred: vec![upper_blur],
        fronts: vec![(upper_frame, upper_card.loc, 1.0)],
        skip: Vec::new(),
        shadows: Vec::new(),
    };
    let found = second_probe.run(upper_shape);
    report_probe(
        report,
        &name,
        "the upper card against the reference blur of the lower",
        output,
        &found,
        300,
    );
    write_screen(dir, &name, output, &pixels)?;
    check_golden(report, &name, output, &[lower_card, upper_card]);

    check_idle(renderer, &mut rig, &name, Show::ALL, report)?;
    // A change under both: the lower card's new backdrop is what the upper one blurs.
    let reach = rig.reach(&rig.params(lower));
    let since = rig.commits(renderer);
    let patch = rig.wall.recolour(1, Rgba::rgb(0x20, 0x20, 0x20), output.scale);
    let shown = rig.present(renderer, Show::ALL, 1)?;
    let own = rig.backdrop_damage(renderer, &since);
    let lower_damage = grown(patch, reach).intersection(lower_shape);
    let mut seen = vec![patch];
    seen.extend(lower_damage);
    let upper_damage = seen.iter().filter_map(|r| grown(*r, reach).intersection(upper_shape));
    let mut want: Vec<_> = lower_damage.into_iter().collect();
    want.extend(upper_damage);
    check_damage(
        report,
        &format!("{name}: a change beneath both damages each card's (change + reach), two jobs"),
        &shown,
        &own,
        &want,
        patch,
        2,
        &format!("reach {reach}"),
    );
    Ok(())
}

/// A card at 0.5 over a gradient, by the rule `opacity = 0.5`: the card's fill blends in the output's
/// encoding (PQ included, as `docs/HDR.md` says) and nothing is blurred.
fn opacity(
    renderer: &mut VulkanRenderer,
    output: &PreviewOutput,
    dir: &Path,
    report: &mut Report,
) -> Result<(), Box<dyn Error>> {
    let name = output.name("effects-opacity");
    let host = output.logical();
    let mut rig = Rig::new(
        renderer,
        output,
        "[panel.effects.popups]\nopacity = 0.5\n",
        gradient(host),
        Frame::new(host),
    )?;
    // A card of a strong colour, so that the half of it that shows is plain.
    rig.source.theme.borrow_mut().popup = Rgba::rgb(0x10, 0x14, 0x40);
    let card = rig.open_card(
        Band::Popup,
        PanelKind::Launcher,
        card_at(480, 260, 260, 150),
        8.0,
        false,
    );
    let shown = rig.present(renderer, Show::ALL, 0)?;
    let pixels = rig.screen(renderer)?;
    let screen = Pix::decode(output, &pixels);
    let beneath = rig.beneath(renderer, Show::BENEATH)?;
    let opacity = rig.panel.host.effects(card).map_or(1.0, |fx| fx.opacity());
    report.check(
        &format!("{name}: the rule gives the card 0.5, and nothing is blurred"),
        opacity == 0.5 && shown.jobs == 0,
        format!("opacity {opacity}, {} jobs", shown.jobs),
    );
    let (placed, frame) = rig.card(card);
    let shape = physical_rect(Point::default(), placed, Scale::from(output.scale));
    let probe = Probe {
        output,
        screen: &screen,
        beneath: &beneath,
        blurred: Vec::new(),
        fronts: vec![(frame, placed.loc, opacity)],
        skip: Vec::new(),
        shadows: Vec::new(),
    };
    let found = probe.run(grown(shape, (16.0 * output.scale) as i32));
    report_probe(
        report,
        &name,
        "pixels against the blend of the card at 0.5",
        output,
        &found,
        500,
    );
    // The blend is not the card and not the wallpaper: half way.
    let mid = Point::<i32, Physical>::from((shape.loc.x + shape.size.w / 2, shape.loc.y + shape.size.h / 2));
    let (blend, behind) = (screen.at(mid.x, mid.y), beneath.at(mid.x, mid.y));
    report.check(
        &format!("{name}: the card is translucent"),
        (0..3).map(|c| (blend[c] - behind[c]).abs()).fold(0.0, f32::max) > 0.05,
        format!("screen {blend:.3?} over {behind:.3?}"),
    );
    write_screen(dir, &name, output, &pixels)?;
    check_golden(report, &name, output, &[placed]);
    check_idle(renderer, &mut rig, &name, Show::ALL, report)?;
    Ok(())
}

/// A blurred card touching the output's corner: the blur is clamped to the output, never darkened
/// at the edge (the black-edge bug).
fn edge(
    renderer: &mut VulkanRenderer,
    output: &PreviewOutput,
    dir: &Path,
    report: &mut Report,
) -> Result<(), Box<dyn Error>> {
    let name = output.name("effects-edge");
    let host = output.logical();
    let mut rig = Rig::new(
        renderer,
        output,
        "[blur]\nsize = 24\nnoise = 0\n[panel.effects.popups]\nblur = true\n",
        patched(
            checker(host),
            1,
            card_at(200, 100, 100, 80),
            Rgba::rgb(0xd0, 0xd0, 0x30),
        ),
        Frame::new(host),
    )?;
    let card = rig.open_card(Band::Popup, PanelKind::Launcher, card_at(0, 0, 240, 150), 8.0, false);
    let first = rig.present(renderer, Show::ALL, 0)?;
    let pixels = rig.screen(renderer)?;
    let screen = Pix::decode(output, &pixels);
    let beneath = rig.beneath(renderer, Show::BENEATH)?;
    let blurred = blurred_surface(&rig, card, &working_of(output, &beneath)).ok_or("the card has a backdrop")?;
    let shape = blurred.shape;
    let (placed, frame) = rig.card(card);
    let probe = Probe {
        output,
        screen: &screen,
        beneath: &beneath,
        blurred: vec![blurred],
        fronts: vec![(frame, placed.loc, 1.0)],
        skip: Vec::new(),
        shadows: Vec::new(),
    };
    let found = probe.run(grown(shape, (16.0 * output.scale) as i32));
    report_probe(
        report,
        &name,
        "pixels against the reference blur, edge included",
        output,
        &found,
        500,
    );
    // The corner pixel itself is not black: the card's colour over a blur of what is there.
    let corner = screen.at(shape.loc.x + 1, shape.loc.y + 1);
    let model_corner = probe.blurred[0].backdrop.at(shape.loc.x + 1, shape.loc.y + 1);
    report.check(
        &format!("{name}: no halo at the output's corner"),
        (0..3).any(|c| corner[c] > 0.12) && (0..3).any(|c| model_corner[c] > 0.12),
        format!(
            "corner pixel {corner:.3?}, the reference {model_corner:.3?}, {} jobs",
            first.jobs
        ),
    );
    write_screen(dir, &name, output, &pixels)?;
    check_golden(report, &name, output, &[placed]);

    check_idle(renderer, &mut rig, &name, Show::ALL, report)?;
    let reach = rig.reach(&rig.params(card));
    let since = rig.commits(renderer);
    let patch = rig.wall.recolour(1, Rgba::rgb(0x20, 0x20, 0x20), output.scale);
    let shown = rig.present(renderer, Show::ALL, 1)?;
    let own = rig.backdrop_damage(renderer, &since);
    check_damage(
        report,
        &format!("{name}: a change beneath damages (change + reach) within the card"),
        &shown,
        &own,
        &expected_backdrop(patch, reach, &[shape]),
        patch,
        1,
        &format!("reach {reach}"),
    );
    Ok(())
}

/// The default look (the Hyprland look: brightness, contrast, vibrancy and grain) beside a neutral one,
/// over colour bars.
fn look(
    renderer: &mut VulkanRenderer,
    output: &PreviewOutput,
    dir: &Path,
    report: &mut Report,
) -> Result<(), Box<dyn Error>> {
    let name = output.name("effects-look");
    let host = output.logical();
    let mut rig = Rig::new(
        renderer,
        output,
        "[blur]\nsize = 10\n[panel.effects.launcher]\nblur = true\n[panel.effects.calendar]\nblur = true\n\
         blur_brightness = 1.0\nblur_contrast = 1.0\nblur_vibrancy = 0.0\nblur_noise = 0.0\n",
        bars(host),
        Frame::new(host),
    )?;
    let left = rig.open_card(
        Band::Popup,
        PanelKind::Launcher,
        card_at(340, 250, 190, 110),
        8.0,
        false,
    );
    let right = rig.open_card(
        Band::Popup,
        PanelKind::Calendar,
        card_at(570, 250, 190, 110),
        8.0,
        false,
    );
    rig.present(renderer, Show::ALL, 0)?;
    let pixels = rig.screen(renderer)?;
    let screen = Pix::decode(output, &pixels);
    let beneath = rig.beneath(renderer, Show::BENEATH)?;
    let (left_params, right_params) = (rig.params(left), rig.params(right));
    report.check(
        &format!("{name}: the defaults are the Hyprland look, the other card is neutral"),
        look_of(&left_params) != BlurLook::NEUTRAL
            && look_of(&left_params).noise > 0.0
            && look_of(&right_params)
                == BlurLook {
                    vibrancy_darkness: look_of(&right_params).vibrancy_darkness,
                    ..BlurLook::NEUTRAL
                },
        format!("{:?} and {:?}", look_of(&left_params), look_of(&right_params)),
    );
    for (what, id) in [("the default look", left), ("the neutral look", right)] {
        let blurred = blurred_surface(&rig, id, &working_of(output, &beneath)).ok_or("the card has a backdrop")?;
        let shape = blurred.shape;
        let (placed, frame) = rig.card(id);
        let probe = Probe {
            output,
            screen: &screen,
            beneath: &beneath,
            blurred: vec![blurred],
            fronts: vec![(frame, placed.loc, 1.0)],
            skip: Vec::new(),
            shadows: Vec::new(),
        };
        let found = probe.run(shape);
        report_probe(
            report,
            &name,
            &format!("{what} against the reference"),
            output,
            &found,
            300,
        );
    }
    write_screen(dir, &name, output, &pixels)?;
    check_golden(report, &name, output, &[rig.card(left).0, rig.card(right).0]);
    check_idle(renderer, &mut rig, &name, Show::ALL, report)?;
    Ok(())
}

/// A card of 24 px corners: the corners show what is beneath, unblurred.
fn rounded(
    renderer: &mut VulkanRenderer,
    output: &PreviewOutput,
    dir: &Path,
    report: &mut Report,
) -> Result<(), Box<dyn Error>> {
    let name = output.name("effects-rounded");
    let host = output.logical();
    let mut rig = Rig::new(
        renderer,
        output,
        "[blur]\nsize = 14\nnoise = 0\n[panel.effects.popups]\nblur = true\n",
        checker(host),
        Frame::new(host),
    )?;
    let card = rig.open_card(
        Band::Popup,
        PanelKind::Launcher,
        card_at(440, 250, 220, 150),
        24.0,
        false,
    );
    rig.present(renderer, Show::ALL, 0)?;
    let pixels = rig.screen(renderer)?;
    let screen = Pix::decode(output, &pixels);
    let beneath = rig.beneath(renderer, Show::BENEATH)?;
    let blurred = blurred_surface(&rig, card, &working_of(output, &beneath)).ok_or("the card has a backdrop")?;
    let (shape, radii) = (blurred.shape, blurred.radii);
    let (placed, frame) = rig.card(card);
    let probe = Probe {
        output,
        screen: &screen,
        beneath: &beneath,
        blurred: vec![blurred],
        fronts: vec![(frame, placed.loc, 1.0)],
        skip: Vec::new(),
        shadows: Vec::new(),
    };
    let found = probe.run(grown(shape, (12.0 * output.scale) as i32));
    report_probe(
        report,
        &name,
        "pixels against the reference blur, corners included",
        output,
        &found,
        500,
    );
    // Just outside the arc of each corner the wallpaper shows as it is.
    let step = (3.0 * output.scale).ceil() as i32;
    let corners = [
        (shape.loc.x + step, shape.loc.y + step),
        (shape.loc.x + shape.size.w - 1 - step, shape.loc.y + step),
        (shape.loc.x + step, shape.loc.y + shape.size.h - 1 - step),
        (
            shape.loc.x + shape.size.w - 1 - step,
            shape.loc.y + shape.size.h - 1 - step,
        ),
    ];
    let mut worst = 0.0f32;
    let mut outside = 0;
    for (x, y) in corners {
        if side(shape, radii, x, y, 3.0) == Side::Outside {
            outside += 1;
            let (got, want) = (screen.at(x, y), beneath.at(x, y));
            worst = worst.max((0..3).map(|c| (got[c] - want[c]).abs()).fold(0.0, f32::max));
        }
    }
    report.check(
        &format!("{name}: outside the rounded corners the wallpaper is unblurred"),
        outside == 4 && worst <= tolerance(output),
        format!("{outside} corners outside the arc, worst {:.2}/255", worst * 255.0),
    );
    write_screen(dir, &name, output, &pixels)?;
    check_golden(report, &name, output, &[placed]);
    check_idle(renderer, &mut rig, &name, Show::ALL, report)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rect(x: i32, y: i32, w: i32, h: i32) -> Rectangle<i32, Physical> {
        Rectangle::new((x, y).into(), (w, h).into())
    }

    #[test]
    fn damage_is_the_change_and_its_reach_inside_the_shape() {
        let shape = rect(0, 100, 200, 50);
        // A change above the shape, within reach of its top edge: the backdrop's share is the reach
        // clipped to the shape.
        let change = rect(20, 80, 40, 30);
        let backdrop = expected_backdrop(change, 10, &[shape]);
        assert_eq!(backdrop, vec![rect(10, 100, 60, 20)]);
        // The change straddles the shape's top: the part inside is covered twice, counted once.
        let mut want = vec![change];
        want.extend(backdrop);
        assert_eq!(area(&want), 40 * 30 + 60 * 20 - 40 * 10);
        assert!(same_area(&want, &[rect(20, 80, 40, 20), rect(10, 100, 60, 20)]));
        assert!(!same_area(&want, &[rect(20, 80, 40, 30)]));
        // A change too far away has no share.
        assert!(expected_backdrop(rect(20, 10, 40, 30), 10, &[shape]).is_empty());
    }

    #[test]
    fn rounded_rectangles_know_their_corners() {
        let r = rect(0, 0, 100, 60);
        assert_eq!(side(r, [20.0; 4], 50, 30, 3.0), Side::Inside);
        // The corner pixel is outside a 20 px arc, an unrounded one is on the shape.
        assert_eq!(side(r, [20.0; 4], 1, 1, 3.0), Side::Outside);
        assert_eq!(side(r, [0.0; 4], 4, 4, 3.0), Side::Inside);
        assert_eq!(side(r, [0.0; 4], 100, 30, 3.0), Side::Edge);
    }

    #[test]
    fn half_floats_decode() {
        assert_eq!(f16_to_f32(0x3c00), 1.0);
        assert_eq!(f16_to_f32(0xc000), -2.0);
        assert_eq!(f16_to_f32(0x0000), 0.0);
    }
}
