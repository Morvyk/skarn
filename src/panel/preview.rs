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
//! (the pointer over the launcher; 04 names the mixer's button, which is CMP.10's). `panel-bar`
//! also switches the shown workspace and checks that the pills' tween damages the pills only.
//! Each later component appends its own (A).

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
    workspaces::pill_widget,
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

    /// Workspace `active` of the fixture's output becomes the shown one, as the desk reports it.
    fn show_workspace(&mut self, active: &str) {
        for workspace in &mut self.ui.world.desk.workspaces {
            if !workspace.special {
                workspace.active = workspace.id == active;
            }
        }
        let mut changed = false;
        for component in &mut self.ui.components {
            changed |= component.desk_changed(&self.ui.world);
        }
        if changed {
            self.ui.bump(&mut self.host, self.bar);
        }
    }

    /// Lays the bar out `by` later (a frame of a running tween).
    fn step(&mut self, deco: &mut Decorations, by: Duration) {
        self.now += by;
        self.host.invalidate(self.bar);
        self.host
            .ensure_layouts(&self.ui, deco, &self.theme, self.now, &mut self.stats);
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

    // Workspace 3 becomes the shown one (03 §6.3): the pills' widths move over 150 ms within
    // their own room, so each frame of the tween damages the pills only.
    let first = scene.widget(pill_widget("1"));
    let last = scene.widget(pill_widget("4"));
    let pills = Rectangle::new(first.loc, (last.loc.x + last.size.w - first.loc.x, first.size.h).into());
    let within = physical_rect(Point::default(), grow(pills, 1), scale);
    scene.show_workspace("3");
    let mut frames = Vec::new();
    let frame_step = Duration::from_millis(50);
    for by in [Duration::ZERO, frame_step, frame_step, SETTLE] {
        scene.step(&mut deco, by);
        let (elements, _) = paint(renderer, &mut deco, &mut painter, &scene);
        let damage = render(renderer, &mut tracker, &mut target, 1, &elements)?.unwrap_or_default();
        frames.push(damage);
    }
    let widths = |id| scene.widget(pill_widget(id)).size.w;
    report.check(
        &format!("{name}: a workspace switch moves the pills only"),
        frames.iter().all(|damage| damage.iter().all(|r| within.contains_rect(*r)))
            // The tween's frames move pixels; out-cubic reaches its last pixel before 150 ms.
            && frames[1..3].iter().all(|damage| !damage.is_empty())
            && (widths("2"), widths("3")) == (24 + 4, 34 + 4),
        format!("damage {frames:?} within {within:?}"),
    );
    let pixels = read(renderer, &target, output.fourcc())?;
    check_pixels(
        &name,
        output,
        &pixels,
        &[(&behind, (0, 0).into()), (scene.frame(), scene.origin())],
        &no_pictures,
        report,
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
