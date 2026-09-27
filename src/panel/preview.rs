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
//! component appends its own (A): `panel-task-menu` (CMP.5, the focused app's task menu above its
//! cell).

use std::{error::Error, path::Path, time::Duration};

use smithay::{
    backend::renderer::{damage::OutputDamageTracker, Offscreen},
    utils::{Logical, Physical, Point, Rectangle, Scale, Transform},
};

use super::{
    bar::{Slot, CLOCK, LAUNCHER},
    component::{OpenMenu, PanelUi, PopupId, UiSurface, World},
    config::PanelConfig,
    fixtures,
    host::{CrossAlign, Edge, OutputView, Place, ShellHost, ShellId, SurfaceSpec},
    stats::PanelStats,
    tasks::{self, menu::TaskApp},
    theme::PanelTheme,
};
use crate::{
    decor::{physical_rect, Decorations, DecorationsConfig},
    render::VulkanRenderer,
    ui::{
        kit::{
            grow,
            paint::Painter,
            widgets::menu::{row_id, MenuStack},
            Frame, Prim, Rect, WidgetId,
        },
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
            preview_task_menu(renderer, decorations, &output, dir, report)?;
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
    // An icon the machine's theme does not have draws nothing (the opened apps').
    let icons = icon_prims(scene.frame());
    report.check(
        &format!("{name}: elements"),
        own <= prims && own + icons >= prims && !painter.provisional(),
        format!("{own} elements for {prims} primitives, {icons} of them icons"),
    );
    // The launcher, four pills, the divider, the four apps and the clock, in the user's order
    // (U3).
    let launcher = scene.widget(LAUNCHER);
    let clock = scene.widget(CLOCK);
    let bar = Rectangle::new(scene.origin(), scene.frame().size);
    report.check(
        &format!("{name}: the bar's items"),
        bar.size.h == 46
            && bar.loc.y + bar.size.h == host_size.h
            && launcher.loc.x == 4
            && clock.loc.x + clock.size.w == host_size.w - 4
            && scene.frame().hits.len() == 1 + 4 + 4 + 1,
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

/// How many of `frame`'s primitives are icons.
fn icon_prims(frame: &Frame) -> usize {
    frame
        .prims
        .iter()
        .filter(|prim| matches!(prim, Prim::Icon { .. }))
        .count()
}

/// The task menu scene at `output` (CMP.5, 04 §2.5's `panel-task-menu`): the bar with the task
/// menu of the focused app (Konsole: its desktop action, New window, Close all windows, Force
/// kill) open above its cell, the pointer on its first row; checked as the bar is, then a second
/// idle render damages nothing and moving the pointer to the next row damages those two rows
/// only. The menu's shadow is the host's (KIT.14's scenes check it), not drawn here.
pub(crate) fn preview_task_menu(
    renderer: &mut VulkanRenderer,
    decorations: &DecorationsConfig,
    output: &PreviewOutput,
    dir: &Path,
    report: &mut Report,
) -> Result<(), Box<dyn Error>> {
    let name = output.name("panel-task-menu");
    let host_size = output.logical();
    let scale = Scale::from(output.scale);
    let mut deco = Decorations::new(decorations);
    deco.text_renderer();
    let mut scene = BarScene::new(decorations, output);
    let model = fixtures::model();
    for component in &mut scene.ui.components {
        component.model_changed(&model, &scene.ui.world);
    }
    scene.settle(&mut deco);

    // The focused app's menu, as a right click on its cell opens it.
    let owner = scene
        .ui
        .components
        .iter()
        .position(|component| component.slot() == Slot::Tasks)
        .expect("the opened apps");
    let apps: Vec<TaskApp> = model.apps().map(TaskApp::of).collect();
    let desk = &scene.ui.world.desk;
    let group = tasks::groups(desk, &[])
        .into_iter()
        .find(|group| group.active(desk).is_some())
        .expect("a focused app");
    let cell = scene.widget(group.widget());
    let menu_model = tasks::menu::model(&group, tasks::menu::entry(&group, &apps));
    let place = Place::Anchored {
        anchor: cell,
        edge: Edge::Above,
        gap: 5,
        align: CrossAlign::Centre,
    };
    let stack = MenuStack::open(&mut scene.host, menu_model, place, fixtures::OUTPUT, None, scene.now);
    let root = stack.root().expect("the menu's root");
    scene.ui.surfaces.insert(root, UiSurface::Menu);
    scene.ui.menus.push(OpenMenu {
        owner,
        popup: PopupId::TaskMenu(group.key.clone()),
        output: fixtures::OUTPUT.to_owned(),
        stack,
    });
    let first = row_id(tasks::menu::ACTIONS);
    let hover_row = |scene: &mut BarScene, row: WidgetId| {
        if let Some(state) = scene.host.state_mut(root) {
            state.hover = Some(row);
        }
        scene.host.invalidate(root);
    };
    hover_row(&mut scene, first);
    scene.settle(&mut deco);

    let behind = backdrop(host_size);
    let no_pictures = Pictures::none();
    let (mut backdrop_painter, mut bar_painter, mut menu_painter) = (Painter::new(), Painter::new(), Painter::new());
    renderer.set_output_color(output.color);
    let mut target = renderer.create_buffer(output.fourcc(), (output.size.w, output.size.h).into())?;
    let mut tracker = OutputDamageTracker::new(output.size, scale, Transform::Normal);
    let menu_origin = |scene: &BarScene| scene.host.rect(root).expect("the menu is placed").loc;
    let mut paint = |renderer: &mut VulkanRenderer, deco: &mut Decorations, scene: &BarScene| {
        let menu = scene.host.frame(root).expect("the menu is laid out");
        let mut elements = menu_painter.elements(
            menu,
            menu_origin(scene),
            scale,
            renderer,
            deco,
            &no_pictures,
            &output.color,
        );
        let own = elements.len();
        elements.extend(bar_painter.elements(
            scene.frame(),
            scene.origin(),
            scale,
            renderer,
            deco,
            &no_pictures,
            &output.color,
        ));
        elements.extend(backdrop_painter.elements(
            &behind,
            (0, 0).into(),
            scale,
            renderer,
            deco,
            &no_pictures,
            &output.color,
        ));
        (elements, own, menu_painter.provisional())
    };

    let (elements, own, provisional) = paint(renderer, &mut deco, &scene);
    render(renderer, &mut tracker, &mut target, 0, &elements)?;
    let menu = scene.host.frame(root).expect("the menu is laid out").clone();
    let prims = menu.prims.len();
    let icons = icon_prims(&menu);
    report.check(
        &format!("{name}: elements"),
        own <= prims && own + icons >= prims && !provisional,
        format!("{own} elements for {prims} primitives, {icons} of them icons"),
    );
    // Above the cell, 5 px over the bar, at least 240 wide, with the entries in their order.
    let at = Rectangle::new(menu_origin(&scene), menu.size);
    let labels: Vec<&str> = scene.ui.menus[0]
        .stack
        .model()
        .items
        .iter()
        .map(|item| item.label.as_str())
        .collect();
    report.check(
        &format!("{name}: the menu above its cell"),
        at.loc.y + at.size.h == cell.loc.y - 5
            && at.size.w >= tasks::menu::MENU_WIDTH
            && labels == ["New Tab", "New window", "", "Close all windows", "Force kill"],
        format!("menu {at:?}, cell {cell:?}, {labels:?}"),
    );
    let pixels = read(renderer, &target, output.fourcc())?;
    let path = dir.join(format!("{name}.png"));
    write_png(&path, output, &pixels)?;
    println!("wrote {}", path.display());
    check_pixels(
        &name,
        output,
        &pixels,
        &[
            (&behind, (0, 0).into()),
            (scene.frame(), scene.origin()),
            (&menu, at.loc),
        ],
        &no_pictures,
        report,
    );

    // Drawn again, nothing changed: nothing is damaged.
    scene.settle(&mut deco);
    let (elements, ..) = paint(renderer, &mut deco, &scene);
    let damage = render(renderer, &mut tracker, &mut target, 1, &elements)?;
    report.check(
        &format!("{name}: idle second render"),
        damage.is_none(),
        format!("damage {damage:?}"),
    );

    // The pointer moves down a row: those two rows change, nothing else.
    let second = row_id(tasks::menu::NEW_WINDOW);
    hover_row(&mut scene, second);
    scene.settle(&mut deco);
    let (elements, ..) = paint(renderer, &mut deco, &scene);
    let damage = render(renderer, &mut tracker, &mut target, 1, &elements)?.unwrap_or_default();
    let rows: Vec<Rect> = [first, second]
        .into_iter()
        .filter_map(|row| scene.host.widget_rect(root, row))
        .collect();
    report.check(
        &format!("{name}: moving along the menu damages two rows only"),
        rows.len() == 2 && damaged_exactly(&damage, &rows, scale),
        format!("damage {damage:?} within {rows:?}"),
    );
    Ok(())
}
