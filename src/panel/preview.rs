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
//! component appends its own (A): `panel-tray-menu` (CMP.8, the tray with a menu three levels
//! deep).

use std::{error::Error, path::Path, time::Duration};

use smithay::{
    backend::renderer::{damage::OutputDamageTracker, Offscreen},
    utils::{Logical, Physical, Point, Rectangle, Scale, Transform},
};

use super::{
    bar::{CLOCK, LAUNCHER},
    component::{PanelUi, UiSurface, World},
    config::PanelConfig,
    fixtures,
    host::{OutputView, ShellHost, ShellId, SurfaceSpec},
    stats::PanelStats,
    theme::PanelTheme,
};
use crate::{
    decor::{physical_rect, Decorations, DecorationsConfig},
    render::VulkanRenderer,
    ui::{
        kit::{grow, paint::Painter, Frame, Rect, WidgetId},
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

    /// The fixture's clock moved on by `by`.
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
    }

    fn frame(&self) -> &Frame {
        self.host.frame(self.bar).expect("the bar is laid out")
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
            preview_tray_menu(renderer, decorations, &output, dir, report)?;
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

// ---- the tray (CMP.8) ---------------------------------------------------------------------

/// The `panel-tray-menu` scene at `output` (04 §2.5, 03 §6.5): the fixture's tray on the bar and
/// the network applet's menu as the helper answers it, opened three levels deep as clicks open
/// it, with its checks: the elements, the pixels of the bar and the three cards against the CPU
/// model, an idle second render damaging nothing, and the pointer on a row of the last level
/// damaging that level only. The cards' shadows are the host scene's, not drawn here.
pub(crate) fn preview_tray_menu(
    renderer: &mut VulkanRenderer,
    decorations: &DecorationsConfig,
    output: &PreviewOutput,
    dir: &Path,
    report: &mut Report,
) -> Result<(), Box<dyn Error>> {
    use std::collections::BTreeSet;

    use super::{
        bar::Slot,
        component::OpenMenu,
        host::{CrossAlign, Edge, MouseButton, Place, ShellActivation},
        tray,
    };
    use crate::ui::kit::widgets::menu::{row_id, MenuInput, MenuOutcome, MenuStack};

    let name = output.name("panel-tray-menu");
    let scale = Scale::from(output.scale);
    let mut deco = Decorations::new(decorations);
    deco.text_renderer();
    let mut scene = BarScene::new(decorations, output);
    let model = fixtures::model();
    for component in &mut scene.ui.components {
        component.model_changed(&model, &scene.ui.world);
    }
    scene.ui.bump(&mut scene.host, scene.bar);
    scene.settle(&mut deco);
    let cells: Vec<Rect> = fixtures::tray_items()
        .iter()
        .filter_map(|item| scene.host.widget_rect(scene.bar, tray::widget(item.id)))
        .collect();
    report.check(
        &format!("{name}: the tray's cells"),
        cells.len() == 3 && cells.iter().all(|cell| cell.size.w == super::bar::TRAY_WIDTH),
        format!("{cells:?}"),
    );
    let Some(&cell) = cells.first() else {
        return Ok(());
    };

    // The menu as the tray shows it once the helper answered, above the network applet.
    let place = Place::Anchored {
        anchor: cell,
        edge: Edge::Above,
        gap: 5,
        align: CrossAlign::Centre,
    };
    let menu = tray::menu::model(&fixtures::tray_menu(), &BTreeSet::new());
    let stack = MenuStack::open(&mut scene.host, menu, place, fixtures::OUTPUT, None, scene.now);
    let owner = scene
        .ui
        .components
        .iter()
        .position(|component| component.slot() == Slot::Tray)
        .ok_or("the tray is one of the components")?;
    scene.ui.menus.push(OpenMenu {
        owner,
        popup: tray::menu::owner(fixtures::TRAY_NETWORK, 1),
        output: fixtures::OUTPUT.to_owned(),
        stack,
    });
    let register = |scene: &mut BarScene| {
        let levels: Vec<ShellId> = scene.ui.menus[0].stack.levels().collect();
        for level in &levels {
            scene.ui.surfaces.insert(*level, UiSurface::Menu);
        }
        levels
    };
    register(&mut scene);
    scene.settle(&mut deco);
    // Wi-Fi, then More Networks, opened as clicks open them.
    let click = ShellActivation::Click {
        button: MouseButton::Left,
        double: false,
    };
    for (depth, path) in [(0, vec![2]), (1, vec![2, 24])] {
        let now = scene.now;
        let menu = &mut scene.ui.menus[0];
        let level = menu.stack.levels().nth(depth).ok_or("the level is open")?;
        let row = row_id(*path.last().expect("a row"));
        let outcome = menu
            .stack
            .event(&mut scene.host, MenuInput::Activation(level, row, click), now);
        report.check(
            &format!("{name}: a click opens {path:?}"),
            outcome == Some(MenuOutcome::Opened(path.clone())),
            format!("{outcome:?}"),
        );
        register(&mut scene);
        scene.settle(&mut deco);
    }
    let levels = register(&mut scene);
    let cards: Vec<Rect> = levels.iter().filter_map(|level| scene.host.rect(*level)).collect();
    let host_size = output.logical();
    report.check(
        &format!("{name}: three levels cascade inside the output"),
        cards.len() == 3
            && cards.windows(2).all(|pair| pair[0].loc.x != pair[1].loc.x)
            && cards.iter().all(|card| {
                card.loc.x >= 0 && card.loc.x + card.size.w <= host_size.w && card.loc.y + card.size.h <= cell.loc.y
            }),
        format!("{cards:?}"),
    );

    // Front to back: the deepest level, the ones under it, the bar, the stand-in desktop.
    let surfaces: Vec<ShellId> = levels.iter().rev().copied().chain([scene.bar]).collect();
    let behind = backdrop(host_size);
    let no_pictures = Pictures::none();
    let mut painters: Vec<Painter> = surfaces.iter().map(|_| Painter::new()).collect();
    let mut backdrop_painter = Painter::new();
    renderer.set_output_color(output.color);
    let mut target = renderer.create_buffer(output.fourcc(), (output.size.w, output.size.h).into())?;
    let mut tracker = OutputDamageTracker::new(output.size, scale, Transform::Normal);
    let mut paint = |renderer: &mut VulkanRenderer, deco: &mut Decorations, scene: &BarScene| {
        let mut elements = Vec::new();
        let mut counts = Vec::new();
        for (surface, painter) in surfaces.iter().zip(painters.iter_mut()) {
            let (Some(frame), Some(card)) = (scene.host.frame(*surface), scene.host.rect(*surface)) else {
                counts.push((0, 0, 0, false));
                continue;
            };
            let own = painter.elements(frame, card.loc, scale, renderer, deco, &no_pictures, &output.color);
            // A theme icon the machine's theme lacks draws nothing: it may be missing.
            let icons = frame
                .prims
                .iter()
                .filter(|prim| matches!(prim, crate::ui::kit::Prim::Icon { .. }))
                .count();
            let matched = own.len() <= frame.prims.len() && own.len() + icons >= frame.prims.len();
            counts.push((own.len(), frame.prims.len(), icons, matched && !painter.provisional()));
            elements.extend(own);
        }
        elements.extend(backdrop_painter.elements(
            &behind,
            (0, 0).into(),
            scale,
            renderer,
            deco,
            &no_pictures,
            &output.color,
        ));
        (elements, counts)
    };

    let (elements, counts) = paint(renderer, &mut deco, &scene);
    report.check(
        &format!("{name}: elements"),
        counts.iter().all(|(.., fine)| *fine),
        format!("(elements, primitives, theme icons, fine) per surface, front first: {counts:?}"),
    );
    render(renderer, &mut tracker, &mut target, 0, &elements)?;
    let pixels = read(renderer, &target, output.fourcc())?;
    let path = dir.join(format!("{name}.png"));
    write_png(&path, output, &pixels)?;
    println!("wrote {}", path.display());
    let mut layers: Vec<(&Frame, Point<i32, Logical>)> = vec![(&behind, (0, 0).into())];
    for surface in surfaces.iter().rev() {
        if let (Some(frame), Some(card)) = (scene.host.frame(*surface), scene.host.rect(*surface)) {
            layers.push((frame, card.loc));
        }
    }
    check_pixels(&name, output, &pixels, &layers, &no_pictures, report);

    // Drawn again, nothing changed: nothing is damaged.
    scene.settle(&mut deco);
    let (elements, _) = paint(renderer, &mut deco, &scene);
    let damage = render(renderer, &mut tracker, &mut target, 1, &elements)?;
    report.check(
        &format!("{name}: idle second render"),
        damage.is_none(),
        format!("damage {damage:?}"),
    );

    // The pointer on "Guest": the last level changes, nothing else.
    let last = *levels.last().ok_or("a level")?;
    if let Some(state) = scene.host.state_mut(last) {
        state.hover = Some(row_id(241));
    }
    scene.host.invalidate(last);
    scene.settle(&mut deco);
    let (elements, _) = paint(renderer, &mut deco, &scene);
    let damage = render(renderer, &mut tracker, &mut target, 1, &elements)?.unwrap_or_default();
    let card = scene.host.rect(last).unwrap_or_default();
    let within = physical_rect(Point::default(), grow(card, 1), scale);
    report.check(
        &format!("{name}: a hovered row damages its level only"),
        !damage.is_empty() && damage.iter().all(|r| within.contains_rect(*r)),
        format!("damage {damage:?} within {within:?}"),
    );
    Ok(())
}
