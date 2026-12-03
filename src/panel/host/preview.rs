//! The host's `--ui-preview` scenes (02 §17.3, contract A12): the non-modal host ([`ShellHost`])
//! filled by a stand-in source ([`Sample`]: a bar with three buttons, a clock and a progress line,
//! a popup with a text field, toasts), its bands painted by the scene code the display uses
//! ([`Panel::scene`]) on the real renderer, over the S1 preview's stand-in desktop, for the S1
//! preview's outputs (1, 1.5 and 2, into sRGB and FP16 PQ targets). The components' own scenes are
//! `src/panel/preview.rs`'s; the kit's menus, images, shapes, paragraphs (the secret field) and
//! widgets are `src/ui/preview.rs`'s.
//!
//! Each render is checked against the CPU model of its fills (text and edges excluded), one
//! element per primitive (and one for a surface's shadow), and written to
//! `<out-dir>/<scene>-<scale>x-<sdr|hdr>.png`:
//!
//! * **`host-bar`**: the bar over the desktop. The translucent strip blends over the desktop in the
//!   target's encoding; a column clear of widgets shows it on exactly the bottom `round(46 × s)`
//!   rows, its 1 px edge on the first, the desktop on the row above, and no seam at 1.5.
//! * **`host-damage`**: the damage the bar causes (no PNG of its own). A second idle paint damages
//!   nothing; the pointer moving from one button to the next damages those two; the wall clock set
//!   to the next minute (an override, as `set-wall-clock` sets it, which lays out every visible
//!   surface again) damages the clock only; the progress line reaching its next pixel, at the
//!   instant the source named ([`ShellSource::next_change`]), damages the line only.
//! * **`host-bar-floating`**: the default bar, a card 8 px in from the sides and the bottom with
//!   its border, its shadow and rounded corners: the shadow is the last element, the gap takes no
//!   pointer, the pixels match the model (the desktop in the gap, the shadow over it, the fill
//!   inside); an idle repaint damages nothing.
//! * **`host-popup`**: a popup with the popups' shadow above a bar button, faded in. Opening it
//!   damages the whole output once (every element behind it, the desktop's included, moves down
//!   the damage tracker's stack); the card is checked against the model, the shadow against
//!   [`shadow_coverage`] at the middle of its box's right edge and 3σ out, where it is gone; an
//!   idle repaint damages nothing.
//! * **`host-toasts`**: three toasts stacked by [`ToastStack`] above the bar, each with the
//!   toasts' shadow: newest nearest the bar, 5 px above it and 10 px from the right edge, 8 px
//!   apart; an idle repaint damages nothing.
//! * **`host-fullscreen`**: a fullscreen stand-in window: no bar, no toasts (their bands draw
//!   nothing) and the window's colour down to the output's bottom edge; a popup opened then is
//!   drawn over the window.
//!
//! Each scene prints the time its first layout and paint took (02 §16).

use std::{
    cell::RefCell,
    collections::BTreeMap,
    error::Error,
    path::Path,
    rc::Rc,
    time::{Duration, Instant},
};

use smithay::{
    backend::renderer::{damage::OutputDamageTracker, Offscreen},
    input::pointer::CursorIcon,
    output::Output,
    utils::{Logical, Physical, Point, Rectangle, Scale, Size, Transform},
};

use super::{
    place::ToastStack, Band, CrossAlign, Dismiss, Edge, OutputView, Place, ShadowStyle, ShellId, ShellSource,
    SurfaceSpec,
};
use crate::{
    backend::render_elements::SkarnRenderElement,
    decor::{physical_rect, Decorations, DecorationsConfig, Rgba},
    panel::{config::PanelConfig, theme::PanelTheme, Panel, StandIn},
    render::{shadow_coverage, ShadowParams, VulkanRenderer},
    ui::{
        kit::{
            grow,
            layout::LayoutCx,
            paint::Painter,
            rect,
            time::{OverrideBase, Quantised, Transition, WallClock, WallClockOverride},
            widget_id,
            widgets::{progress::progress, Ctx},
            Align, Frame, Prim, Rect, TextStyle, WidgetId,
        },
        preview::{
            backdrop, check_pixels, matches_pixel, model, read, render, write_png, Damage, Pictures, PreviewOutput,
            Report,
        },
    },
};

/// The output's name in the scenes.
const OUTPUT: &str = "PREVIEW-1";

/// The bar's three buttons.
const BUTTONS: [WidgetId; 3] = [
    widget_id("host-preview/button/0"),
    widget_id("host-preview/button/1"),
    widget_id("host-preview/button/2"),
];
/// The bar's clock, at its right end.
const CLOCK: WidgetId = widget_id("host-preview/clock");
/// The bar's progress line, in its middle.
const LINE: WidgetId = widget_id("host-preview/line");
/// The popup's text field.
const FIELD: WidgetId = widget_id("host-preview/field");

/// The progress line's width and how long it takes to fill.
const LINE_WIDTH: i32 = 300;
const LINE_TIME: Duration = Duration::from_secs(4);

/// The popup's and a toast's size.
const POPUP_SIZE: (i32, i32) = (300, 200);
const TOAST_SIZE: (i32, i32) = (380, 90);

/// The fullscreen stand-in window's colour.
const WINDOW: Rgba = Rgba::rgb(0xa0, 0x30, 0x50);

/// Where the bar's button `n` is in the bar.
fn button_rect(n: usize) -> Rect {
    rect(4 + 44 * n as i32, 3, 40, 40)
}

/// Where the clock is in a bar `width` wide.
fn clock_rect(width: i32) -> Rect {
    rect(width - 84, 3, 80, 40)
}

/// Where the progress line is in a bar `width` wide.
fn line_rect(width: i32) -> Rect {
    rect(width / 2 - LINE_WIDTH / 2, 21, LINE_WIDTH, 4)
}

/// The wall clock of a scene, stood still at `unix_ms` (UTC), as `set-wall-clock` with `frozen`
/// sets it; what the bar's clock shows then.
fn clock_text(clock: &mut WallClock, unix_ms: i64, now: Duration) -> String {
    let set = WallClockOverride {
        base: OverrideBase::Absolute { unix_ms },
        utc_offset_s: 0,
        frozen: true,
    };
    clock.set_override(Some(set), now);
    clock.now(now).local().format("%H:%M").to_string()
}

/// 2026-09-27 12:34:30 UTC.
const WALL_MS: i64 = 1_790_512_470_000;

/*
 * The stand-in source
 */

/// What a surface of the [`Sample`] is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Bar,
    Popup,
    /// Toast `n` (its text).
    Toast(usize),
}

/// The scenes' stand-in for the components: what each surface is, the clock's text and when the
/// bar's progress line started.
#[derive(Debug)]
struct Sample {
    kinds: RefCell<BTreeMap<ShellId, Kind>>,
    revisions: RefCell<BTreeMap<ShellId, u64>>,
    clock: RefCell<String>,
    /// When the progress line started filling (monotonic).
    line_start: Duration,
}

impl Sample {
    fn new(clock: String, line_start: Duration) -> Sample {
        Sample {
            kinds: RefCell::default(),
            revisions: RefCell::default(),
            clock: RefCell::new(clock),
            line_start,
        }
    }

    fn kind(&self, id: ShellId) -> Kind {
        self.kinds.borrow().get(&id).copied().unwrap_or(Kind::Bar)
    }

    fn set(&self, id: ShellId, kind: Kind) {
        self.kinds.borrow_mut().insert(id, kind);
    }

    /// The clock shows `text` from now on (the bar `bar` changed).
    fn set_clock(&self, bar: ShellId, text: String) {
        *self.clock.borrow_mut() = text;
        *self.revisions.borrow_mut().entry(bar).or_default() += 1;
    }

    /// How far the progress line is at `now` (0 to 1).
    fn line(&self, now: Duration) -> f32 {
        (now.saturating_sub(self.line_start).as_secs_f32() / LINE_TIME.as_secs_f32()).clamp(0.0, 1.0)
    }
}

impl ShellSource for Rc<Sample> {
    fn size(&self, id: ShellId, _cx: &mut LayoutCx<'_, '_>) -> Size<i32, Logical> {
        match self.kind(id) {
            Kind::Bar => Size::default(),
            Kind::Popup => POPUP_SIZE.into(),
            Kind::Toast(_) => TOAST_SIZE.into(),
        }
    }

    fn layout(&self, id: ShellId, size: Size<i32, Logical>, cx: &mut LayoutCx<'_, '_>) -> Frame {
        let mut frame = Frame::new(size);
        let theme = cx.theme;
        let font = theme.font(TextStyle::Body);
        match self.kind(id) {
            Kind::Bar => {
                for (n, button) in BUTTONS.into_iter().enumerate() {
                    let colour = if cx.state.hover == Some(button) {
                        theme.hover
                    } else {
                        Rgba::rgba(0, 0, 0, 0)
                    };
                    frame.fill((button, 0), button_rect(n), colour, [4.0; 4]);
                    frame.hit(button, button_rect(n), CursorIcon::Pointer);
                }
                let ctx = Ctx { theme, state: cx.state };
                progress(
                    &mut frame,
                    &ctx,
                    LINE,
                    line_rect(size.w),
                    self.line(cx.now),
                    theme.accent,
                );
                let clock = clock_rect(size.w);
                frame.text((CLOCK, 0), clock, &self.clock.borrow(), font, theme.text, Align::Centre);
                frame.hit(CLOCK, clock, CursorIcon::Pointer);
            }
            Kind::Popup => {
                frame.fill(
                    (widget_id("host-preview/popup"), 0),
                    frame.bounds(),
                    theme.card,
                    [8.0; 4],
                );
                let field = rect(12, 12, size.w - 24, 32);
                frame.fill((FIELD, 0), field, theme.tile, [4.0; 4]);
                frame.text((FIELD, 1), field, "text", font, theme.text, Align::Start);
                frame.hit(FIELD, field, CursorIcon::Text);
                frame.text_stop(FIELD, field);
            }
            Kind::Toast(n) => {
                let card = widget_id(&format!("host-preview/toast/{n}"));
                frame.fill((card, 0), frame.bounds(), theme.card, [8.0; 4]);
                let text = format!("Toast {}", n + 1);
                frame.text(
                    (card, 1),
                    rect(16, 16, size.w - 32, 24),
                    &text,
                    font,
                    theme.text,
                    Align::Start,
                );
            }
        }
        frame
    }

    fn revision(&self, id: ShellId) -> u64 {
        self.revisions.borrow().get(&id).copied().unwrap_or(0)
    }

    /// The bar changes when its progress line reaches its next pixel.
    fn next_change(&self, id: ShellId, now: Duration, _scale: f64) -> Option<Duration> {
        if self.kind(id) != Kind::Bar {
            return None;
        }
        let quantised = Quantised {
            px_per_unit: LINE_WIDTH as f32,
        };
        quantised.next_change(|at| self.line(at), now, self.line_start + LINE_TIME)
    }
}

/*
 * A scene
 */

/// The host on one output with the [`Sample`] standing in for the components.
struct HostScene {
    panel: Panel,
    sample: Rc<Sample>,
    output: Output,
    size: Size<i32, Logical>,
    scale: f64,
    bar: ShellId,
    now: Duration,
}

/// A paint of the host's bands, front to back.
struct Painted {
    popup: Vec<SkarnRenderElement>,
    toast: Vec<SkarnRenderElement>,
    bar: Vec<SkarnRenderElement>,
}

impl Painted {
    /// Every band's elements in front of `behind`'s.
    fn over(self, behind: Vec<SkarnRenderElement>) -> Vec<SkarnRenderElement> {
        let mut elements = self.popup;
        elements.extend(self.toast);
        elements.extend(self.bar);
        elements.extend(behind);
        elements
    }
}

impl HostScene {
    /// A docked bar on `output`, the clock showing `clock`, the progress line started at
    /// `line_start` (the scene starts at 10 s).
    fn new(decorations: &DecorationsConfig, output: &PreviewOutput, clock: String, line_start: Duration) -> HostScene {
        let docked = PanelConfig {
            floating: false,
            ..PanelConfig::default()
        };
        HostScene::with_config(decorations, &docked, output, clock, line_start)
    }

    /// [`HostScene::new`] with the bar of `config`.
    fn with_config(
        decorations: &DecorationsConfig,
        config: &PanelConfig,
        output: &PreviewOutput,
        clock: String,
        line_start: Duration,
    ) -> HostScene {
        let now = Duration::from_secs(10);
        let mut panel = Panel {
            theme: PanelTheme::from_config(decorations, config, 1),
            ..Panel::default()
        };
        let sample = Rc::new(Sample::new(clock, line_start));
        panel.stand_in = Some(StandIn(Box::new(sample.clone())));
        let size = output.logical();
        panel.host.set_output(OUTPUT, size, output.scale, OutputView::default());
        let bar = panel.host.open(SurfaceSpec::bar(OUTPUT), now);
        sample.set(bar, Kind::Bar);
        HostScene {
            panel,
            sample,
            output: output.output(OUTPUT, (0, 0).into()),
            size,
            scale: output.scale,
            bar,
            now,
        }
    }

    /// The output shows `view` (a fullscreen window).
    fn view(&mut self, view: OutputView) {
        self.panel.host.set_output(OUTPUT, self.size, self.scale, view);
    }

    /// Lays out every surface that shows and changed, as input does before it acts.
    fn layout(&mut self, deco: &mut Decorations) {
        let panel = &mut self.panel;
        panel
            .host
            .ensure_layouts(&self.sample, deco, &panel.theme, self.now, &mut panel.stats);
    }

    /// Paints the bands at the scene's time, as the display's element list has them.
    fn paint(&mut self, renderer: &mut VulkanRenderer, deco: &mut Decorations, output: &PreviewOutput) -> Painted {
        let scale = Scale::from(self.scale);
        let mut shell = self.panel.scene(self.now, false).expect("the host has surfaces");
        let mut band = |band: Band| shell.band(band, &self.output, renderer, deco, scale, &output.color, None);
        Painted {
            popup: band(Band::Popup),
            toast: band(Band::Toast),
            bar: band(Band::Bar),
        }
    }

    /// Surface `id`'s frame and where it is on the output.
    fn layer(&self, id: ShellId) -> (&Frame, Point<i32, Logical>) {
        let frame = self.panel.host.frame(id).expect("the surface is laid out");
        (frame, self.panel.host.rect(id).expect("the surface is placed").loc)
    }

    /// Where the bar's `widget` is on the output.
    fn widget(&self, widget: WidgetId) -> Rect {
        self.panel
            .host
            .widget_rect(self.bar, widget)
            .expect("the widget is drawn")
    }

    /// The pointer is over `widget` of the bar (or over nothing).
    fn hover(&mut self, widget: Option<WidgetId>) {
        if let Some(state) = self.panel.host.state_mut(self.bar) {
            state.hover = widget;
        }
    }

    /// Opens a popup with the popups' shadow and fade above bar button `n`, and moves the scene's
    /// time past the fade.
    fn open_popup(&mut self, n: usize) -> ShellId {
        let anchor = self.widget(BUTTONS[n]);
        let spec = SurfaceSpec {
            shadow: Some(ShadowStyle::POPUP),
            animation: Some(Transition::POPUP),
            ..SurfaceSpec::new(
                Band::Popup,
                OUTPUT,
                Place::Anchored {
                    anchor,
                    edge: Edge::Above,
                    gap: 5,
                    align: CrossAlign::Centre,
                },
            )
        };
        let id = self.panel.host.open(spec, self.now);
        self.sample.set(id, Kind::Popup);
        self.now += Transition::POPUP.duration() + Duration::from_millis(1);
        id
    }
}

/// `frame` with the shadow `style` of its whole card behind it: what the model needs to leave the
/// shadow's reach alone (the host paints the shadow; the source's frame has none).
fn with_shadow(frame: &Frame, style: ShadowStyle) -> Frame {
    let mut modelled = Frame::new(frame.size);
    modelled.prims.push(Prim::Shadow {
        key: (widget_id("host-preview/shadow"), 0),
        rect: frame.bounds(),
        radii: style.radii,
        blur: style.blur,
        spread: style.spread,
        offset: style.offset,
        color: style.color,
        clip: None,
        hole: Some(style.radii[0]),
    });
    modelled.prims.extend(frame.prims.iter().cloned());
    modelled
}

/// The shadow `style` of the card at `card` (output-local) as the painter draws it at `scale`:
/// its box and blur in physical pixels.
fn shadow_params(card: Rect, style: ShadowStyle, scale: f64) -> ShadowParams {
    let px = |v: f64| (v * scale).round() as i32;
    let grow = px(f64::from(style.spread));
    let card = physical_rect(Point::default(), card, Scale::from(scale));
    let rect = Rectangle::new(
        card.loc
            + Point::from((
                px(f64::from(style.offset.0)) - grow,
                px(f64::from(style.offset.1)) - grow,
            )),
        (card.size.w + 2 * grow, card.size.h + 2 * grow).into(),
    );
    ShadowParams {
        rect,
        radii: style
            .radii
            .map(|radius| (f64::from(radius) * scale) as f32 + grow as f32),
        sigma: (f64::from(style.blur) * scale) as f32,
        color: style.color.to_color32f(),
        hole: Some((card, (f64::from(style.radii[0]) * scale) as f32)),
    }
}

/// Whether `damage` is not empty and lies within `areas`, and each of `touched` got some of it.
fn damaged_within(damage: &Damage, areas: &[Rectangle<i32, Physical>], touched: &[Rectangle<i32, Physical>]) -> bool {
    !damage.is_empty()
        && damage.iter().all(|r| areas.iter().any(|area| area.contains_rect(*r)))
        && touched.iter().all(|area| damage.iter().any(|r| r.overlaps(*area)))
}

/// Physical `r` grown by a pixel for rounding, from logical `r` at `scale`.
fn physical(r: Rect, scale: f64) -> Rectangle<i32, Physical> {
    physical_rect(Point::default(), grow(r, 1), Scale::from(scale))
}

/// Checks the shadow of the card at `card` against its model: the middle of its box's right edge
/// is darkened as [`shadow_coverage`] says, 3σ out the desktop (`behind`) shows as it is.
#[allow(clippy::too_many_arguments)]
fn check_shadow(
    name: &str,
    output: &PreviewOutput,
    pixels: &[u8],
    card: Rect,
    style: ShadowStyle,
    behind: &[(&Frame, Point<i32, Logical>)],
    report: &mut Report,
) {
    let shadow = shadow_params(card, style, output.scale);
    let edge = shadow.rect.loc.x + shadow.rect.size.w;
    let y = shadow.rect.loc.y + shadow.rect.size.h / 2;
    let reach = (3.0 * shadow.sigma).ceil() as i32;
    let pictures = Pictures::none();
    let mut failures = Vec::new();
    let mut coverages = Vec::new();
    for x in [edge, edge + reach] {
        let centre = (x as f32 + 0.5, y as f32 + 0.5);
        let r = shadow.rect;
        let coverage = shadow_coverage(
            centre,
            [r.loc.x as f32, r.loc.y as f32, r.size.w as f32, r.size.h as f32],
            shadow.radii,
            shadow.sigma,
        );
        coverages.push(coverage);
        let point = Point::from((f64::from(centre.0) / output.scale, f64::from(centre.1) / output.scale));
        let mut layers = Vec::new();
        let known = behind
            .iter()
            .try_for_each(|(frame, origin)| model(frame, *origin, point, &pictures, &mut layers));
        if known.is_none() {
            failures.push(format!("the model does not know ({x}, {y})"));
            continue;
        }
        let alpha = (f32::from(style.color.a) * coverage).round() as u8;
        layers.push(Rgba::rgba(style.color.r, style.color.g, style.color.b, alpha));
        if let Err(err) = matches_pixel(output, pixels, (x, y), &layers) {
            failures.push(err);
        }
    }
    report.check(
        &format!("{name}: the shadow at its edge and 3σ out"),
        failures.is_empty() && coverages[0] > 0.3 && coverages[1] < 0.01,
        format!("coverage {coverages:?} {failures:?}"),
    );
}

/// Everything a scene renders into.
struct Target {
    texture: crate::render::VulkanTexture,
    tracker: OutputDamageTracker,
}

impl Target {
    fn new(renderer: &mut VulkanRenderer, output: &PreviewOutput) -> Result<Target, Box<dyn Error>> {
        renderer.set_output_color(output.color);
        Ok(Target {
            texture: renderer.create_buffer(output.fourcc(), (output.size.w, output.size.h).into())?,
            tracker: OutputDamageTracker::new(output.size, Scale::from(output.scale), Transform::Normal),
        })
    }

    /// Renders `elements` over what the texture held (age 1); `age` 0 draws all of it.
    fn render(
        &mut self,
        renderer: &mut VulkanRenderer,
        age: usize,
        elements: &[SkarnRenderElement],
    ) -> Result<Damage, Box<dyn Error>> {
        Ok(render(renderer, &mut self.tracker, &mut self.texture, age, elements)?.unwrap_or_default())
    }

    /// Reads the texture back and writes it as `<name>.png` into `dir`.
    fn write(
        &self,
        renderer: &mut VulkanRenderer,
        output: &PreviewOutput,
        dir: &Path,
        name: &str,
    ) -> Result<Vec<u8>, Box<dyn Error>> {
        let pixels = read(renderer, &self.texture, output.fourcc())?;
        let path = dir.join(format!("{name}.png"));
        write_png(&path, output, &pixels)?;
        println!("wrote {}", path.display());
        Ok(pixels)
    }
}

/// The decorations of a scene, with the fonts loaded (the preview may wait for them; the panel
/// never does).
fn loaded(config: &DecorationsConfig) -> Decorations {
    let mut deco = Decorations::new(config);
    deco.text_renderer();
    deco
}

/// Paints `frame` at the output's origin with `painter`: the stand-in desktop or window.
fn paint_behind(
    painter: &mut Painter,
    frame: &Frame,
    renderer: &mut VulkanRenderer,
    deco: &mut Decorations,
    output: &PreviewOutput,
) -> Vec<SkarnRenderElement> {
    painter.elements(
        frame,
        (0, 0).into(),
        Scale::from(output.scale),
        renderer,
        deco,
        &Pictures::none(),
        &output.color,
    )
}

/*
 * The scenes
 */

/// Every host scene for `output` (the one call `--ui-preview` makes per output).
pub(crate) fn run(
    renderer: &mut VulkanRenderer,
    decorations: &DecorationsConfig,
    output: &PreviewOutput,
    dir: &Path,
    report: &mut Report,
) -> Result<(), Box<dyn Error>> {
    preview_bar(renderer, decorations, output, dir, report)?;
    preview_floating_bar(renderer, decorations, output, dir, report)?;
    preview_popup(renderer, decorations, output, dir, report)?;
    preview_toasts(renderer, decorations, output, dir, report)?;
    preview_fullscreen(renderer, decorations, output, dir, report)?;
    Ok(())
}

/// `host-bar` and `host-damage` (see the module documentation).
fn preview_bar(
    renderer: &mut VulkanRenderer,
    decorations: &DecorationsConfig,
    output: &PreviewOutput,
    dir: &Path,
    report: &mut Report,
) -> Result<(), Box<dyn Error>> {
    let name = output.name("host-bar");
    let damage_name = output.name("host-damage");
    let mut deco = loaded(decorations);
    let mut wall = WallClock::new();
    let first = Duration::from_secs(10);
    let text = clock_text(&mut wall, WALL_MS, first);
    // The line started a second ago: it moves on.
    let mut scene = HostScene::new(decorations, output, text, first - Duration::from_secs(1));
    let behind = backdrop(scene.size);
    let mut behind_painter = Painter::new();
    let mut target = Target::new(renderer, output)?;
    let scale = output.scale;

    let started = Instant::now();
    scene.layout(&mut deco);
    let layout_time = started.elapsed();
    let started = Instant::now();
    let painted = scene.paint(renderer, &mut deco, output);
    let paint_time = started.elapsed();
    println!("  {name}: layout {layout_time:?}, paint {paint_time:?}");
    let (frame, origin) = scene.layer(scene.bar);
    report.check(
        &format!("{name}: one element per primitive"),
        painted.bar.len() == frame.prims.len() && painted.popup.is_empty() && painted.toast.is_empty(),
        format!("{} elements for {} primitives", painted.bar.len(), frame.prims.len()),
    );
    let bar = Rectangle::new(origin, frame.size);
    report.check(
        &format!("{name}: the bar's strip"),
        bar.size.h == 46 && bar.loc.y + bar.size.h == scene.size.h && bar.loc.x == 0 && bar.size.w == scene.size.w,
        format!("{bar:?} on {:?}", scene.size),
    );
    let elements = painted.over(paint_behind(&mut behind_painter, &behind, renderer, &mut deco, output));
    target.render(renderer, 0, &elements)?;
    let pixels = target.write(renderer, output, dir, &name)?;
    let (frame, origin) = scene.layer(scene.bar);
    check_pixels(
        &name,
        output,
        &pixels,
        &[(&behind, (0, 0).into()), (frame, origin)],
        &Pictures::none(),
        report,
    );
    check_strip(&name, output, &pixels, &behind, frame, report);

    // Painted again with nothing changed: no damage.
    let elements = scene.paint(renderer, &mut deco, output).over(paint_behind(
        &mut behind_painter,
        &behind,
        renderer,
        &mut deco,
        output,
    ));
    let damage = target.render(renderer, 1, &elements)?;
    report.check(
        &format!("{damage_name}: an idle second paint"),
        damage.is_empty(),
        format!("damage {damage:?}"),
    );

    // The pointer comes onto the first button, then moves to the second: those two change.
    let (one, two) = (scene.widget(BUTTONS[0]), scene.widget(BUTTONS[1]));
    scene.hover(Some(BUTTONS[0]));
    let elements = scene.paint(renderer, &mut deco, output).over(paint_behind(
        &mut behind_painter,
        &behind,
        renderer,
        &mut deco,
        output,
    ));
    target.render(renderer, 1, &elements)?;
    scene.hover(Some(BUTTONS[1]));
    let elements = scene.paint(renderer, &mut deco, output).over(paint_behind(
        &mut behind_painter,
        &behind,
        renderer,
        &mut deco,
        output,
    ));
    let damage = target.render(renderer, 1, &elements)?;
    let buttons = [physical(one, scale), physical(two, scale)];
    report.check(
        &format!("{damage_name}: a hover moving on damages the two buttons"),
        damaged_within(&damage, &buttons, &buttons),
        format!("damage {damage:?} within {buttons:?}"),
    );
    scene.hover(None);
    let elements = scene.paint(renderer, &mut deco, output).over(paint_behind(
        &mut behind_painter,
        &behind,
        renderer,
        &mut deco,
        output,
    ));
    target.render(renderer, 1, &elements)?;

    // The wall clock is set to the next minute, as `set-wall-clock` sets it: every surface that
    // shows is laid out again (the time stepped), and only the clock's text changes.
    let clock = scene.widget(CLOCK);
    let text = clock_text(&mut wall, WALL_MS + 60_000, scene.now);
    scene.sample.set_clock(scene.bar, text);
    scene.panel.host.wall_tick(&scene.sample, true);
    let elements = scene.paint(renderer, &mut deco, output).over(paint_behind(
        &mut behind_painter,
        &behind,
        renderer,
        &mut deco,
        output,
    ));
    let damage = target.render(renderer, 1, &elements)?;
    let within = [physical(clock, scale)];
    report.check(
        &format!("{damage_name}: a minute passing damages the clock only"),
        damaged_within(&damage, &within, &within),
        format!("damage {damage:?} within {within:?}"),
    );

    // The progress line reaches its next pixel at the instant the source named: only the line.
    let line = scene.widget(LINE);
    let next = scene.sample.next_change(scene.bar, scene.now, scale);
    let stepped = next.is_some_and(|next| next > scene.now && next - scene.now < Duration::from_millis(20));
    scene.now = next.unwrap_or(scene.now);
    let elements = scene.paint(renderer, &mut deco, output).over(paint_behind(
        &mut behind_painter,
        &behind,
        renderer,
        &mut deco,
        output,
    ));
    let damage = target.render(renderer, 1, &elements)?;
    let within = [physical(line, scale)];
    report.check(
        &format!("{damage_name}: the progress line's next pixel damages the line only"),
        stepped && damaged_within(&damage, &within, &within),
        format!("next change {next:?}, damage {damage:?} within {within:?}"),
    );
    Ok(())
}

/// Checks a column of the bar clear of its widgets: the strip covers exactly the bottom
/// `round(46 × s)` rows, the first of them its edge, with the desktop on the row above and the
/// strip over the desktop on every row below the edge (no seam).
fn check_strip(name: &str, output: &PreviewOutput, pixels: &[u8], behind: &Frame, bar: &Frame, report: &mut Report) {
    let height = (46.0 * output.scale).round() as i32;
    let top = output.size.h - height;
    // A quarter of the way along the bar: right of the buttons, left of the line.
    let x = output.size.w / 4;
    let pictures = Pictures::none();
    // The desktop in that column, from the row above the strip down (the stand-in desktop's
    // background there), then the strip's fill and its edge over it.
    let above = Point::from((
        (f64::from(x) + 0.5) / output.scale,
        (f64::from(top - 1) + 0.5) / output.scale,
    ));
    let mut desktop = Vec::new();
    let known = model(behind, (0, 0).into(), above, &pictures, &mut desktop).is_some();
    let fill = |n: usize| match bar.prims.get(n) {
        Some(Prim::Fill { color, .. }) => Some(*color),
        _ => None,
    };
    let (Some(strip_colour), Some(edge_colour)) = (fill(0), fill(1)) else {
        report.check(&format!("{name}: the strip"), false, "the bar has no strip and edge");
        return;
    };
    let strip: Vec<Rgba> = desktop.iter().copied().chain([strip_colour]).collect();
    let edge: Vec<Rgba> = strip.iter().copied().chain([edge_colour]).collect();
    let mut failures = Vec::new();
    if !known {
        failures.push("the model does not know the desktop there".to_owned());
    }
    // The row above the strip: the desktop.
    if let Err(err) = matches_pixel(output, pixels, (x, top - 1), &desktop) {
        failures.push(format!("above: {err}"));
    }
    // The strip's first row: its edge over the strip.
    if let Err(err) = matches_pixel(output, pixels, (x, top), &edge) {
        failures.push(format!("edge: {err}"));
    }
    // Below the edge (a partly covered row at a fractional scale left out), down to the bottom.
    let below = top + output.scale.ceil() as i32 + 1;
    for y in below..output.size.h {
        if let Err(err) = matches_pixel(output, pixels, (x, y), &strip) {
            failures.push(format!("row {y}: {err}"));
        }
    }
    for failure in failures.iter().take(4) {
        println!("      {failure}");
    }
    report.check(
        &format!("{name}: the strip is the bottom {height} rows, without a seam"),
        failures.is_empty(),
        format!("{} rows wrong", failures.len()),
    );
}

/// `host-bar-floating` (see the module documentation).
fn preview_floating_bar(
    renderer: &mut VulkanRenderer,
    decorations: &DecorationsConfig,
    output: &PreviewOutput,
    dir: &Path,
    report: &mut Report,
) -> Result<(), Box<dyn Error>> {
    let name = output.name("host-bar-floating");
    let mut deco = loaded(decorations);
    let mut wall = WallClock::new();
    let first = Duration::from_secs(10);
    let text = clock_text(&mut wall, WALL_MS, first);
    let mut scene = HostScene::with_config(
        decorations,
        &PanelConfig::default(),
        output,
        text,
        first - Duration::from_secs(1),
    );
    let behind = backdrop(scene.size);
    let mut behind_painter = Painter::new();
    let mut target = Target::new(renderer, output)?;
    scene.layout(&mut deco);
    let painted = scene.paint(renderer, &mut deco, output);
    let (frame, origin) = scene.layer(scene.bar);
    let card = Rectangle::new(origin, frame.size);
    report.check(
        &format!("{name}: the card, 8 px in from the sides and the bottom"),
        card == rect(8, scene.size.h - 8 - 46, scene.size.w - 16, 46),
        format!("{card:?} on {:?}", scene.size),
    );
    let style = ShadowStyle::bar(14.0);
    report.check(
        &format!("{name}: one element per primitive and the shadow"),
        painted.bar.len() == frame.prims.len() + 1 && matches!(painted.bar.last(), Some(SkarnRenderElement::Shadow(_))),
        format!("{} elements for {} primitives", painted.bar.len(), frame.prims.len()),
    );
    // The reserved strip is the card and the gap; only the card takes the pointer.
    let host = &scene.panel.host;
    let strip = host.rect(scene.bar).map(|rect| rect.loc.y + rect.size.h + 8);
    let hit = |x: f64, y: f64| host.hit(Band::Bar, OUTPUT, (x, y).into()).is_some();
    let (w, h) = (f64::from(scene.size.w), f64::from(scene.size.h));
    report.check(
        &format!("{name}: the gap takes no pointer"),
        strip == Some(scene.size.h)
            && hit(w / 2.0, h - 8.0 - 20.0)
            && !hit(w / 2.0, h - 4.0)
            && !hit(4.0, h - 30.0)
            && !hit(w - 4.0, h - 30.0),
        format!("strip ends at {strip:?}"),
    );
    let elements = painted.over(paint_behind(&mut behind_painter, &behind, renderer, &mut deco, output));
    target.render(renderer, 0, &elements)?;
    let pixels = target.write(renderer, output, dir, &name)?;
    let modelled = with_shadow(frame, style);
    check_pixels(
        &name,
        output,
        &pixels,
        &[(&behind, (0, 0).into()), (&modelled, origin)],
        &Pictures::none(),
        report,
    );
    // Painted again with nothing changed: no damage.
    let elements = scene.paint(renderer, &mut deco, output).over(paint_behind(
        &mut behind_painter,
        &behind,
        renderer,
        &mut deco,
        output,
    ));
    let damage = target.render(renderer, 1, &elements)?;
    report.check(
        &format!("{name}: an idle repaint"),
        damage.is_empty(),
        format!("damage {damage:?}"),
    );
    Ok(())
}

/// `host-popup` (see the module documentation).
fn preview_popup(
    renderer: &mut VulkanRenderer,
    decorations: &DecorationsConfig,
    output: &PreviewOutput,
    dir: &Path,
    report: &mut Report,
) -> Result<(), Box<dyn Error>> {
    let name = output.name("host-popup");
    let mut deco = loaded(decorations);
    let mut wall = WallClock::new();
    let first = Duration::from_secs(10);
    let text = clock_text(&mut wall, WALL_MS, first);
    // The line is full and still: only the popup changes.
    let mut scene = HostScene::new(decorations, output, text, first - LINE_TIME);
    let behind = backdrop(scene.size);
    let mut behind_painter = Painter::new();
    let mut target = Target::new(renderer, output)?;
    let elements = scene.paint(renderer, &mut deco, output).over(paint_behind(
        &mut behind_painter,
        &behind,
        renderer,
        &mut deco,
        output,
    ));
    target.render(renderer, 0, &elements)?;

    let popup = scene.open_popup(1);
    let started = Instant::now();
    scene.layout(&mut deco);
    let layout_time = started.elapsed();
    let started = Instant::now();
    let painted = scene.paint(renderer, &mut deco, output);
    let paint_time = started.elapsed();
    println!("  {name}: layout {layout_time:?}, paint {paint_time:?}");
    let (frame, origin) = scene.layer(popup);
    let card = Rectangle::new(origin, frame.size);
    report.check(
        &format!("{name}: one element per primitive and the shadow"),
        painted.popup.len() == frame.prims.len() + 1
            && matches!(painted.popup.last(), Some(SkarnRenderElement::Shadow(_))),
        format!("{} elements for {} primitives", painted.popup.len(), frame.prims.len()),
    );
    let button = scene.widget(BUTTONS[1]);
    let bar_top = scene.layer(scene.bar).1.y;
    let bottom = card.loc.y + card.size.h;
    report.check(
        &format!("{name}: placed above its button, off the bar"),
        bottom <= bar_top && bottom >= bar_top - 10 && card.loc.x >= 0,
        format!("{card:?} above {button:?}, the bar from {bar_top}"),
    );
    let elements = painted.over(paint_behind(&mut behind_painter, &behind, renderer, &mut deco, output));
    let damage = target.render(renderer, 1, &elements)?;
    let whole = Rectangle::from_size(output.size);
    report.check(
        &format!("{name}: opening it damages the whole output once"),
        damage.iter().any(|r| r.contains_rect(whole)),
        format!("damage {damage:?}"),
    );
    let pixels = target.write(renderer, output, dir, &name)?;
    let (bar, bar_origin) = scene.layer(scene.bar);
    let modelled = with_shadow(frame, ShadowStyle::POPUP);
    check_pixels(
        &name,
        output,
        &pixels,
        &[(&behind, (0, 0).into()), (bar, bar_origin), (&modelled, origin)],
        &Pictures::none(),
        report,
    );
    check_shadow(
        &name,
        output,
        &pixels,
        card,
        ShadowStyle::POPUP,
        &[(&behind, (0, 0).into()), (bar, bar_origin)],
        report,
    );

    // Painted again with nothing changed: no damage.
    let elements = scene.paint(renderer, &mut deco, output).over(paint_behind(
        &mut behind_painter,
        &behind,
        renderer,
        &mut deco,
        output,
    ));
    let damage = target.render(renderer, 1, &elements)?;
    report.check(
        &format!("{name}: an idle repaint"),
        damage.is_empty(),
        format!("damage {damage:?}"),
    );
    Ok(())
}

/// `host-toasts` (see the module documentation).
fn preview_toasts(
    renderer: &mut VulkanRenderer,
    decorations: &DecorationsConfig,
    output: &PreviewOutput,
    dir: &Path,
    report: &mut Report,
) -> Result<(), Box<dyn Error>> {
    let name = output.name("host-toasts");
    let mut deco = loaded(decorations);
    let mut wall = WallClock::new();
    let first = Duration::from_secs(10);
    let text = clock_text(&mut wall, WALL_MS, first);
    let mut scene = HostScene::new(decorations, output, text, first - LINE_TIME);
    let behind = backdrop(scene.size);
    let mut behind_painter = Painter::new();
    let mut target = Target::new(renderer, output)?;
    scene.layout(&mut deco);

    // Three toasts, newest first, where the stack puts them.
    let stack = ToastStack::default();
    let bar_rect = scene.panel.host.rect(scene.bar);
    let sizes = [Size::from(TOAST_SIZE); 3];
    let origins = stack.layout(&sizes, Rectangle::from_size(scene.size), bar_rect, crate::panel::config::PanelPosition::Bottom);
    let mut toasts = Vec::new();
    for (n, at) in origins.iter().enumerate() {
        let spec = SurfaceSpec {
            shadow: Some(ShadowStyle::TOAST),
            dismiss: Dismiss::Explicit,
            ..SurfaceSpec::new(Band::Toast, OUTPUT, Place::Fixed(*at))
        };
        let id = scene.panel.host.open(spec, scene.now);
        scene.sample.set(id, Kind::Toast(n));
        toasts.push(id);
    }
    let started = Instant::now();
    scene.layout(&mut deco);
    let layout_time = started.elapsed();
    let started = Instant::now();
    let painted = scene.paint(renderer, &mut deco, output);
    let paint_time = started.elapsed();
    println!("  {name}: layout {layout_time:?}, paint {paint_time:?}");

    let rects: Vec<Rect> = toasts.iter().filter_map(|id| scene.panel.host.rect(*id)).collect();
    let bar_top = bar_rect.map_or(scene.size.h, |bar| bar.loc.y);
    let stacked = rects.len() == 3
        && rects[0].loc.y + rects[0].size.h == bar_top - 5
        && rects.iter().all(|r| r.loc.x + r.size.w == scene.size.w - 10)
        && rects
            .windows(2)
            .all(|pair| pair[1].loc.y + pair[1].size.h + 8 == pair[0].loc.y);
    report.check(
        &format!("{name}: stacked above the bar"),
        stacked,
        format!("{rects:?} above {bar_top}"),
    );
    let prims: usize = toasts
        .iter()
        .map(|id| scene.panel.host.frame(*id).map_or(0, |frame| frame.prims.len() + 1))
        .sum();
    report.check(
        &format!("{name}: one element per primitive and a shadow each"),
        painted.toast.len() == prims && painted.popup.is_empty(),
        format!("{} elements for {prims}", painted.toast.len()),
    );
    let elements = painted.over(paint_behind(&mut behind_painter, &behind, renderer, &mut deco, output));
    target.render(renderer, 0, &elements)?;
    let pixels = target.write(renderer, output, dir, &name)?;
    let modelled: Vec<(Frame, Point<i32, Logical>)> = toasts
        .iter()
        .map(|id| {
            let (frame, origin) = scene.layer(*id);
            (with_shadow(frame, ShadowStyle::TOAST), origin)
        })
        .collect();
    let (bar, bar_origin) = scene.layer(scene.bar);
    let mut frames = vec![(&behind, Point::default()), (bar, bar_origin)];
    // Back to front: the oldest toast is behind the newer ones.
    frames.extend(modelled.iter().rev().map(|(frame, origin)| (frame, *origin)));
    check_pixels(&name, output, &pixels, &frames, &Pictures::none(), report);

    let elements = scene.paint(renderer, &mut deco, output).over(paint_behind(
        &mut behind_painter,
        &behind,
        renderer,
        &mut deco,
        output,
    ));
    let damage = target.render(renderer, 1, &elements)?;
    report.check(
        &format!("{name}: an idle repaint"),
        damage.is_empty(),
        format!("damage {damage:?}"),
    );
    Ok(())
}

/// `host-fullscreen` (see the module documentation).
fn preview_fullscreen(
    renderer: &mut VulkanRenderer,
    decorations: &DecorationsConfig,
    output: &PreviewOutput,
    dir: &Path,
    report: &mut Report,
) -> Result<(), Box<dyn Error>> {
    let name = output.name("host-fullscreen");
    let mut deco = loaded(decorations);
    let mut wall = WallClock::new();
    let first = Duration::from_secs(10);
    let text = clock_text(&mut wall, WALL_MS, first);
    let mut scene = HostScene::new(decorations, output, text, first - LINE_TIME);
    // A toast too, which the fullscreen window hides like the bar.
    let toast = scene.panel.host.open(
        SurfaceSpec {
            shadow: Some(ShadowStyle::TOAST),
            ..SurfaceSpec::new(Band::Toast, OUTPUT, Place::Fixed((100, 100).into()))
        },
        scene.now,
    );
    scene.sample.set(toast, Kind::Toast(0));
    // The bar was laid out before the window went fullscreen (the popup below is anchored to it).
    scene.layout(&mut deco);
    scene.view(OutputView {
        fullscreen: true,
        ..OutputView::default()
    });
    let mut window = Frame::new(scene.size);
    window.fill((widget_id("host-preview/window"), 0), window.bounds(), WINDOW, [0.0; 4]);
    let mut window_painter = Painter::new();
    let mut target = Target::new(renderer, output)?;

    let started = Instant::now();
    scene.layout(&mut deco);
    let layout_time = started.elapsed();
    let started = Instant::now();
    let painted = scene.paint(renderer, &mut deco, output);
    let paint_time = started.elapsed();
    println!("  {name}: layout {layout_time:?}, paint {paint_time:?}");
    report.check(
        &format!("{name}: no bar and no toasts over the window"),
        painted.bar.is_empty() && painted.toast.is_empty() && painted.popup.is_empty(),
        format!(
            "{} bar, {} toast, {} popup elements",
            painted.bar.len(),
            painted.toast.len(),
            painted.popup.len()
        ),
    );
    let elements = painted.over(paint_behind(&mut window_painter, &window, renderer, &mut deco, output));
    target.render(renderer, 0, &elements)?;
    let pixels = read(renderer, &target.texture, output.fourcc())?;
    check_pixels(
        &format!("{name}-alone"),
        output,
        &pixels,
        &[(&window, (0, 0).into())],
        &Pictures::none(),
        report,
    );
    let bottom = [(output.size.w / 2, output.size.h - 1), (4, output.size.h - 1)];
    let failures: Vec<String> = bottom
        .iter()
        .filter_map(|at| matches_pixel(output, &pixels, *at, &[WINDOW]).err())
        .collect();
    report.check(
        &format!("{name}: the window down to the bottom edge"),
        failures.is_empty(),
        format!("{failures:?}"),
    );

    // A popup opened over the window is drawn over it; the bar stays away.
    let popup = scene.open_popup(0);
    scene.layout(&mut deco);
    let painted = scene.paint(renderer, &mut deco, output);
    report.check(
        &format!("{name}: a popup over the window"),
        painted.bar.is_empty() && painted.toast.is_empty() && !painted.popup.is_empty(),
        format!("{} bar, {} popup elements", painted.bar.len(), painted.popup.len()),
    );
    let elements = painted.over(paint_behind(&mut window_painter, &window, renderer, &mut deco, output));
    target.render(renderer, 1, &elements)?;
    let pixels = target.write(renderer, output, dir, &name)?;
    let (frame, origin) = scene.layer(popup);
    let modelled = with_shadow(frame, ShadowStyle::POPUP);
    check_pixels(
        &name,
        output,
        &pixels,
        &[(&window, (0, 0).into()), (&modelled, origin)],
        &Pictures::none(),
        report,
    );
    check_shadow(
        &name,
        output,
        &pixels,
        Rectangle::new(origin, frame.size),
        ShadowStyle::POPUP,
        &[(&window, (0, 0).into())],
        report,
    );
    Ok(())
}
