//! The panel's `--ui-preview` scenes (04 §2.5, contract A12): the real components laid out by the
//! real host from the fixture ([`super::fixtures`]), painted by the kit's painter on the real
//! renderer, on a 1280 × 720 output at 1, 1.5 and 2, into sRGB and FP16 PQ targets.
//!
//! Each scene is checked as S1's are (`src/ui/preview.rs`): its pixels against the CPU model of
//! its fills over the stand-in desktop (text, icons and edges excluded), one element per
//! primitive, and the damage invariants of 03 §5.4 and 04 §2.5: a second idle render damages
//! nothing, the pointer coming onto a button damages that button only, moving to another
//! button damages those two only, and a minute passing with no tooltip damages only the clock.
//!
//! Scenes (04 §2.5's names): `panel-bar` (the bar alone, nothing hovered) and `panel-bar-hover`
//! (the pointer over the launcher; 04 names the mixer's button, which is CMP.10's). Each later
//! component appends its own (A).
//!
//! The clock's (CMP.3): `panel-tooltip` (its tooltip open: a second passing damages only the
//! tooltip's text) and `panel-calendar` (the calendar open above it, September 2026: a second
//! render damages nothing, and a minute passing only the clock). They open their surfaces as the
//! panel does, but without the popups' shadow and fade, which KIT.5's and KIT.14's scenes check.

use std::{error::Error, path::Path, sync::Arc, time::Duration};

use smithay::{
    backend::renderer::{damage::OutputDamageTracker, Offscreen},
    utils::{Logical, Physical, Point, Rectangle, Scale, Transform},
};

use super::{
    bar::{CLOCK, LAUNCHER},
    component::{OpenPopup, OpenTooltip, PanelUi, PopupId, UiSurface, World},
    config::PanelConfig,
    fixtures,
    host::{Band, CrossAlign, Edge, OutputView, Place, ShellHost, ShellId, SurfaceSpec},
    stats::PanelStats,
    theme::PanelTheme,
};
use crate::{
    backend::render_elements::SkarnRenderElement,
    decor::{physical_rect, Decorations, DecorationsConfig},
    render::VulkanRenderer,
    ui::{
        kit::{grow, paint::Painter, Frame, Prim, Rect, RichText, WidgetId},
        preview::{backdrop, check_pixels, read, render, write_png, Pictures, PreviewOutput, Report},
    },
};

/// The scales every scene is drawn at.
pub const SCALES: [f64; 3] = [1.0, 1.5, 2.0];

/// How long a button's highlight takes to settle, and a little more.
const SETTLE: Duration = Duration::from_millis(200);

/// The bar of the fixture's output, filled by the real components.
struct BarScene {
    host: ShellHost,
    ui: PanelUi,
    theme: PanelTheme,
    stats: PanelStats,
    bar: ShellId,
    now: Duration,
}

impl BarScene {
    fn new(decorations: &DecorationsConfig, output: &PreviewOutput) -> BarScene {
        let theme = PanelTheme::from_config(decorations, &PanelConfig::default(), 1);
        let now = Duration::from_secs(10);
        let mut host = ShellHost::new();
        host.set_output(fixtures::OUTPUT, output.logical(), output.scale, OutputView::default());
        let bar = host.open(SurfaceSpec::bar(fixtures::OUTPUT), now);
        let mut ui = PanelUi::default();
        let mut world = World::new(theme.clone(), PanelConfig::default());
        world.desk = fixtures::desk();
        world.wall = fixtures::wall(now);
        ui.world = world;
        ui.surfaces.insert(bar, UiSurface::Bar(fixtures::OUTPUT.to_owned()));
        for component in &mut ui.components {
            component.config_changed(&ui.world);
        }
        BarScene {
            host,
            ui,
            theme,
            stats: PanelStats::default(),
            bar,
            now,
        }
    }

    /// Lays the bar out at the scene's time, then again once its highlights settled.
    fn settle(&mut self, deco: &mut Decorations) {
        self.host
            .ensure_layouts(&self.ui, deco, &self.theme, self.now, &mut self.stats);
        self.now += SETTLE;
        self.host.invalidate(self.bar);
        self.host
            .ensure_layouts(&self.ui, deco, &self.theme, self.now, &mut self.stats);
    }

    /// The pointer is over `widget` (or over nothing).
    fn hover(&mut self, widget: Option<WidgetId>) {
        if let Some(state) = self.host.state_mut(self.bar) {
            state.hover = widget;
        }
    }

    /// The fixture's clock moved on by `by`: the bar, the popup and the tooltip follow, as
    /// `panel_ui_tick` has them follow.
    fn advance_wall(&mut self, by: Duration) {
        let mut wall = self.ui.world.wall;
        wall.unix_ms += by.as_millis() as i64;
        self.ui.world.wall = wall;
        let mut changed = false;
        for component in &mut self.ui.components {
            changed |= component.wall_changed(&self.ui.world);
        }
        if changed {
            self.ui.bump(&mut self.host, self.bar);
        }
        let ui = &mut self.ui;
        if let Some(open) = ui.popup.as_mut() {
            if open.popup.wall_changed(&ui.world) {
                let id = open.id;
                ui.bump(&mut self.host, id);
            }
        }
        let text = self.clock_tooltip();
        if let Some(open) = self.ui.tooltip.as_mut().filter(|open| open.text.to_plain() != text) {
            open.text = Arc::new(RichText::plain(text));
            let id = open.id;
            self.ui.bump(&mut self.host, id);
        }
    }

    /// What the clock's tooltip reads now.
    fn clock_tooltip(&self) -> String {
        let cx = self.ui.world.cx(fixtures::OUTPUT, None);
        self.ui
            .owner_of(CLOCK)
            .and_then(|owner| self.ui.components[owner].tooltip(&cx, CLOCK))
            .unwrap_or_default()
    }

    /// Opens the clock's tooltip above it, as resting on it does (the bar is laid out).
    fn open_tooltip(&mut self) -> ShellId {
        let text = self.clock_tooltip();
        let cx = self.ui.world.cx(fixtures::OUTPUT, None);
        let owner = self.ui.owner_of(CLOCK).expect("the clock is a component");
        let wants = self.ui.components[owner].tooltip_wants(&cx, CLOCK);
        let anchor = self.widget(CLOCK);
        let id = self
            .host
            .open(SurfaceSpec::tooltip(fixtures::OUTPUT, anchor, self.bar), self.now);
        self.ui.surfaces.insert(id, UiSurface::Tooltip);
        self.ui.tooltip = Some(OpenTooltip {
            id,
            output: fixtures::OUTPUT.to_owned(),
            owner: (self.bar, CLOCK),
            text: Arc::new(RichText::plain(text)),
            wants,
        });
        id
    }

    /// Opens popup `id` above its button, as a click on the button does (the bar is laid out),
    /// without the shadow and the fade.
    fn open_popup(&mut self, id: PopupId) -> ShellId {
        let (world, components) = (&self.ui.world, &mut self.ui.components);
        let cx = world.cx(fixtures::OUTPUT, None);
        let (popup, button) = components
            .iter_mut()
            .find_map(|component| {
                let popup = component.popup(&id, &cx)?;
                Some((popup, component.button_of(&id)?))
            })
            .expect("a component has the popup");
        let place = Place::Anchored {
            anchor: self.widget(button),
            edge: Edge::Above,
            gap: 5,
            align: CrossAlign::Centre,
        };
        let spec = SurfaceSpec {
            keyboard: popup.keyboard(),
            ..SurfaceSpec::new(Band::Popup, fixtures::OUTPUT, place)
        };
        let surface = self.host.open(spec, self.now);
        self.ui.surfaces.insert(surface, UiSurface::Popup);
        self.ui.popup = Some(OpenPopup {
            id: surface,
            output: fixtures::OUTPUT.to_owned(),
            button: Some((self.bar, button)),
            popup,
        });
        self.ui.bump(&mut self.host, self.bar);
        surface
    }

    fn frame(&self) -> &Frame {
        self.host.frame(self.bar).expect("the bar is laid out")
    }

    /// Surface `id`'s frame and where it is on the output.
    fn layer(&self, id: ShellId) -> (&Frame, Point<i32, Logical>) {
        let frame = self.host.frame(id).expect("the surface is laid out");
        (frame, self.host.rect(id).expect("the surface is placed").loc)
    }

    fn origin(&self) -> Point<i32, Logical> {
        self.host.rect(self.bar).expect("the bar is placed").loc
    }

    /// Where `widget` is on the output.
    fn widget(&self, widget: WidgetId) -> Rect {
        self.host.widget_rect(self.bar, widget).expect("the widget is drawn")
    }
}

/// Every panel scene at every scale, in SDR and PQ (the one call `--ui-preview` makes).
pub(crate) fn run(
    renderer: &mut VulkanRenderer,
    decorations: &DecorationsConfig,
    dir: &Path,
    report: &mut Report,
) -> Result<(), Box<dyn Error>> {
    for scale in SCALES {
        for hdr in [false, true] {
            let size = (
                (f64::from(fixtures::OUTPUT_SIZE.0) * scale).round() as i32,
                (f64::from(fixtures::OUTPUT_SIZE.1) * scale).round() as i32,
            );
            let output = PreviewOutput::new(size.into(), scale, hdr);
            preview_bar(renderer, decorations, &output, dir, report)?;
            preview_clock(renderer, decorations, &output, dir, report)?;
        }
    }
    Ok(())
}

/// The bar scenes at `output`: `panel-bar` and `panel-bar-hover`, with their checks.
pub(crate) fn preview_bar(
    renderer: &mut VulkanRenderer,
    decorations: &DecorationsConfig,
    output: &PreviewOutput,
    dir: &Path,
    report: &mut Report,
) -> Result<(), Box<dyn Error>> {
    let name = output.name("panel-bar");
    let hover_name = output.name("panel-bar-hover");
    let host_size = output.logical();
    let scale = Scale::from(output.scale);
    let mut deco = Decorations::new(decorations);
    // The preview may wait for the fonts; the panel never does.
    deco.text_renderer();
    let mut scene = BarScene::new(decorations, output);

    let started = std::time::Instant::now();
    scene.settle(&mut deco);
    let layout_time = started.elapsed();

    let behind = backdrop(host_size);
    let no_pictures = Pictures::none();
    let mut backdrop_painter = Painter::new();
    let mut painter = Painter::new();
    renderer.set_output_color(output.color);
    let mut target = renderer.create_buffer(output.fourcc(), (output.size.w, output.size.h).into())?;
    let mut tracker = OutputDamageTracker::new(output.size, scale, Transform::Normal);
    let mut paint = |renderer: &mut VulkanRenderer, deco: &mut Decorations, painter: &mut Painter, scene: &BarScene| {
        let mut elements = painter.elements(
            scene.frame(),
            scene.origin(),
            scale,
            renderer,
            deco,
            &no_pictures,
            &output.color,
        );
        let own = elements.len();
        elements.extend(backdrop_painter.elements(
            &behind,
            (0, 0).into(),
            scale,
            renderer,
            deco,
            &no_pictures,
            &output.color,
        ));
        (elements, own)
    };

    // The bar alone.
    let started = std::time::Instant::now();
    let (elements, own) = paint(renderer, &mut deco, &mut painter, &scene);
    let paint_time = started.elapsed();
    println!("  {name}: layout {layout_time:?}, paint {paint_time:?}");
    render(renderer, &mut tracker, &mut target, 0, &elements)?;
    let prims = scene.frame().prims.len();
    report.check(
        &format!("{name}: elements"),
        own == prims && !painter.provisional(),
        format!("{own} elements for {prims} primitives"),
    );
    // The launcher, four pills, the divider and the clock, in the user's order (U3).
    let launcher = scene.widget(LAUNCHER);
    let clock = scene.widget(CLOCK);
    let bar = Rectangle::new(scene.origin(), scene.frame().size);
    report.check(
        &format!("{name}: the bar's items"),
        bar.size.h == 46
            && bar.loc.y + bar.size.h == host_size.h
            && launcher.loc.x == 4
            && clock.loc.x + clock.size.w == host_size.w - 4
            && scene.frame().hits.len() == 1 + 4 + 1,
        format!(
            "bar {bar:?}, launcher {launcher:?}, clock {clock:?}, {} hits",
            scene.frame().hits.len()
        ),
    );
    let pixels = read(renderer, &target, output.fourcc())?;
    let path = dir.join(format!("{name}.png"));
    write_png(&path, output, &pixels)?;
    println!("wrote {}", path.display());
    check_pixels(
        &name,
        output,
        &pixels,
        &[(&behind, (0, 0).into()), (scene.frame(), scene.origin())],
        &no_pictures,
        report,
    );

    // Drawn again, nothing changed: nothing is damaged.
    scene.settle(&mut deco);
    let (elements, _) = paint(renderer, &mut deco, &mut painter, &scene);
    let damage = render(renderer, &mut tracker, &mut target, 1, &elements)?;
    report.check(
        &format!("{name}: idle second render"),
        damage.is_none(),
        format!("damage {damage:?}"),
    );

    // The pointer comes onto the launcher: its highlight fades in, nothing else changes.
    scene.hover(Some(LAUNCHER));
    scene.settle(&mut deco);
    let (elements, _) = paint(renderer, &mut deco, &mut painter, &scene);
    let damage = render(renderer, &mut tracker, &mut target, 1, &elements)?.unwrap_or_default();
    let within = physical_rect(Point::default(), grow(launcher, 1), scale);
    report.check(
        &format!("{hover_name}: the hovered button damages itself only"),
        !damage.is_empty() && damage.iter().all(|r| within.contains_rect(*r)),
        format!("damage {damage:?} within {within:?}"),
    );
    let pixels = read(renderer, &target, output.fourcc())?;
    let path = dir.join(format!("{hover_name}.png"));
    write_png(&path, output, &pixels)?;
    println!("wrote {}", path.display());
    check_pixels(
        &hover_name,
        output,
        &pixels,
        &[(&behind, (0, 0).into()), (scene.frame(), scene.origin())],
        &no_pictures,
        report,
    );

    // On to the clock: the two buttons change, nothing between them.
    scene.hover(Some(CLOCK));
    scene.settle(&mut deco);
    let (elements, _) = paint(renderer, &mut deco, &mut painter, &scene);
    let damage = render(renderer, &mut tracker, &mut target, 1, &elements)?.unwrap_or_default();
    report.check(
        &format!("{hover_name}: moving to the next button damages those two only"),
        damaged_exactly(&damage, &[launcher, clock], scale),
        format!("damage {damage:?} within {launcher:?} and {clock:?}"),
    );

    // The pointer leaves; a minute passes: only the clock's text changes.
    scene.hover(None);
    scene.settle(&mut deco);
    let (elements, _) = paint(renderer, &mut deco, &mut painter, &scene);
    render(renderer, &mut tracker, &mut target, 1, &elements)?;
    scene.advance_wall(Duration::from_secs(60));
    scene.settle(&mut deco);
    let (elements, _) = paint(renderer, &mut deco, &mut painter, &scene);
    let damage = render(renderer, &mut tracker, &mut target, 1, &elements)?.unwrap_or_default();
    let within = physical_rect(Point::default(), grow(clock, 1), scale);
    report.check(
        &format!("{name}: a minute damages the clock only"),
        !damage.is_empty() && damage.iter().all(|r| within.contains_rect(*r)),
        format!("damage {damage:?} within {within:?}"),
    );
    Ok(())
}

/// Painters for a scene's surfaces over the stand-in desktop.
struct Layers {
    painters: Vec<Painter>,
    backdrop: Painter,
    behind: Frame,
}

impl Layers {
    fn new(host: smithay::utils::Size<i32, Logical>) -> Layers {
        Layers {
            painters: Vec::new(),
            backdrop: Painter::new(),
            behind: backdrop(host),
        }
    }

    /// The elements of `surfaces` (back to front) over the desktop, front to back, and whether
    /// every primitive became one element, with the fonts loaded.
    fn elements(
        &mut self,
        renderer: &mut VulkanRenderer,
        deco: &mut Decorations,
        scene: &BarScene,
        surfaces: &[ShellId],
        output: &PreviewOutput,
    ) -> (Vec<SkarnRenderElement>, bool) {
        let scale = Scale::from(output.scale);
        let no_pictures = Pictures::none();
        while self.painters.len() < surfaces.len() {
            self.painters.push(Painter::new());
        }
        let mut elements = Vec::new();
        let mut whole = true;
        for (id, painter) in surfaces.iter().zip(&mut self.painters).rev() {
            let (frame, origin) = scene.layer(*id);
            let own = painter.elements(frame, origin, scale, renderer, deco, &no_pictures, &output.color);
            whole &= own.len() == frame.prims.len() && !painter.provisional();
            elements.extend(own);
        }
        elements.extend(self.backdrop.elements(
            &self.behind,
            (0, 0).into(),
            scale,
            renderer,
            deco,
            &no_pictures,
            &output.color,
        ));
        (elements, whole)
    }

    /// The model's layers: the desktop, then `surfaces` back to front.
    fn frames<'a>(&'a self, scene: &'a BarScene, surfaces: &[ShellId]) -> Vec<(&'a Frame, Point<i32, Logical>)> {
        std::iter::once((&self.behind, Point::default()))
            .chain(surfaces.iter().map(|id| scene.layer(*id)))
            .collect()
    }
}

/// The clock's scenes at `output`: `panel-tooltip` and `panel-calendar`, with their checks.
pub(crate) fn preview_clock(
    renderer: &mut VulkanRenderer,
    decorations: &DecorationsConfig,
    output: &PreviewOutput,
    dir: &Path,
    report: &mut Report,
) -> Result<(), Box<dyn Error>> {
    let host_size = output.logical();
    let scale = Scale::from(output.scale);
    let mut deco = Decorations::new(decorations);
    // The preview may wait for the fonts; the panel never does.
    deco.text_renderer();
    renderer.set_output_color(output.color);
    let no_pictures = Pictures::none();
    let mut target = renderer.create_buffer(output.fourcc(), (output.size.w, output.size.h).into())?;

    // The tooltip: 14:05:10, 5 px above the bar.
    let name = output.name("panel-tooltip");
    let mut scene = BarScene::new(decorations, output);
    scene.settle(&mut deco);
    let tooltip = scene.open_tooltip();
    scene.hover(Some(CLOCK));
    scene.settle(&mut deco);
    let surfaces = [scene.bar, tooltip];
    let mut layers = Layers::new(host_size);
    let mut tracker = OutputDamageTracker::new(output.size, scale, Transform::Normal);
    let (elements, whole) = layers.elements(renderer, &mut deco, &scene, &surfaces, output);
    render(renderer, &mut tracker, &mut target, 0, &elements)?;
    report.check(&format!("{name}: elements"), whole, "one element per primitive");
    let clock = scene.widget(CLOCK);
    let bubble = scene.host.rect(tooltip).unwrap_or_default();
    let label = scene.ui.tooltip.as_ref().map(|open| open.text.to_plain());
    report.check(
        &format!("{name}: the tooltip"),
        label.as_deref() == Some("14:05:10")
            && bubble.loc.y + bubble.size.h + 5 == clock.loc.y
            && bubble.loc.x + bubble.size.w <= host_size.w,
        format!("{label:?} at {bubble:?}, the clock at {clock:?}"),
    );
    let pixels = read(renderer, &target, output.fourcc())?;
    let path = dir.join(format!("{name}.png"));
    write_png(&path, output, &pixels)?;
    println!("wrote {}", path.display());
    let frames = layers.frames(&scene, &surfaces);
    check_pixels(&name, output, &pixels, &frames, &no_pictures, report);

    // A second passes: only the tooltip's text changes.
    let (elements, _) = layers.elements(renderer, &mut deco, &scene, &surfaces, output);
    render(renderer, &mut tracker, &mut target, 1, &elements)?;
    scene.advance_wall(Duration::from_secs(1));
    scene.settle(&mut deco);
    let (elements, _) = layers.elements(renderer, &mut deco, &scene, &surfaces, output);
    let damage = render(renderer, &mut tracker, &mut target, 1, &elements)?.unwrap_or_default();
    let (frame, origin) = scene.layer(tooltip);
    // Its text: everything but the bubble's fills.
    let text = frame
        .prims
        .iter()
        .filter(|prim| !matches!(prim, Prim::Fill { .. }))
        .map(Prim::rect)
        .reduce(|a, b| a.merge(b))
        .unwrap_or_default();
    let within = physical_rect(origin, grow(text, 1), scale);
    let label = scene.ui.tooltip.as_ref().map(|open| open.text.to_plain());
    report.check(
        &format!("{name}: a second damages the tooltip's text only"),
        label.as_deref() == Some("14:05:11") && !damage.is_empty() && damage.iter().all(|r| within.contains_rect(*r)),
        format!("{label:?}, damage {damage:?} within {within:?}"),
    );

    // The calendar: September 2026 above the clock, today highlighted.
    let name = output.name("panel-calendar");
    let mut scene = BarScene::new(decorations, output);
    scene.settle(&mut deco);
    let popup = scene.open_popup(PopupId::Calendar);
    scene.settle(&mut deco);
    let surfaces = [scene.bar, popup];
    let mut layers = Layers::new(host_size);
    let mut tracker = OutputDamageTracker::new(output.size, scale, Transform::Normal);
    let started = std::time::Instant::now();
    let (elements, whole) = layers.elements(renderer, &mut deco, &scene, &surfaces, output);
    println!("  {name}: paint {:?}", started.elapsed());
    render(renderer, &mut tracker, &mut target, 0, &elements)?;
    report.check(&format!("{name}: elements"), whole, "one element per primitive");
    let card = scene.host.rect(popup).unwrap_or_default();
    let clock = scene.widget(CLOCK);
    let anchors = scene.host.anchors(fixtures::OUTPUT, &scene.ui);
    let anchor = |key: &str| anchors.iter().find(|anchor| anchor.key == key);
    let label = |key: &str| anchor(key).and_then(|anchor| anchor.label.clone());
    let weeks = (36..=41).all(|week| label(&format!("calendar:week:{week}")) == Some(week.to_string()));
    let today = anchor("calendar:day:2026-09-27").is_some_and(|anchor| anchor.state.selected);
    report.check(
        &format!("{name}: the calendar"),
        anchor("calendar").is_some_and(|anchor| anchor.rect == card)
            && anchor("clock").is_some_and(|anchor| anchor.state.open)
            && label("calendar:header").as_deref() == Some("Sunday 27 September 2026")
            && label("calendar:month").as_deref() == Some("September 2026")
            && weeks
            && today
            && card.size.w == 300
            && card.loc.y + card.size.h + 5 == clock.loc.y
            && card.loc.x + card.size.w <= host_size.w,
        format!("card {card:?} above the clock {clock:?}, {} anchors", anchors.len()),
    );
    let pixels = read(renderer, &target, output.fourcc())?;
    let path = dir.join(format!("{name}.png"));
    write_png(&path, output, &pixels)?;
    println!("wrote {}", path.display());
    let frames = layers.frames(&scene, &surfaces);
    check_pixels(&name, output, &pixels, &frames, &no_pictures, report);

    // Drawn again, nothing changed: nothing is damaged.
    scene.settle(&mut deco);
    let (elements, _) = layers.elements(renderer, &mut deco, &scene, &surfaces, output);
    let damage = render(renderer, &mut tracker, &mut target, 1, &elements)?;
    report.check(
        &format!("{name}: idle second render"),
        damage.is_none(),
        format!("damage {damage:?}"),
    );

    // A minute passes: only the clock changes, not the calendar.
    scene.advance_wall(Duration::from_secs(60));
    scene.settle(&mut deco);
    let (elements, _) = layers.elements(renderer, &mut deco, &scene, &surfaces, output);
    let damage = render(renderer, &mut tracker, &mut target, 1, &elements)?.unwrap_or_default();
    let within = physical_rect(Point::default(), grow(clock, 1), scale);
    report.check(
        &format!("{name}: a minute damages the clock only"),
        !damage.is_empty() && damage.iter().all(|r| within.contains_rect(*r)),
        format!("damage {damage:?} within {within:?}"),
    );
    Ok(())
}

/// Whether `damage` touches each of `widgets` and nothing outside them (a pixel for rounding).
fn damaged_exactly(damage: &[Rectangle<i32, Physical>], widgets: &[Rect], scale: Scale<f64>) -> bool {
    let allowed: Vec<Rectangle<i32, Physical>> = widgets
        .iter()
        .map(|widget| physical_rect(Point::default(), grow(*widget, 1), scale))
        .collect();
    !damage.is_empty()
        && damage
            .iter()
            .all(|r| allowed.iter().any(|allowed| allowed.contains_rect(*r)))
        && allowed
            .iter()
            .all(|allowed| damage.iter().any(|r| r.overlaps(*allowed)))
}
