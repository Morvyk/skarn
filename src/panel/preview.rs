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
//! (the pointer over the mixer's button). `panel-bar`
//! also switches the shown workspace and checks that the pills' tween damages the pills only.
//! Each later component appends its own (A): `panel-tray-menu` (CMP.8, the tray with a menu
//! three levels deep) and `panel-task-menu` (CMP.5, the focused app's task menu above its cell).
//!
//! The mixer's (CMP.10): `panel-mixer` (the Mixer tab above the volume button, with the output,
//! the input and three streams; setting the output's volume damages its level and slider and the
//! button only) and `panel-mixer-devices` (the Devices tab, one card switched off).
//!
//! The wallpaper's (CMP.13): `panel-wallpaper`, the band's picture under the picker with six
//! stand-in thumbnails, then the band's cross-fade to another picture.
//!
//! The control centre's (CMP.11): `panel-control-centre` (the popup above its button with the
//! weather over its bundled SVG, two players and the four dials; a second passing damages the ring
//! and the seek slider only, and a dial easing its own cell) and `panel-power` (the power grid over
//! the whole output, a tile hovered and then armed).
//!
//! The opened apps' hover preview (CMP.6): `panel-task-preview`, the focused app's preview above
//! its cell with stand-in pictures, a volume row and a player row.
//!
//! The clock's (CMP.3): `panel-tooltip` (its tooltip open: a second passing damages only the
//! tooltip's text) and `panel-calendar` (the calendar open above it, September 2026: a second
//! render damages nothing, and a minute passing only the clock). They open their surfaces as the
//! panel does, but without the popups' shadow and fade, which KIT.5's and KIT.14's scenes check.
//!
//! The lock screen's (CMP.14): `panel-lock`, one wrong attempt shown over the fixture's blurred
//! wallpaper (an in-memory picture of one colour, so the model can check it under its veil); a
//! key typed damages only the field.
//!
//! The polkit dialog's (CMP.15): `panel-polkit` (one identity) and `panel-polkit-identities`
//! (three, their list and the details open), shown by the modal manager over the stand-in desktop;
//! a key typed damages only the field.
//!
//! The launcher's (CMP.7): `panel-launcher` (the card open on the favourites above its button: a
//! second render damages nothing, the pointer coming onto an app damages only its cell) and
//! `panel-launcher-search` (All Apps searched for `pi`: the calculator's answer, the web row, the
//! app found).

use std::{error::Error, path::Path, sync::Arc, time::Duration};

use smithay::{
    backend::renderer::{damage::OutputDamageTracker, Offscreen},
    utils::{Logical, Physical, Point, Rectangle, Scale, Transform},
};

use super::{
    bar::{Slot, CLOCK, LAUNCHER},
    component::{OpenMenu, OpenPopup, OpenTooltip, PanelUi, PopupId, UiSurface, World},
    config::PanelConfig,
    fixtures,
    host::{Band, CrossAlign, Edge, OutputView, Place, ShadowStyle, ShellHost, ShellId, SurfaceSpec},
    mixer::{self, MIXER},
    notifications::{history, toast_duration, toasts::TOAST_LINE, Card, BELL},
    stats::PanelStats,
    tasks::{self, menu::TaskApp},
    theme::PanelTheme,
    workspaces::pill_widget,
};
use crate::{
    backend::render_elements::SkarnRenderElement,
    decor::{physical_rect, Decorations, DecorationsConfig},
    render::{VulkanRenderer, VulkanTexture},
    ui::{
        kit::{
            grow,
            paint::Painter,
            rect,
            widgets::{
                menu::{row_id, MenuStack},
                progress::progress_fill,
            },
            Frame, Prim, Rect, RichText, WidgetId,
        },
        preview::{backdrop, read, render, Pictures, PreviewOutput, Report},
    },
};

mod bt;
mod effects;
mod golden;
mod net;
mod net_popup;

pub(crate) use golden::configure as configure_goldens;

/// `ui::preview::write_png`, which also keeps an SDR render for its golden (see [`golden`]).
fn write_png(path: &Path, output: &PreviewOutput, pixels: &[u8]) -> Result<(), Box<dyn Error>> {
    crate::ui::preview::write_png(path, output, pixels)?;
    if let Some(name) = path.file_stem().and_then(|name| name.to_str()) {
        golden::rendered(name, output, pixels);
    }
    Ok(())
}

/// `ui::preview::check_pixels`, then the golden of the render of the same name, cropped to and
/// masked by the frames the model was built from.
fn check_pixels(
    name: &str,
    output: &PreviewOutput,
    pixels: &[u8],
    frames: &[(&Frame, Point<i32, Logical>)],
    pictures: &Pictures,
    report: &mut Report,
) {
    crate::ui::preview::check_pixels(name, output, pixels, frames, pictures, report);
    golden::checked(report, name, output, frames);
}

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
    /// The default bar: floating.
    fn new(decorations: &DecorationsConfig, output: &PreviewOutput) -> BarScene {
        BarScene::with_config(decorations, PanelConfig::default(), output)
    }

    /// The docked bar (`floating = false`).
    fn docked(decorations: &DecorationsConfig, output: &PreviewOutput) -> BarScene {
        let config = PanelConfig {
            floating: false,
            ..PanelConfig::default()
        };
        BarScene::with_config(decorations, config, output)
    }

    fn with_config(decorations: &DecorationsConfig, config: PanelConfig, output: &PreviewOutput) -> BarScene {
        let theme = PanelTheme::from_config(decorations, &config, 1);
        let now = Duration::from_secs(10);
        let mut host = ShellHost::new();
        host.set_output(fixtures::OUTPUT, output.logical(), output.scale, OutputView::default());
        let bar = host.open(SurfaceSpec::bar(fixtures::OUTPUT), now);
        let mut ui = PanelUi::default();
        let mut world = World::new(theme.clone(), config);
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
            .open(SurfaceSpec::tooltip(fixtures::OUTPUT, anchor, self.bar, Edge::Above), self.now);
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
    // The goldens' fingerprint: the fonts this machine draws the text with.
    golden::begin(&mut Decorations::new(decorations))?;
    golden::begin_effects()?;
    for scale in SCALES {
        for hdr in [false, true] {
            let size = (
                (f64::from(fixtures::OUTPUT_SIZE.0) * scale).round() as i32,
                (f64::from(fixtures::OUTPUT_SIZE.1) * scale).round() as i32,
            );
            let output = PreviewOutput::new(size.into(), scale, hdr);
            preview_bar(renderer, decorations, &output, dir, report)?;
            preview_bar_reactive(renderer, decorations, &output, dir, report)?;
            preview_notifications(renderer, decorations, &output, dir, report)?;
            preview_tray_menu(renderer, decorations, &output, dir, report)?;
            preview_clock(renderer, decorations, &output, dir, report)?;
            preview_task_menu(renderer, decorations, &output, dir, report)?;
            preview_launcher(renderer, decorations, &output, dir, report)?;
            preview_lock(renderer, decorations, &output, dir, report)?;
            preview_mixer(renderer, decorations, &output, dir, report)?;
            net::preview_net(renderer, decorations, &output, dir, report)?;
            bt::preview_bt(renderer, decorations, &output, dir, report)?;
            net_popup::run(renderer, decorations, &output, dir, report)?;
            preview_wallpaper(renderer, decorations, &output, dir, report)?;
            preview_task_preview(renderer, decorations, &output, dir, report)?;
            preview_control_centre(renderer, decorations, &output, dir, report)?;
            preview_power_grid(renderer, decorations, &output, dir, report)?;
            preview_clipboard(renderer, decorations, &output, dir, report)?;
            preview_polkit(renderer, decorations, &output, dir, report)?;
            // The effects scenes: their own config and decorations, whatever the user's say.
            effects::run(renderer, &output, dir, report)?;
        }
    }
    golden::finish(report)
}

/// The bar scenes at `output`: `panel-bar` and `panel-bar-hover` (the floating bar, the default)
/// and `panel-bar-docked` and `panel-bar-docked-hover` (`floating = false`), with their checks.
pub(crate) fn preview_bar(
    renderer: &mut VulkanRenderer,
    decorations: &DecorationsConfig,
    output: &PreviewOutput,
    dir: &Path,
    report: &mut Report,
) -> Result<(), Box<dyn Error>> {
    bar_scenes(renderer, decorations, output, dir, report, true)?;
    bar_scenes(renderer, decorations, output, dir, report, false)
}

/// The reactive bar's states (`[panel] reactive_maximized`, `visibility`; docs/PANEL.md): the
/// flush and square bar is `panel-bar-docked` and the floating one `panel-bar`; between them
/// `panel-bar-flattening` is the bar half way through the 180 ms it takes to go flush under a
/// maximized window (margin 4, radius half), and `panel-bar-hidden` an autohiding bar away:
/// nothing but the desktop, no bar element at all.
pub(crate) fn preview_bar_reactive(
    renderer: &mut VulkanRenderer,
    decorations: &DecorationsConfig,
    output: &PreviewOutput,
    dir: &Path,
    report: &mut Report,
) -> Result<(), Box<dyn Error>> {
    use super::react::{Facts, Settings};
    let host_size = output.logical();
    let scale = Scale::from(output.scale);
    let mut deco = Decorations::new(decorations);
    deco.text_renderer();
    let behind = backdrop(host_size);
    let no_pictures = Pictures::none();
    renderer.set_output_color(output.color);

    // Half way through going flush.
    let name = output.name("panel-bar-flattening");
    let mut scene = BarScene::new(decorations, output);
    scene.settle(&mut deco);
    let began = scene.now;
    scene.host.react_force_flat(fixtures::OUTPUT, began);
    scene.step(&mut deco, Duration::from_millis(90));
    let shape = scene.host.bar_shape_at(fixtures::OUTPUT, &scene.theme, scene.now);
    report.check(
        &format!("{name}: the margin and radius are part of the way"),
        shape.floating && shape.margin > 0 && shape.margin < 8 && shape.radius > 0 && shape.radius < scene.theme.bar_radius,
        format!("{shape:?}"),
    );
    let bar = Rectangle::new(scene.origin(), scene.frame().size);
    report.check(
        &format!("{name}: the card keeps to the strip of its shape"),
        bar.loc.y + bar.size.h == host_size.h - shape.margin && bar.loc.x == shape.margin,
        format!("{bar:?} for {shape:?}"),
    );
    let mut painter = Painter::new();
    let mut backdrop_painter = Painter::new();
    let mut elements = painter.elements(
        scene.frame(),
        scene.origin(),
        scale,
        renderer,
        &mut deco,
        &no_pictures,
        &output.color,
    );
    elements.extend(backdrop_painter.elements(&behind, (0, 0).into(), scale, renderer, &mut deco, &no_pictures, &output.color));
    let mut target = renderer.create_buffer(output.fourcc(), (output.size.w, output.size.h).into())?;
    let mut tracker = OutputDamageTracker::new(output.size, scale, Transform::Normal);
    render(renderer, &mut tracker, &mut target, 0, &elements)?;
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

    // Flush at the end: the docked strip, as `panel-bar-docked`.
    scene.step(&mut deco, Duration::from_millis(200));
    let end = scene.host.bar_shape_at(fixtures::OUTPUT, &scene.theme, scene.now);
    report.check(
        &format!("{name}: it arrives flush, square and docked"),
        (end.margin, end.radius, end.floating, end.reserved()) == (0, 0, false, 46),
        format!("{end:?}"),
    );

    // An autohiding bar away: not in the scene.
    let name = output.name("panel-bar-hidden");
    let mut scene = BarScene::new(decorations, output);
    scene.settle(&mut deco);
    let settings = Settings {
        visibility: super::config::PanelVisibility::Autohide,
        delay: Duration::ZERO,
        ..Settings::default()
    };
    scene.host.set_react_settings(settings);
    scene.host.react_step(fixtures::OUTPUT, &Facts::default(), scene.now);
    scene.now += Duration::from_millis(400);
    report.check(
        &format!("{name}: the bar is not drawn and takes no input"),
        !scene.host.bar_drawn(fixtures::OUTPUT, scene.now) && !scene.host.bar_takes_input(fixtures::OUTPUT),
        format!("{:?}", scene.host.react(fixtures::OUTPUT)),
    );
    let mut elements = backdrop_painter.elements(&behind, (0, 0).into(), scale, renderer, &mut deco, &no_pictures, &output.color);
    let mut target = renderer.create_buffer(output.fourcc(), (output.size.w, output.size.h).into())?;
    let mut tracker = OutputDamageTracker::new(output.size, scale, Transform::Normal);
    render(renderer, &mut tracker, &mut target, 0, &elements)?;
    elements.clear();
    let pixels = read(renderer, &target, output.fourcc())?;
    let path = dir.join(format!("{name}.png"));
    write_png(&path, output, &pixels)?;
    println!("wrote {}", path.display());
    check_pixels(&name, output, &pixels, &[(&behind, (0, 0).into())], &no_pictures, report);
    Ok(())
}

fn bar_scenes(
    renderer: &mut VulkanRenderer,
    decorations: &DecorationsConfig,
    output: &PreviewOutput,
    dir: &Path,
    report: &mut Report,
    floating: bool,
) -> Result<(), Box<dyn Error>> {
    let (name, hover_name) = if floating {
        (output.name("panel-bar"), output.name("panel-bar-hover"))
    } else {
        (output.name("panel-bar-docked"), output.name("panel-bar-docked-hover"))
    };
    let host_size = output.logical();
    let scale = Scale::from(output.scale);
    let mut deco = Decorations::new(decorations);
    // The preview may wait for the fonts; the panel never does.
    deco.text_renderer();
    let mut scene = if floating {
        BarScene::new(decorations, output)
    } else {
        BarScene::docked(decorations, output)
    };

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
    // The launcher, four pills, the divider, the four apps, the bell, the mixer, the control centre and the clock, in
    // the user's order (U3).
    let launcher = scene.widget(LAUNCHER);
    let clock = scene.widget(CLOCK);
    let bar = Rectangle::new(scene.origin(), scene.frame().size);
    // A floating bar's card is 8 px in from the sides and the bottom.
    let gap = if floating { 8 } else { 0 };
    report.check(
        &format!("{name}: the bar's items"),
        bar.size.h == 46
            && bar.loc.y + bar.size.h == host_size.h - gap
            && bar.loc.x == gap
            && launcher.loc.x == gap + 4
            && clock.loc.x + clock.size.w == host_size.w - gap - 4
            && scene.frame().hits.len() == 1 + 4 + 4 + 1 + 1 + 1 + 1,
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

    // The pointer comes onto the mixer's button: its highlight fades in, nothing else changes.
    let mixer = scene.widget(MIXER);
    scene.hover(Some(MIXER));
    scene.settle(&mut deco);
    let (elements, _) = paint(renderer, &mut deco, &mut painter, &scene);
    let damage = render(renderer, &mut tracker, &mut target, 1, &elements)?.unwrap_or_default();
    let within = physical_rect(Point::default(), grow(mixer, 1), scale);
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
        damaged_exactly(&damage, &[mixer, clock], scale),
        format!("damage {damage:?} within {mixer:?} and {clock:?}"),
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
            // An icon the machine's theme does not have draws nothing (the opened apps').
            let prims = frame.prims.len();
            whole &= own.len() <= prims && own.len() + icon_prims(frame) >= prims && !painter.provisional();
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
    report.check(
        &format!("{name}: elements"),
        whole,
        "one element per primitive but missing icons",
    );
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
    report.check(
        &format!("{name}: elements"),
        whole,
        "one element per primitive but missing icons",
    );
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
            && card.size.w == super::calendar::WIDTH
            && label("calendar:time").as_deref() == Some("14:05:10")
            && label("calendar:year").as_deref() == Some("Day 270 of 365, 73.9%")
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

    // A second passes: the popup asks for seconds, and only its time line changes.
    let time_line = |scene: &BarScene| {
        let anchors = scene.host.anchors(fixtures::OUTPUT, &scene.ui);
        anchors
            .iter()
            .find(|anchor| anchor.key == "calendar:time")
            .map(|anchor| (anchor.rect, anchor.label.clone()))
            .unwrap_or_default()
    };
    scene.advance_wall(Duration::from_secs(1));
    scene.settle(&mut deco);
    let (elements, _) = layers.elements(renderer, &mut deco, &scene, &surfaces, output);
    let damage = render(renderer, &mut tracker, &mut target, 1, &elements)?.unwrap_or_default();
    let (time, shown) = time_line(&scene);
    report.check(
        &format!("{name}: a second damages the time line only"),
        shown.as_deref() == Some("14:05:11") && damaged_exactly(&damage, &[time], scale),
        format!("{shown:?}, damage {damage:?} at {time:?}"),
    );

    // A minute passes: the clock and the time line change, not the rest of the calendar.
    scene.advance_wall(Duration::from_secs(59));
    scene.settle(&mut deco);
    let (elements, _) = layers.elements(renderer, &mut deco, &scene, &surfaces, output);
    let damage = render(renderer, &mut tracker, &mut target, 1, &elements)?.unwrap_or_default();
    let (time, _) = time_line(&scene);
    report.check(
        &format!("{name}: a minute damages the clock and the time line only"),
        damaged_exactly(&damage, &[clock, time], scale),
        format!("damage {damage:?} at {clock:?} and {time:?}"),
    );
    Ok(())
}

/// Whether two renders of one frame are the same picture: within a level of 255 on an SDR output
/// and a few units of the last place of each half-float channel on an HDR one (a rounded edge
/// drawn twice, or blending in another order, rounds differently). A stale glyph is far more.
fn same_picture(a: &[u8], b: &[u8], bytes_per_pixel: usize) -> bool {
    if bytes_per_pixel != 8 {
        return a.iter().zip(b).all(|(x, y)| x.abs_diff(*y) <= 1);
    }
    a.chunks_exact(2).zip(b.chunks_exact(2)).all(|(x, y)| {
        let (x, y) = (u16::from_le_bytes([x[0], x[1]]), u16::from_le_bytes([y[0], y[1]]));
        x.abs_diff(y) <= 16
    })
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

// ---- notifications (CMP.9) ----------------------------------------------------------------

/// The history popup and the toasts over the fixture's bar, filled from the fixture's model.
struct NotificationScene {
    bar: BarScene,
    /// The surfaces over the bar, front to back.
    surfaces: Vec<ShellId>,
    /// Their painters, the bar's and the desktop's.
    painters: Vec<Painter>,
    bar_painter: Painter,
    backdrop_painter: Painter,
}

impl NotificationScene {
    /// The bar with the fixture's model: the bell shows the history's count.
    fn new(decorations: &DecorationsConfig, output: &PreviewOutput, deco: &mut Decorations) -> NotificationScene {
        let mut bar = BarScene::new(decorations, output);
        let model = fixtures::model();
        let ui = &mut bar.ui;
        for component in &mut ui.components {
            component.model_changed(&model, &ui.world);
        }
        bar.settle(deco);
        NotificationScene {
            bar,
            surfaces: Vec::new(),
            painters: Vec::new(),
            bar_painter: Painter::new(),
            backdrop_painter: Painter::new(),
        }
    }

    /// Opens the history above the bell, as a click on it does.
    fn open_history(&mut self, deco: &mut Decorations) -> ShellId {
        let scene = &mut self.bar;
        let bell = scene.widget(BELL);
        let ui = &mut scene.ui;
        let (world, components) = (&ui.world, &mut ui.components);
        let cx = world.cx(fixtures::OUTPUT, None);
        let popup = components
            .iter_mut()
            .find_map(|component| component.popup(&PopupId::Notifications, &cx))
            .expect("the bell has its popup");
        let spec = SurfaceSpec {
            shadow: Some(ShadowStyle::POPUP),
            ..SurfaceSpec::new(
                Band::Popup,
                fixtures::OUTPUT,
                Place::Anchored {
                    anchor: bell,
                    edge: Edge::Above,
                    gap: 5,
                    align: CrossAlign::Centre,
                },
            )
        };
        let id = scene.host.open(spec, scene.now);
        ui.surfaces.insert(id, UiSurface::Popup);
        ui.popup = Some(OpenPopup {
            id,
            output: fixtures::OUTPUT.to_owned(),
            button: Some((scene.bar, BELL)),
            popup,
        });
        self.surfaces.push(id);
        self.painters.push(Painter::new());
        scene.settle(deco);
        id
    }

    /// Two toasts, as `panel_toasts_sync` opens them: the fixture's newest notification at half
    /// its time (the newer, nearest the bar) over the one before it with `older_left` of its
    /// time left.
    fn toast(&mut self, deco: &mut Decorations, older_left: f64) -> (ShellId, ShellId) {
        let scene = &mut self.bar;
        let model = fixtures::model();
        let now = scene.now;
        let ui = &mut scene.ui;
        let notifications = fixtures::notifications();
        let (older, newer) = (&notifications[3], &notifications[4]);
        for (notification, left) in [(older, older_left), (newer, 0.5)] {
            let card = std::sync::Arc::new(Card::new(notification, &model, &ui.world.desk));
            let duration = toast_duration(notification, &ui.world).expect("not critical");
            // Started as long ago as leaves `left` of it now.
            let started = now.saturating_sub(duration.mul_f64(1.0 - left));
            ui.toasts.arrive(card, Some(duration), started);
        }
        let (opened, gone) = ui
            .toasts
            .place(&mut scene.host, deco, &ui.world, Some(fixtures::OUTPUT), now);
        assert!(gone.is_empty() && opened.len() == 2, "both toasts fit");
        for id in &opened {
            ui.surfaces.insert(*id, UiSurface::Toast);
        }
        // The newer is opened last and drawn in front.
        self.surfaces.extend(opened.iter().rev());
        self.painters.extend([Painter::new(), Painter::new()]);
        scene.settle(deco);
        (opened[0], opened[1])
    }

    fn frame(&self, id: ShellId) -> &Frame {
        self.bar.host.frame(id).expect("the surface is laid out")
    }

    fn rect(&self, id: ShellId) -> Rect {
        self.bar.host.rect(id).expect("the surface is placed")
    }

    /// Every surface's render elements, front to back, over the bar and the desktop; how many are
    /// the scene's own (the desktop's are not), and whether an icon is still on its way.
    fn paint(
        &mut self,
        renderer: &mut VulkanRenderer,
        deco: &mut Decorations,
        behind: &Frame,
        output: &PreviewOutput,
    ) -> (Vec<SkarnRenderElement>, usize, bool) {
        let scale = Scale::from(output.scale);
        let no_pictures = Pictures::none();
        let mut elements = Vec::new();
        let mut pending = false;
        for (id, painter) in self.surfaces.iter().zip(&mut self.painters) {
            let frame = self.bar.host.frame(*id).expect("laid out");
            let origin = self.bar.host.rect(*id).expect("placed").loc;
            elements.extend(painter.elements(frame, origin, scale, renderer, deco, &no_pictures, &output.color));
            pending |= painter.pending();
        }
        elements.extend(self.bar_painter.elements(
            self.bar.frame(),
            self.bar.origin(),
            scale,
            renderer,
            deco,
            &no_pictures,
            &output.color,
        ));
        let own = elements.len();
        elements.extend(self.backdrop_painter.elements(
            behind,
            (0, 0).into(),
            scale,
            renderer,
            deco,
            &no_pictures,
            &output.color,
        ));
        (elements, own, pending)
    }

    /// Every frame of the scene with its origin, back to front, for the CPU model.
    fn layers<'a>(&'a self, behind: &'a Frame) -> Vec<(&'a Frame, Point<i32, Logical>)> {
        let mut layers = vec![(behind, Point::default()), (self.bar.frame(), self.bar.origin())];
        for id in self.surfaces.iter().rev() {
            layers.push((self.frame(*id), self.rect(*id).loc));
        }
        layers
    }

    /// How many primitives the scene's own frames hold, and how many of them are icons (a theme
    /// icon this machine does not have draws nothing).
    fn prims(&self) -> (usize, usize) {
        let frames = std::iter::once(self.bar.frame()).chain(self.surfaces.iter().map(|id| self.frame(*id)));
        frames.fold((0, 0), |(all, icons), frame| {
            let own = frame
                .prims
                .iter()
                .filter(|prim| matches!(prim, Prim::Icon { .. }))
                .count();
            (all + frame.prims.len(), icons + own)
        })
    }
}

/// Renders `scene` until no icon is on its way (the raster thread looks them up), for at most
/// about a second; returns the last render's elements and how many are the scene's own.
fn render_settled(
    renderer: &mut VulkanRenderer,
    deco: &mut Decorations,
    scene: &mut NotificationScene,
    behind: &Frame,
    output: &PreviewOutput,
    tracker: &mut OutputDamageTracker,
    target: &mut VulkanTexture,
) -> Result<usize, Box<dyn Error>> {
    let mut age = 0;
    for _ in 0..200 {
        deco.images_mut().begin_frame(renderer);
        let (elements, own, pending) = scene.paint(renderer, deco, behind, output);
        render(renderer, tracker, target, age, &elements)?;
        age = 1;
        if !pending {
            return Ok(own);
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    let (elements, own, _) = scene.paint(renderer, deco, behind, output);
    render(renderer, tracker, target, 1, &elements)?;
    Ok(own)
}

/// The notification scenes at `output`: `panel-notifications` (the history popup above the
/// bell) and `panel-toasts` (two toasts, the newer at half its line), with their checks.
pub(crate) fn preview_notifications(
    renderer: &mut VulkanRenderer,
    decorations: &DecorationsConfig,
    output: &PreviewOutput,
    dir: &Path,
    report: &mut Report,
) -> Result<(), Box<dyn Error>> {
    let scale = Scale::from(output.scale);
    let host_size = output.logical();
    let behind = backdrop(host_size);
    let no_pictures = Pictures::none();
    renderer.set_output_color(output.color);

    // The history.
    let name = output.name("panel-notifications");
    let mut deco = Decorations::new(decorations);
    deco.text_renderer();
    let mut scene = NotificationScene::new(decorations, output, &mut deco);
    let popup = scene.open_history(&mut deco);
    let mut target = renderer.create_buffer(output.fourcc(), (output.size.w, output.size.h).into())?;
    let mut tracker = OutputDamageTracker::new(output.size, scale, Transform::Normal);
    let own = render_settled(
        renderer,
        &mut deco,
        &mut scene,
        &behind,
        output,
        &mut tracker,
        &mut target,
    )?;
    let (prims, icons) = scene.prims();
    report.check(
        &format!("{name}: elements"),
        own <= prims && own + icons >= prims,
        format!("{own} elements for {prims} primitives, {icons} of them icons"),
    );
    let at = scene.rect(popup);
    let bar = Rectangle::new(scene.bar.origin(), scene.bar.frame().size);
    let bell = scene.bar.widget(BELL);
    let cards = scene.frame(popup).stops.len();
    report.check(
        &format!("{name}: the history above its bell"),
        at.size.w == 400
            && at.loc.y + at.size.h == bar.loc.y - 5
            && at.loc.x <= bell.loc.x + bell.size.w
            && at.loc.x + at.size.w >= bell.loc.x
            && cards >= 5,
        format!("popup {at:?}, bell {bell:?}, {cards} focus stops"),
    );
    let pixels = read(renderer, &target, output.fourcc())?;
    let path = dir.join(format!("{name}.png"));
    write_png(&path, output, &pixels)?;
    println!("wrote {}", path.display());
    check_pixels(&name, output, &pixels, &scene.layers(&behind), &no_pictures, report);

    // Drawn again, nothing changed: nothing is damaged.
    let (elements, ..) = scene.paint(renderer, &mut deco, &behind, output);
    let damage = render(renderer, &mut tracker, &mut target, 1, &elements)?;
    report.check(
        &format!("{name}: idle second render"),
        damage.is_none(),
        format!("damage {damage:?}"),
    );

    // A minute on: only the age labels read something else (the bar is not laid out again).
    let ui = &mut scene.bar.ui;
    ui.world.wall.unix_ms += 60_000;
    if let Some(open) = ui.popup.as_mut() {
        open.popup.wall_changed(&ui.world);
    }
    ui.bump(&mut scene.bar.host, popup);
    let bar_scene = &mut scene.bar;
    bar_scene.host.ensure_layouts(
        &bar_scene.ui,
        &mut deco,
        &bar_scene.theme,
        bar_scene.now,
        &mut bar_scene.stats,
    );
    let (elements, ..) = scene.paint(renderer, &mut deco, &behind, output);
    let damage = render(renderer, &mut tracker, &mut target, 1, &elements)?.unwrap_or_default();
    let origin = scene.rect(popup).loc;
    let age_widgets: Vec<WidgetId> = history(&fixtures::model(), &fixtures::desk())
        .iter()
        .map(|card| card.age_widget())
        .collect();
    let ages: Vec<Rect> = scene
        .frame(popup)
        .prims
        .iter()
        .filter(|prim| age_widgets.contains(&prim.key().0))
        .map(|prim| {
            let mut r = prim.rect();
            r.loc += origin;
            r
        })
        .collect();
    let allowed: Vec<Rectangle<i32, Physical>> = ages
        .iter()
        .map(|r| physical_rect(Point::default(), grow(*r, 1), scale))
        .collect();
    report.check(
        &format!("{name}: an age tick damages the age labels only"),
        !damage.is_empty()
            && !ages.is_empty()
            && damage
                .iter()
                .all(|r| allowed.iter().any(|allowed| allowed.contains_rect(*r))),
        format!("damage {damage:?} within {allowed:?}"),
    );

    // The toasts.
    let name = output.name("panel-toasts");
    let mut deco = Decorations::new(decorations);
    deco.text_renderer();
    let mut scene = NotificationScene::new(decorations, output, &mut deco);
    let (older, newer) = scene.toast(&mut deco, 0.8);
    let mut target = renderer.create_buffer(output.fourcc(), (output.size.w, output.size.h).into())?;
    let mut tracker = OutputDamageTracker::new(output.size, scale, Transform::Normal);
    let own = render_settled(
        renderer,
        &mut deco,
        &mut scene,
        &behind,
        output,
        &mut tracker,
        &mut target,
    )?;
    let (prims, icons) = scene.prims();
    report.check(
        &format!("{name}: elements"),
        own <= prims && own + icons >= prims,
        format!("{own} elements for {prims} primitives, {icons} of them icons"),
    );
    let (old_at, new_at) = (scene.rect(older), scene.rect(newer));
    let line = scene.frame(newer).prims.iter().find_map(|prim| match prim {
        Prim::Fill { key, rect, .. } if key.0 == TOAST_LINE => Some(*rect),
        _ => None,
    });
    let half = progress_fill(new_at.size.w - 8, 0.5);
    report.check(
        &format!("{name}: stacked at the bottom right, the newer at half its line"),
        new_at.loc.x + new_at.size.w == host_size.w - 10
            && new_at.loc.y + new_at.size.h == bar.loc.y - 5
            && old_at.loc.y + old_at.size.h == new_at.loc.y - 8
            && new_at.size.w == 380
            && line.is_some_and(|line| line.size.w == half && line.loc.y + line.size.h == new_at.size.h),
        format!("older {old_at:?}, newer {new_at:?}, line {line:?} (half: {half})"),
    );
    let pixels = read(renderer, &target, output.fourcc())?;
    let path = dir.join(format!("{name}.png"));
    write_png(&path, output, &pixels)?;
    println!("wrote {}", path.display());
    check_pixels(&name, output, &pixels, &scene.layers(&behind), &no_pictures, report);

    let (elements, ..) = scene.paint(renderer, &mut deco, &behind, output);
    let damage = render(renderer, &mut tracker, &mut target, 1, &elements)?;
    report.check(
        &format!("{name}: idle second render"),
        damage.is_none(),
        format!("damage {damage:?}"),
    );

    // The newer's line reaches its next pixel: that line alone changes.
    let step = scene
        .bar
        .ui
        .toasts
        .next_change(newer, scene.bar.now)
        .expect("a running toast names its next step");
    scene.bar.now = step;
    scene.bar.host.invalidate(newer);
    let bar_scene = &mut scene.bar;
    bar_scene
        .host
        .ensure_layouts(&bar_scene.ui, &mut deco, &bar_scene.theme, step, &mut bar_scene.stats);
    let (elements, ..) = scene.paint(renderer, &mut deco, &behind, output);
    let damage = render(renderer, &mut tracker, &mut target, 1, &elements)?.unwrap_or_default();
    let within = line.map(|line| {
        let track = rect(new_at.loc.x, new_at.loc.y + line.loc.y, new_at.size.w, line.size.h);
        physical_rect(Point::default(), grow(track, 1), scale)
    });
    report.check(
        &format!("{name}: a line step damages the line only"),
        !damage.is_empty() && within.is_some_and(|within| damage.iter().all(|r| within.contains_rect(*r))),
        format!("damage {damage:?} within {within:?}"),
    );
    Ok(())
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

// ---- the mixer (CMP.10) -------------------------------------------------------------------

/// The mixer's scenes at `output` (04 §2.5): `panel-mixer`, the popup's Mixer tab above the volume
/// button with the fixture's audio (its output at 45 %, its input, three streams; the headset's
/// card is off, so its sink is left out), and `panel-mixer-devices`, its Devices tab. Each is
/// checked against the CPU model, its anchors and an idle second render; setting the output to
/// 65 % (as a drag shows it) damages the output's toggle, percentage and slider and the button
/// only. The popup's shadow is the host's (KIT.14's scenes check it), not drawn here.
pub(crate) fn preview_mixer(
    renderer: &mut VulkanRenderer,
    decorations: &DecorationsConfig,
    output: &PreviewOutput,
    dir: &Path,
    report: &mut Report,
) -> Result<(), Box<dyn Error>> {
    use skarn_panel_proto::{
        common::DomainSet,
        panel::{AudioDevice, Object},
    };

    use super::{
        component::PanelActivation,
        core::{model::Staged, ControlKey, ControlValue},
        host::MouseButton,
    };

    let host_size = output.logical();
    let scale = Scale::from(output.scale);
    let mut deco = Decorations::new(decorations);
    // The preview may wait for the fonts; the panel never does.
    deco.text_renderer();
    renderer.set_output_color(output.color);
    let no_pictures = Pictures::none();
    let mut target = renderer.create_buffer(output.fourcc(), (output.size.w, output.size.h).into())?;

    let name = output.name("panel-mixer");
    let mut scene = BarScene::new(decorations, output);
    let model = fixtures::model();
    for component in &mut scene.ui.components {
        component.model_changed(&model, &scene.ui.world);
    }
    scene.ui.bump(&mut scene.host, scene.bar);
    scene.settle(&mut deco);
    let popup = scene.open_popup(PopupId::Mixer);
    scene.settle(&mut deco);
    let surfaces = [scene.bar, popup];
    let mut layers = Layers::new(host_size);
    let mut tracker = OutputDamageTracker::new(output.size, scale, Transform::Normal);
    let started = std::time::Instant::now();
    let (elements, whole) = layers.elements(renderer, &mut deco, &scene, &surfaces, output);
    println!("  {name}: paint {:?}", started.elapsed());
    render(renderer, &mut tracker, &mut target, 0, &elements)?;
    report.check(
        &format!("{name}: elements"),
        whole,
        "one element per primitive but missing icons",
    );
    let card = scene.host.rect(popup).unwrap_or_default();
    let button = scene.widget(MIXER);
    let anchors = scene.host.anchors(fixtures::OUTPUT, &scene.ui);
    let anchor = |key: &str| anchors.iter().find(|anchor| anchor.key == key);
    let label = |key: &str| anchor(key).and_then(|anchor| anchor.label.clone());
    let streams: Vec<&str> = anchors
        .iter()
        .filter(|anchor| anchor.key.starts_with("mixer:stream:") && anchor.key.matches(':').count() == 2)
        .map(|anchor| anchor.key.as_str())
        .collect();
    let popup_anchor = anchors
        .iter()
        .find(|anchor| anchor.key == "mixer" && anchor.rect == card);
    let button_anchor = anchors
        .iter()
        .find(|anchor| anchor.key == "mixer" && anchor.rect == button);
    report.check(
        &format!("{name}: the mixer"),
        popup_anchor.is_some()
            && button_anchor.is_some_and(|anchor| anchor.state.open && anchor.label.as_deref() == Some("45%"))
            && anchor("mixer:tab:mixer").is_some_and(|anchor| anchor.state.selected)
            && label("mixer:output").as_deref() == Some("Built-in Audio Analog Stereo")
            && label("mixer:output:slider").as_deref() == Some("45%")
            && label("mixer:input:slider").as_deref() == Some("30%")
            && label("mixer:stream:50").as_deref() == Some("Firefox · Built-in Audio Analog Stereo")
            && anchor("mixer:stream:51:mute").is_some_and(|anchor| anchor.state.selected)
            && streams == ["mixer:stream:50", "mixer:stream:51", "mixer:stream:52"]
            && card.size.w == mixer::MIXER_WIDTH
            && card.loc.y + card.size.h + 5 == button.loc.y
            && card.loc.x + card.size.w <= host_size.w,
        format!(
            "card {card:?} above the button {button:?}, streams {streams:?}, {} anchors",
            anchors.len()
        ),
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

    // The output at 65 %, as its control shows it while dragged: its toggle (past 50 %), its
    // percentage and its slider change, and the button's glyph and caption; nothing else.
    let widgets: Vec<Rect> = mixer::node_widgets(fixtures::SPEAKERS)
        .iter()
        .filter_map(|widget| scene.host.widget_rect(popup, *widget))
        .chain([button])
        .collect();
    scene
        .ui
        .world
        .controls
        .insert(ControlKey::Volume(fixtures::SPEAKERS), ControlValue::Volume(0.65));
    scene.ui.bump(&mut scene.host, scene.bar);
    scene.ui.bump(&mut scene.host, popup);
    scene.settle(&mut deco);
    let (elements, _) = layers.elements(renderer, &mut deco, &scene, &surfaces, output);
    let damage = render(renderer, &mut tracker, &mut target, 1, &elements)?.unwrap_or_default();
    let anchors = scene.host.anchors(fixtures::OUTPUT, &scene.ui);
    let level = anchors
        .iter()
        .find(|anchor| anchor.key == "mixer:output:slider")
        .and_then(|anchor| anchor.label.clone());
    report.check(
        &format!("{name}: a volume damages its level and the button only"),
        widgets.len() == 4 && level.as_deref() == Some("65%") && damaged_exactly(&damage, &widgets, scale),
        format!("{level:?}, damage {damage:?} within {widgets:?}"),
    );

    // A drag walked down from 100 %, where the output's percentage reads what a stream's does:
    // every frame the damage tracker draws must be the picture a fresh full draw makes of the
    // same elements. (Two elements of one texture had one id, the tracker forgot where the
    // first was, and the old "100%"'s leading 1 stayed for good: "190%", "150%", "130%".) The
    // CPU model above knows fills, not text, so only this comparison sees it.
    let mut fresh_target = renderer.create_buffer(output.fourcc(), (output.size.w, output.size.h).into())?;
    let mut stale = Vec::new();
    for percent in (50..=100).rev() {
        scene.ui.world.controls.insert(
            ControlKey::Volume(fixtures::SPEAKERS),
            ControlValue::Volume(percent as f32 / 100.0),
        );
        scene.ui.bump(&mut scene.host, scene.bar);
        scene.ui.bump(&mut scene.host, popup);
        scene.settle(&mut deco);
        let (elements, _) = layers.elements(renderer, &mut deco, &scene, &surfaces, output);
        render(renderer, &mut tracker, &mut target, 1, &elements)?;
        let drawn = read(renderer, &target, output.fourcc())?;
        let mut fresh_tracker = OutputDamageTracker::new(output.size, scale, Transform::Normal);
        render(renderer, &mut fresh_tracker, &mut fresh_target, 0, &elements)?;
        let fresh = read(renderer, &fresh_target, output.fourcc())?;
        let bytes_per_pixel = drawn.len() / (output.size.w as usize * output.size.h as usize).max(1);
        if !same_picture(&drawn, &fresh, bytes_per_pixel) {
            stale.push(percent);
        }
    }
    report.check(
        &format!("{name}: a drag from 100 % to 50 % leaves no stale pixels"),
        stale.is_empty(),
        format!("the incremental draw differs from a fresh one at {stale:?}"),
    );

    // The Devices tab: a block per card, the headset's Off.
    let name = output.name("panel-mixer-devices");
    scene.ui.world.controls.clear();
    let ui = &mut scene.ui;
    let open = ui.popup.as_mut().expect("the mixer is open");
    let cx = ui.world.cx(fixtures::OUTPUT, None);
    let click = PanelActivation::Click {
        button: MouseButton::Left,
        double: false,
    };
    open.popup.activate(&cx, mixer::tab_widget(true), click);
    scene.ui.bump(&mut scene.host, scene.bar);
    scene.ui.bump(&mut scene.host, popup);
    scene.settle(&mut deco);
    let mut layers = Layers::new(host_size);
    let mut tracker = OutputDamageTracker::new(output.size, scale, Transform::Normal);
    let (elements, whole) = layers.elements(renderer, &mut deco, &scene, &surfaces, output);
    render(renderer, &mut tracker, &mut target, 0, &elements)?;
    report.check(
        &format!("{name}: elements"),
        whole,
        "one element per primitive but missing icons",
    );
    let card = scene.host.rect(popup).unwrap_or_default();
    let anchors = scene.host.anchors(fixtures::OUTPUT, &scene.ui);
    let anchor = |key: &str| anchors.iter().find(|anchor| anchor.key == key);
    let label = |key: &str| anchor(key).and_then(|anchor| anchor.label.clone());
    report.check(
        &format!("{name}: the devices"),
        anchor("mixer:tab:devices").is_some_and(|anchor| anchor.state.selected)
            && label("mixer:device:30").as_deref() == Some("Built-in Audio · Analog Stereo Duplex")
            && label("mixer:device:31").as_deref() == Some("HDMI / DisplayPort · Digital Stereo (HDMI) Output")
            && anchor("mixer:device:32")
                .is_some_and(|anchor| anchor.state.disabled && anchor.label.as_deref() == Some("USB Headset · Off"))
            && anchor("mixer:output").is_none()
            && card.loc.y + card.size.h + 5 == button.loc.y,
        format!("card {card:?}, {} anchors", anchors.len()),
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

    // Profiles switched as a click does it, the headset's "Off" staying on show: the HDMI card
    // goes Off (and reads what the headset's dropdown reads), back, and Off again. Every frame
    // must be what a fresh draw makes of it, or the card would show its old profile after the
    // click.
    let mut stale = Vec::new();
    for (step, active) in [(1, 0), (2, 3), (3, 0), (4, 3)] {
        let hdmi = fixtures::audio()
            .into_iter()
            .find_map(|object| match object {
                Object::AudioDevice(card) if card.id == fixtures::HDMI_CARD => Some(card),
                _ => None,
            })
            .expect("the fixture has the HDMI card");
        let mut model = fixtures::model();
        model
            .stage(Staged::Upsert(Object::AudioDevice(AudioDevice { active, ..hdmi })))
            .expect("the fixture stays within the bounds");
        model.apply_done().expect("the fixture applies");
        scene.ui.world.changed = DomainSet::AUDIO;
        for component in &mut scene.ui.components {
            component.model_changed(&model, &scene.ui.world);
        }
        let ui = &mut scene.ui;
        if let Some(open) = ui.popup.as_mut() {
            open.popup.model_changed(&model, &ui.world);
        }
        scene.ui.bump(&mut scene.host, scene.bar);
        scene.ui.bump(&mut scene.host, popup);
        scene.settle(&mut deco);
        let (elements, _) = layers.elements(renderer, &mut deco, &scene, &surfaces, output);
        render(renderer, &mut tracker, &mut target, 1, &elements)?;
        let drawn = read(renderer, &target, output.fourcc())?;
        let mut fresh_tracker = OutputDamageTracker::new(output.size, scale, Transform::Normal);
        render(renderer, &mut fresh_tracker, &mut fresh_target, 0, &elements)?;
        let fresh = read(renderer, &fresh_target, output.fourcc())?;
        let bytes_per_pixel = drawn.len() / (output.size.w as usize * output.size.h as usize).max(1);
        if !same_picture(&drawn, &fresh, bytes_per_pixel) {
            stale.push(step);
        }
    }
    report.check(
        &format!("{name}: a card's profile switched leaves no stale pixels"),
        stale.is_empty(),
        format!("the incremental draw differs from a fresh one at steps {stale:?}"),
    );
    Ok(())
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
            && labels
                == [
                    "New Tab",
                    "New window",
                    "Pin to panel",
                    "",
                    "Fullscreen",
                    "No screen cast",
                    "Close all windows",
                    "Force kill",
                ],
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

// ---- the lock screen (CMP.14) --------------------------------------------------------------

/// The lock screen at `output`: `panel-lock` (04 §2.5), the fixture's user over the fixture's
/// blurred wallpaper with one wrong attempt shown, and its checks: the picture under its veil
/// against the model (it counts as a fill of its colour at its opacity), one element per
/// primitive, the anchors, an idle second render that damages nothing, and a key typed into the
/// field that damages the field only and shows as a dot.
pub(crate) fn preview_lock(
    renderer: &mut VulkanRenderer,
    decorations: &DecorationsConfig,
    output: &PreviewOutput,
    dir: &Path,
    report: &mut Report,
) -> Result<(), Box<dyn Error>> {
    use super::lock_screen::{LockScreen, FIELD};
    use crate::ui::kit::image::ImageSource;

    let name = output.name("panel-lock");
    let host_size = output.logical();
    let scale = Scale::from(output.scale);
    let mut deco = Decorations::new(decorations);
    // The preview may wait for the fonts; the panel never does.
    deco.text_renderer();
    deco.images_mut().register(
        fixtures::LOCK_BACKGROUND,
        ImageSource::Memory(Arc::new(fixtures::lock_background())),
    );
    renderer.set_output_color(output.color);
    let theme = PanelTheme::from_config(decorations, &PanelConfig::default(), 1);
    let now = Duration::from_secs(10);
    let mut host = ShellHost::new();
    let locked = OutputView {
        locked: true,
        ..OutputView::default()
    };
    host.set_output(fixtures::OUTPUT, host_size, output.scale, locked);
    let id = host.open(SurfaceSpec::new(Band::Secure, fixtures::OUTPUT, Place::Cover), now);
    let mut ui = PanelUi::default();
    let mut world = World::new(theme.clone(), PanelConfig::default());
    world.wall = fixtures::wall(now);
    ui.world = world;
    ui.surfaces.insert(id, UiSurface::Lock(fixtures::OUTPUT.to_owned()));
    ui.lock = LockScreen::fixture(fixtures::OUTPUT, fixtures::LOCK_USER, Some(fixtures::LOCK_BACKGROUND));
    let mut stats = PanelStats::default();
    host.ensure_layouts(&ui, &mut deco, &theme, now, &mut stats);

    let no_pictures = Pictures::none();
    let mut painter = Painter::new();
    let mut target = renderer.create_buffer(output.fourcc(), (output.size.w, output.size.h).into())?;
    let mut tracker = OutputDamageTracker::new(output.size, scale, Transform::Normal);
    let origin = host.rect(id).map(|card| card.loc).unwrap_or_default();
    // Frames until the picture is uploaded (within each frame's budget) and the fonts are in.
    let mut age = 0;
    let mut own = 0;
    for _ in 0..64 {
        deco.images_mut().begin_frame(renderer);
        let frame = host.frame(id).ok_or("the lock screen is not laid out")?;
        let elements = painter.elements(frame, origin, scale, renderer, &mut deco, &no_pictures, &output.color);
        own = elements.len();
        render(renderer, &mut tracker, &mut target, age, &elements)?;
        age = 1;
        if !painter.pending() && !painter.provisional() {
            break;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    let frame = host.frame(id).ok_or("the lock screen is not laid out")?;
    report.check(
        &format!("{name}: elements"),
        !painter.pending() && own == frame.prims.len(),
        format!("{own} elements for {} primitives", frame.prims.len()),
    );
    let anchors = host.anchors(fixtures::OUTPUT, &ui);
    let anchor = |key: &str| anchors.iter().find(|anchor| anchor.key == key);
    let label = |key: &str| anchor(key).and_then(|anchor| anchor.label.clone());
    let field = anchor("lock:field").map(|anchor| anchor.rect).unwrap_or_default();
    report.check(
        &format!("{name}: the lock screen"),
        label("lock:clock").as_deref() == Some("14:05")
            && label("lock:error").as_deref() == Some(super::strings::LOCK_WRONG)
            && label("lock:field").as_deref() == Some("0")
            && anchor("lock").is_some_and(|anchor| anchor.rect.size == host_size)
            && field.size.w == 340
            && field.size.h == 46
            && field.loc.x == (host_size.w - 340) / 2,
        format!("{} anchors, the field at {field:?}", anchors.len()),
    );
    let pixels = read(renderer, &target, output.fourcc())?;
    let path = dir.join(format!("{name}.png"));
    write_png(&path, output, &pixels)?;
    println!("wrote {}", path.display());
    // The model: the picture as a fill of its one colour at its opacity.
    let mut model = frame.clone();
    let mut pictures = 0;
    for prim in &mut model.prims {
        if let Prim::Image {
            key,
            rect,
            opacity,
            clip,
            image,
            ..
        } = prim
        {
            pictures += usize::from(*image == fixtures::LOCK_BACKGROUND);
            *prim = Prim::Fill {
                key: *key,
                rect: *rect,
                color: fixtures::LOCK_BLUR.with_alpha(*opacity),
                radii: [0.0; 4],
                clip: *clip,
            };
        }
    }
    report.check(
        &format!("{name}: the blurred wallpaper"),
        pictures == 1,
        format!("{pictures} pictures of the fixture's blurred wallpaper"),
    );
    check_pixels(&name, output, &pixels, &[(&model, origin)], &no_pictures, report);

    // Drawn again, nothing changed: nothing is damaged.
    let frame = host.frame(id).ok_or("the lock screen is not laid out")?;
    let elements = painter.elements(frame, origin, scale, renderer, &mut deco, &no_pictures, &output.color);
    let damage = render(renderer, &mut tracker, &mut target, 1, &elements)?;
    report.check(
        &format!("{name}: idle second render"),
        damage.is_none(),
        format!("damage {damage:?}"),
    );

    // A key typed: a dot in the field, no text of it anywhere, and the field alone damaged.
    let texts = |frame: &Frame| -> Vec<String> {
        frame
            .prims
            .iter()
            .filter_map(|prim| match prim {
                Prim::Text { text, .. } => Some(text.clone()),
                _ => None,
            })
            .collect()
    };
    let before = texts(host.frame(id).ok_or("the lock screen is not laid out")?);
    ui.lock.type_char('q');
    ui.bump(&mut host, id);
    host.ensure_layouts(&ui, &mut deco, &theme, now, &mut stats);
    let frame = host.frame(id).ok_or("the lock screen is not laid out")?;
    let dots: Vec<usize> = frame
        .prims
        .iter()
        .filter_map(|prim| match prim {
            Prim::Dots { len, .. } => Some(usize::from(*len)),
            _ => None,
        })
        .collect();
    // Only the placeholder went; nothing typed is text.
    let after = texts(frame);
    let placeholder = super::strings::LOCK_PASSWORD;
    let typed = after
        != before
            .iter()
            .filter(|text| *text != placeholder)
            .cloned()
            .collect::<Vec<_>>();
    let elements = painter.elements(frame, origin, scale, renderer, &mut deco, &no_pictures, &output.color);
    let damage = render(renderer, &mut tracker, &mut target, 1, &elements)?.unwrap_or_default();
    let within = host
        .widget_rect(id, FIELD)
        .map(|field| physical_rect(Point::default(), grow(field, 1), scale))
        .unwrap_or_default();
    report.check(
        &format!("{name}: a key damages the field only"),
        dots == [1] && !typed && !damage.is_empty() && damage.iter().all(|r| within.contains_rect(*r)),
        format!("dots {dots:?}, damage {damage:?} within {within:?}"),
    );
    Ok(())
}

// ---- the launcher (CMP.7) ------------------------------------------------------------------

/// The launcher's scenes at `output`: `panel-launcher` and `panel-launcher-search`, with their
/// checks.
pub(crate) fn preview_launcher(
    renderer: &mut VulkanRenderer,
    decorations: &DecorationsConfig,
    output: &PreviewOutput,
    dir: &Path,
    report: &mut Report,
) -> Result<(), Box<dyn Error>> {
    use skarn_panel_proto::panel::{Answer, AppId, CalcEngine, CalcKind, CalcResult, Service, ServiceState};

    use super::{
        component::PanelActivation,
        core::{PanelEvent, ReplyTarget},
        host::MouseButton,
        launcher::{self, app_widget},
    };

    let host_size = output.logical();
    let scale = Scale::from(output.scale);
    let mut deco = Decorations::new(decorations);
    // The preview may wait for the fonts; the panel never does.
    deco.text_renderer();
    renderer.set_output_color(output.color);
    let no_pictures = Pictures::none();
    let mut target = renderer.create_buffer(output.fourcc(), (output.size.w, output.size.h).into())?;
    let model = fixtures::model();
    // The bar with the fixture's catalogue, the helper's calculator ready.
    let new_scene = |deco: &mut Decorations| {
        let mut scene = BarScene::new(decorations, output);
        scene.ui.world.services.insert(Service::Calc, ServiceState::Ready);
        for component in &mut scene.ui.components {
            component.model_changed(&model, &scene.ui.world);
        }
        scene.settle(deco);
        scene
    };

    // The card on the favourites, above its button at the output's left margin.
    let name = output.name("panel-launcher");
    let mut scene = new_scene(&mut deco);
    let popup = scene.open_popup(PopupId::Launcher);
    scene.settle(&mut deco);
    let surfaces = [scene.bar, popup];
    let mut layers = Layers::new(host_size);
    let mut tracker = OutputDamageTracker::new(output.size, scale, Transform::Normal);
    let (elements, whole) = layers.elements(renderer, &mut deco, &scene, &surfaces, output);
    render(renderer, &mut tracker, &mut target, 0, &elements)?;
    report.check(
        &format!("{name}: elements"),
        whole,
        "one element per primitive but missing icons",
    );
    let card = scene.host.rect(popup).unwrap_or_default();
    let bar_top = scene.origin().y;
    let anchors = scene.host.anchors(fixtures::OUTPUT, &scene.ui);
    let anchor = |key: &str| anchors.iter().find(|anchor| anchor.key == key);
    let favourites: Vec<&str> = anchors
        .iter()
        .filter_map(|anchor| anchor.key.strip_prefix("launcher:app:"))
        .collect();
    report.check(
        &format!("{name}: the card"),
        card.loc.x == 8
            && card.loc.y + card.size.h + 5 == bar_top
            && (card.size.w, card.size.h) == launcher::CARD
            && anchor("launcher").is_some_and(|anchor| anchor.state.open)
            && anchor("launcher:pane:favourites").is_some_and(|anchor| anchor.state.selected)
            && favourites == ["org.kde.dolphin.desktop", "firefox.desktop"],
        format!("card {card:?} over the bar at {bar_top}, favourites {favourites:?}"),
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

    // The pointer comes onto Dolphin: its cell changes, nothing else.
    let dolphin = app_widget(&AppId("org.kde.dolphin".into()));
    if let Some(state) = scene.host.state_mut(popup) {
        state.hover = Some(dolphin);
    }
    scene.host.invalidate(popup);
    scene.settle(&mut deco);
    let (elements, _) = layers.elements(renderer, &mut deco, &scene, &surfaces, output);
    let damage = render(renderer, &mut tracker, &mut target, 1, &elements)?.unwrap_or_default();
    let cell: Vec<Rect> = scene.host.widget_rect(popup, dolphin).into_iter().collect();
    report.check(
        &format!("{name}: hovering an app damages its cell only"),
        cell.len() == 1 && damaged_exactly(&damage, &cell, scale),
        format!("damage {damage:?} within {cell:?}"),
    );

    // All Apps searched for `pi`: the calculator's answer first, the web row, and Gwenview (by
    // its keyword `picture`).
    let name = output.name("panel-launcher-search");
    let mut scene = new_scene(&mut deco);
    let popup = scene.open_popup(PopupId::Launcher);
    let asked = {
        let ui = &mut scene.ui;
        let open = ui.popup.as_mut().expect("the launcher is open");
        let cx = ui.world.cx(fixtures::OUTPUT, None);
        let all = open
            .popup
            .anchors(&cx)
            .into_iter()
            .find(|anchor| anchor.key == "launcher:pane:all")
            .and_then(|anchor| anchor.widget);
        if let Some(all) = all {
            let click = PanelActivation::Click {
                button: MouseButton::Left,
                double: false,
            };
            open.popup.activate(&cx, all, click);
        }
        open.popup.paste(&cx, "pi".into());
        let asked = open.popup.take_intents();
        let reply = PanelEvent::Reply {
            target: ReplyTarget::Calc { generation: 1 },
            result: Ok(Answer::Calc(Some(CalcResult {
                display: "= 3.1415927".into(),
                copy: "3.1415927".into(),
                kind: CalcKind::Math,
                engine: CalcEngine::Qalc,
            }))),
        };
        for component in &mut ui.components {
            component.panel_event(&reply, &ui.world);
        }
        open.popup.panel_event(&reply, &ui.world);
        asked
    };
    report.check(
        &format!("{name}: the calculator is asked"),
        asked.len() == 1,
        format!("{asked:?}"),
    );
    scene.ui.bump(&mut scene.host, popup);
    scene.settle(&mut deco);
    let surfaces = [scene.bar, popup];
    let mut layers = Layers::new(host_size);
    let mut tracker = OutputDamageTracker::new(output.size, scale, Transform::Normal);
    let (elements, whole) = layers.elements(renderer, &mut deco, &scene, &surfaces, output);
    render(renderer, &mut tracker, &mut target, 0, &elements)?;
    report.check(
        &format!("{name}: elements"),
        whole,
        "one element per primitive but missing icons",
    );
    let anchors = scene.host.anchors(fixtures::OUTPUT, &scene.ui);
    let anchor = |key: &str| anchors.iter().find(|anchor| anchor.key == key);
    let apps: Vec<&str> = anchors
        .iter()
        .filter_map(|anchor| anchor.key.strip_prefix("launcher:app:"))
        .collect();
    let result = anchor("launcher:result");
    let web = anchor("launcher:web").and_then(|anchor| anchor.label.clone());
    report.check(
        &format!("{name}: the strip and the app"),
        result.is_some_and(|anchor| anchor.label.as_deref() == Some("3.1415927") && anchor.state.selected)
            && web.as_deref() == Some("Search the web for “pi”")
            && apps == ["org.kde.gwenview.desktop"]
            && anchor("launcher:search").and_then(|anchor| anchor.label.as_deref()) == Some("pi"),
        format!("result {result:?}, web {web:?}, apps {apps:?}"),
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
    Ok(())
}

// ---- the wallpaper (CMP.13) ---------------------------------------------------------------

/// The `panel-wallpaper` scene at `output` (04 §2.5, 03 §6.13): the wallpaper band of the
/// fixture's output drawing a picture defined from a sealed memfd as the helper sends it (at the
/// output's physical size, uploaded in bands before it shows), under the picker with the
/// fixture's six stand-in thumbnails, the current one selected. Checked: one element per
/// primitive, the anchors (the picker over the whole output, a cell per picture, the current
/// one selected and focused), the pixels of the scrim over the wallpaper and of two thumbnails,
/// the rest against the CPU model, an idle second render that damages nothing, and the pointer
/// on a cell damaging that cell only. Then the picker closes and the band cross-fades to another
/// picture: halfway through, the output shows both at half.
pub(crate) fn preview_wallpaper(
    renderer: &mut VulkanRenderer,
    decorations: &DecorationsConfig,
    output: &PreviewOutput,
    dir: &Path,
    report: &mut Report,
) -> Result<(), Box<dyn Error>> {
    use skarn_panel_proto::panel::ImageId;

    use super::{
        core::images,
        wallpaper::picker::{cell_widget, Geometry},
    };
    use crate::ui::{
        kit::{image::ImageLimit, widget_id},
        preview::{matches, sealed_image},
    };

    /// The band's picture, and the one it fades to.
    const PICTURE: ImageId = ImageId([0xe1; 16]);
    const NEXT: ImageId = ImageId([0xe2; 16]);
    /// The picker's scrim: black at 35 %.
    const SCRIM: crate::decor::Rgba = crate::decor::Rgba::rgba(0, 0, 0, 89);
    const FADE: Duration = Duration::from_millis(400);

    let name = output.name("panel-wallpaper");
    let scale = Scale::from(output.scale);
    let host_size = output.logical();
    let mut deco = Decorations::new(decorations);
    deco.text_renderer();

    // The pictures as the helper sends them: the wallpapers at the output's physical size, the
    // thumbnails at 320 × 180, each a colour of the fixture.
    let (w, h) = (output.size.w as u32, output.size.h as u32);
    let colour = |n: usize| fixtures::WALLPAPERS[n].1;
    let (picture_colour, next_colour) = (colour(fixtures::CURRENT_WALLPAPER), colour(4));
    let mut defined = vec![
        deco.images_mut().define(
            images::key(PICTURE),
            sealed_image(w, h, |_, _| picture_colour)?,
            w,
            h,
            w * 4,
            ImageLimit::Wallpaper,
        ),
        deco.images_mut().define(
            images::key(NEXT),
            sealed_image(w, h, |_, _| next_colour)?,
            w,
            h,
            w * 4,
            ImageLimit::Wallpaper,
        ),
    ];
    for n in 0..fixtures::WALLPAPERS.len() {
        let thumb = sealed_image(320, 180, |_, _| colour(n))?;
        let key = images::key(fixtures::wallpaper_thumb(n));
        defined.push(
            deco.images_mut()
                .define(key, thumb, 320, 180, 320 * 4, ImageLimit::Picture),
        );
    }
    report.check(
        &format!("{name}: defined"),
        defined.iter().all(Result::is_ok),
        format!("{defined:?}"),
    );

    // The band, as the host opens it on the output.
    let theme = PanelTheme::from_config(decorations, &PanelConfig::default(), 1);
    let mut now = Duration::from_secs(10);
    let mut host = ShellHost::new();
    host.set_output(fixtures::OUTPUT, host_size, output.scale, OutputView::default());
    let band = host.open(SurfaceSpec::wallpaper(fixtures::OUTPUT), now);
    let mut ui = PanelUi::default();
    let mut world = World::new(theme.clone(), PanelConfig::default());
    world.desk = fixtures::desk();
    world.wall = fixtures::wall(now);
    ui.world = world;
    ui.surfaces
        .insert(band, UiSurface::Wallpaper(fixtures::OUTPUT.to_owned()));
    let model = fixtures::model();
    for component in &mut ui.components {
        component.model_changed(&model, &ui.world);
    }
    let mut stats = PanelStats::default();
    let mut target = renderer.create_buffer(output.fourcc(), (output.size.w, output.size.h).into())?;
    let mut tracker = OutputDamageTracker::new(output.size, scale, Transform::Normal);
    renderer.set_output_color(output.color);

    // The picture is uploaded ahead, as the core prefetches it, then shown.
    let upload = |renderer: &mut VulkanRenderer, deco: &mut Decorations, key| -> Result<usize, Box<dyn Error>> {
        deco.images_mut().prefetch(key);
        let mut frames = 0;
        loop {
            deco.images_mut().begin_frame(renderer);
            let pending = deco.images_mut().upload_wanted(renderer);
            renderer.submit_uploads()?;
            frames += 1;
            if !pending || frames >= 64 {
                return Ok(frames);
            }
        }
    };
    let stored = |deco: &Decorations, key| deco.images().get(key).map(|info| info.uploaded);
    let frames = upload(renderer, &mut deco, images::key(PICTURE))?;
    let waiting = ui
        .wallpapers
        .step(fixtures::OUTPUT, Some(images::key(PICTURE)), now, FADE, |key| {
            stored(&deco, key)
        });
    now += FADE;
    ui.wallpapers
        .step(fixtures::OUTPUT, Some(images::key(PICTURE)), now, FADE, |key| {
            stored(&deco, key)
        });
    let shown = ui.wallpapers.band(fixtures::OUTPUT).and_then(|band| band.shown);
    report.check(
        &format!("{name}: the picture uploaded, then shown"),
        waiting && shown == Some(images::key(PICTURE)),
        format!("{frames} frames, {shown:?}"),
    );

    // The picker over it, as `panel-toggle wallpaper` opens it.
    let (world, components) = (&ui.world, &mut ui.components);
    let cx = world.cx(fixtures::OUTPUT, None);
    let popup = components
        .iter_mut()
        .find_map(|component| component.popup(&PopupId::WallpaperPicker, &cx))
        .ok_or("a component has the picker")?;
    let spec = SurfaceSpec {
        keyboard: popup.keyboard(),
        ..SurfaceSpec::new(Band::Popup, fixtures::OUTPUT, popup.place().unwrap_or(Place::Cover))
    };
    let picker = host.open(spec, now);
    ui.surfaces.insert(picker, UiSurface::Popup);
    ui.popup = Some(OpenPopup {
        id: picker,
        output: fixtures::OUTPUT.to_owned(),
        button: None,
        popup,
    });
    host.ensure_layouts(&ui, &mut deco, &theme, now, &mut stats);

    let surfaces = [band, picker];
    let mut painters = [Painter::new(), Painter::new()];
    let no_pictures = Pictures::none();
    // Front to back, whether every primitive became one element, and whether a picture is still
    // on its way.
    let mut paint = |renderer: &mut VulkanRenderer, deco: &mut Decorations, host: &ShellHost, surfaces: &[ShellId]| {
        let mut elements = Vec::new();
        let mut whole = true;
        let mut pending = false;
        for (id, painter) in surfaces.iter().zip(painters.iter_mut()).rev() {
            let (Some(frame), Some(at)) = (host.frame(*id), host.rect(*id)) else {
                whole = false;
                continue;
            };
            let own = painter.elements(frame, at.loc, scale, renderer, deco, &no_pictures, &output.color);
            whole &= own.len() == frame.prims.len() && !painter.provisional();
            pending |= painter.pending();
            elements.extend(own);
        }
        (elements, whole, pending)
    };
    let mut age = 0;
    let mut whole = false;
    for _ in 0..64 {
        deco.images_mut().begin_frame(renderer);
        let (elements, all, pending) = paint(renderer, &mut deco, &host, &surfaces);
        render(renderer, &mut tracker, &mut target, age, &elements)?;
        (age, whole) = (1, all);
        if !pending {
            break;
        }
    }
    report.check(&format!("{name}: elements"), whole, "one element per primitive");

    let anchors = host.anchors(fixtures::OUTPUT, &ui);
    let anchor = |key: &str| anchors.iter().find(|anchor| anchor.key == key);
    let cells = anchors
        .iter()
        .filter(|anchor| anchor.key.starts_with("wallpaper:"))
        .count();
    let current = anchor("wallpaper:Nature/Forest.png");
    report.check(
        &format!("{name}: the picker"),
        anchor("wallpaper-picker").is_some_and(|anchor| anchor.rect == Rectangle::from_size(host_size))
            && cells == fixtures::WALLPAPERS.len()
            && current.is_some_and(|anchor| anchor.state.selected && anchor.state.focused)
            && anchor("wallpaper-picker:count").and_then(|anchor| anchor.label.as_deref()) == Some("6 images"),
        format!("{cells} cells, current {current:?}"),
    );

    let pixels = read(renderer, &target, output.fourcc())?;
    let path = dir.join(format!("{name}.png"));
    write_png(&path, output, &pixels)?;
    println!("wrote {}", path.display());
    // Sorted by relative path: Abstract first, the current Forest fifth, neither hovered.
    let g = Geometry::new(host_size);
    let centre = |index: usize| {
        let cell = g.cell_rect(index, 0);
        Point::from((
            f64::from(cell.loc.x + cell.size.w / 2) + 0.5,
            f64::from(cell.loc.y + cell.size.h / 3) + 0.5,
        ))
    };
    let checks = [
        (
            "the scrim over the wallpaper",
            Point::from((8.5, 8.5)),
            vec![theme.desktop, picture_colour, SCRIM],
        ),
        ("the first thumbnail", centre(0), vec![colour(5)]),
        ("the current one's thumbnail", centre(4), vec![colour(1)]),
    ];
    for (what, p, layers) in checks {
        let result = matches(output, &pixels, p, &layers);
        report.check(&format!("{name}: {what}"), result.is_ok(), format!("{result:?}"));
    }
    // The rest against the model, the wallpaper standing in as a fill of its colour.
    let mut wallpaper = Frame::new(host_size);
    wallpaper.fill(
        (widget_id("preview/wallpaper"), 0),
        wallpaper.bounds(),
        picture_colour,
        [0.0; 4],
    );
    let picker_frame = host.frame(picker).ok_or("the picker is laid out")?;
    check_pixels(
        &name,
        output,
        &pixels,
        &[(&wallpaper, (0, 0).into()), (picker_frame, (0, 0).into())],
        &no_pictures,
        report,
    );

    // Drawn again, nothing changed: nothing is damaged.
    host.ensure_layouts(&ui, &mut deco, &theme, now, &mut stats);
    let (elements, ..) = paint(renderer, &mut deco, &host, &surfaces);
    let damage = render(renderer, &mut tracker, &mut target, 1, &elements)?;
    report.check(
        &format!("{name}: idle second render"),
        damage.is_none(),
        format!("damage {damage:?}"),
    );

    // The pointer on the first cell: its border and its name show, nothing else changes.
    let first = fixtures::wallpapers()
        .into_iter()
        .find(|item| item.rel_path == "Abstract.png")
        .ok_or("the fixture has Abstract.png")?;
    if let Some(state) = host.state_mut(picker) {
        state.hover = Some(cell_widget(first.id));
    }
    host.invalidate(picker);
    host.ensure_layouts(&ui, &mut deco, &theme, now, &mut stats);
    let (elements, ..) = paint(renderer, &mut deco, &host, &surfaces);
    let damage = render(renderer, &mut tracker, &mut target, 1, &elements)?.unwrap_or_default();
    let cell = g.cell_rect(0, 0);
    report.check(
        &format!("{name}: a hovered cell damages that cell only"),
        damaged_exactly(&damage, &[cell], scale),
        format!("damage {damage:?} within {cell:?}"),
    );

    // The picker closes; the band fades to the next picture once it is uploaded.
    host.close(picker);
    ui.popup = None;
    ui.surfaces.remove(&picker);
    upload(renderer, &mut deco, images::key(NEXT))?;
    let started = ui
        .wallpapers
        .step(fixtures::OUTPUT, Some(images::key(NEXT)), now, FADE, |key| {
            stored(&deco, key)
        });
    now += FADE / 2;
    let next_change = ui.wallpapers.next_change(fixtures::OUTPUT, now);
    host.invalidate(band);
    host.ensure_layouts(&ui, &mut deco, &theme, now, &mut stats);
    let (elements, ..) = paint(renderer, &mut deco, &host, &[band]);
    render(renderer, &mut tracker, &mut target, 1, &elements)?;
    let pixels = read(renderer, &target, output.fourcc())?;
    let middle = Point::from((f64::from(host_size.w / 2) + 0.5, f64::from(host_size.h / 2) + 0.5));
    let half = matches(
        output,
        &pixels,
        middle,
        &[
            theme.desktop,
            picture_colour.with_alpha(127),
            next_colour.with_alpha(128),
        ],
    );
    report.check(
        &format!("{name}: halfway through the cross-fade"),
        started && next_change == Some(now + Duration::from_millis(1)) && half.is_ok(),
        format!("started {started}, next change {next_change:?}, {half:?}"),
    );
    // Over: the next picture alone.
    now += FADE / 2;
    ui.wallpapers
        .step(fixtures::OUTPUT, Some(images::key(NEXT)), now, FADE, |key| {
            stored(&deco, key)
        });
    host.invalidate(band);
    host.ensure_layouts(&ui, &mut deco, &theme, now, &mut stats);
    let (elements, ..) = paint(renderer, &mut deco, &host, &[band]);
    render(renderer, &mut tracker, &mut target, 1, &elements)?;
    let pixels = read(renderer, &target, output.fourcc())?;
    let over = matches(output, &pixels, middle, &[next_colour]);
    let pictures = host.frame(band).map(|frame| {
        frame
            .prims
            .iter()
            .filter(|prim| matches!(prim, Prim::Image { .. }))
            .count()
    });
    report.check(
        &format!("{name}: the cross-fade over"),
        over.is_ok() && pictures == Some(1) && ui.wallpapers.next_change(fixtures::OUTPUT, now).is_none(),
        format!("{over:?}, {pictures:?} pictures"),
    );
    Ok(())
}

// ---- the hover preview (CMP.6) -------------------------------------------------------------

/// The hover preview scene at `output` (CMP.6, 04 §2.5's `panel-task-preview`): the focused app
/// (Konsole, two windows) previewed above its cell, with stand-in pictures for its windows'
/// thumbnails (one colour each, as S1's picker scenes have them), the volume row of the mpv it
/// started and mpv's player row; checked as the bar is (the pictures by the model), then a second
/// idle render damages nothing and the pointer coming onto the second window damages that block
/// only.
pub(crate) fn preview_task_preview(
    renderer: &mut VulkanRenderer,
    decorations: &DecorationsConfig,
    output: &PreviewOutput,
    dir: &Path,
    report: &mut Report,
) -> Result<(), Box<dyn Error>> {
    use super::tasks::preview::{picture_slots, window_widget, CARD_WIDTH};
    use crate::decor::Rgba;

    let name = output.name("panel-task-preview");
    let host_size = output.logical();
    let scale = Scale::from(output.scale);
    let mut deco = Decorations::new(decorations);
    deco.text_renderer();
    let mut scene = BarScene::new(decorations, output);
    let mut model = fixtures::model();
    fixtures::with_task_media(&mut model, scene.now);
    for component in &mut scene.ui.components {
        component.model_changed(&model, &scene.ui.world);
    }
    scene.settle(&mut deco);

    // The focused app's preview, as resting on its cell opens it.
    let desk = &scene.ui.world.desk;
    let group = tasks::groups(desk, &[])
        .into_iter()
        .find(|group| group.active(desk).is_some())
        .expect("a focused app");
    let cell = scene.widget(group.widget());
    let popup = scene.open_popup(PopupId::TaskPreview(group.key.clone()));
    scene.settle(&mut deco);

    // A stand-in picture per window, at its thumbnail's size in pixels.
    let colours = [Rgba::rgb(0x2e, 0x86, 0x5f), Rgba::rgb(0x8e, 0x44, 0xad)];
    let slots = picture_slots(&scene.ui.world.desk, &group.key);
    let stand_ins: Vec<_> = slots
        .iter()
        .zip(colours.iter().cycle())
        .map(|((key, _, size), colour)| (*key, size.to_f64().to_physical(output.scale).to_i32_round(), *colour))
        .collect();
    // Drawn in sRGB, as the capture subsystem draws thumbnails, whatever the last scene's target.
    renderer.set_output_color(PreviewOutput::new(output.size, output.scale, false).color);
    let pictures = Pictures::new(renderer, &stand_ins)?;

    let behind = backdrop(host_size);
    let no_pictures = Pictures::none();
    let (mut backdrop_painter, mut bar_painter, mut card_painter) = (Painter::new(), Painter::new(), Painter::new());
    renderer.set_output_color(output.color);
    let mut target = renderer.create_buffer(output.fourcc(), (output.size.w, output.size.h).into())?;
    let mut tracker = OutputDamageTracker::new(output.size, scale, Transform::Normal);
    let mut paint = |renderer: &mut VulkanRenderer, deco: &mut Decorations, scene: &BarScene| {
        let (card, origin) = scene.layer(popup);
        let mut elements = card_painter.elements(card, origin, scale, renderer, deco, &pictures, &output.color);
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
        (elements, own, card_painter.provisional())
    };

    let started = std::time::Instant::now();
    let (elements, own, provisional) = paint(renderer, &mut deco, &scene);
    println!("  {name}: paint {:?}", started.elapsed());
    render(renderer, &mut tracker, &mut target, 0, &elements)?;
    let (card, origin) = scene.layer(popup);
    let card = card.clone();
    let prims = card.prims.len();
    let icons = icon_prims(&card);
    report.check(
        &format!("{name}: elements"),
        own <= prims && own + icons >= prims && !provisional,
        format!("{own} elements for {prims} primitives, {icons} of them icons"),
    );
    // 360 wide, 5 px above the cell, with both windows, the stream at 45 % and the player.
    let at = Rectangle::new(origin, card.size);
    let anchors = scene.host.anchors(fixtures::OUTPUT, &scene.ui);
    let anchor = |key: &str| anchors.iter().find(|anchor| anchor.key == key);
    let windows = group
        .windows
        .iter()
        .filter(|window| anchor(&format!("task-preview:window:{}", window.id)).is_some())
        .count();
    let level = anchor(&format!("task-preview:volume:{}", fixtures::PREVIEW_STREAM.0)).and_then(|a| a.label.clone());
    let player = anchor(&format!("task-preview:player:{}", fixtures::PREVIEW_PLAYER.0)).and_then(|a| a.label.clone());
    report.check(
        &format!("{name}: the preview above its cell"),
        at.size.w == CARD_WIDTH
            && at.loc.y + at.size.h == cell.loc.y - 5
            && anchor("task-preview").is_some_and(|anchor| anchor.rect == at)
            && windows == 2
            && slots.len() == 2
            && level.as_deref() == Some("45%")
            && player.as_deref() == Some("Aurora")
            && card
                .prims
                .iter()
                .filter(|prim| matches!(prim, Prim::Thumb { .. }))
                .count()
                == 2,
        format!("card {at:?}, cell {cell:?}, {windows} windows, level {level:?}, player {player:?}"),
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
            (&card, origin),
        ],
        &pictures,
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

    // The pointer comes onto the second window: its block lights up, nothing else changes.
    let second = window_widget(&group.windows[1].id);
    if let Some(state) = scene.host.state_mut(popup) {
        state.hover = Some(second);
    }
    scene.host.invalidate(popup);
    scene.settle(&mut deco);
    let (elements, ..) = paint(renderer, &mut deco, &scene);
    let damage = render(renderer, &mut tracker, &mut target, 1, &elements)?.unwrap_or_default();
    let block = scene.host.widget_rect(popup, second);
    report.check(
        &format!("{name}: hovering a window damages its block only"),
        block.is_some_and(|block| damaged_exactly(&damage, &[block], scale)),
        format!("damage {damage:?} within {block:?}"),
    );
    Ok(())
}

// ---- the polkit dialog (CMP.15) ------------------------------------------------------------

/// The polkit dialog's scenes at `output` (04 §2.5): `panel-polkit` (one identity, one wrong try
/// shown) and `panel-polkit-identities` (three identities, their list and the details open), each
/// shown by the modal manager over the stand-in desktop, as S1's dialogs are.
///
/// Each is checked as they are: its pixels against the CPU model (scrim and card, text and icons
/// excluded), one element per primitive (a theme icon the machine lacks draws nothing, so the
/// icons may be missing), an idle second render that damages nothing, and a key typed through the
/// manager that damages the field only and shows as a dot, with no text of it in the frame.
pub(crate) fn preview_polkit(
    renderer: &mut VulkanRenderer,
    decorations: &DecorationsConfig,
    output: &PreviewOutput,
    dir: &Path,
    report: &mut Report,
) -> Result<(), Box<dyn Error>> {
    for (scene, identities, open) in [("panel-polkit", 1, false), ("panel-polkit-identities", 3, true)] {
        preview_polkit_scene(renderer, decorations, output, dir, report, scene, identities, open)?;
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn preview_polkit_scene(
    renderer: &mut VulkanRenderer,
    decorations: &DecorationsConfig,
    output: &PreviewOutput,
    dir: &Path,
    report: &mut Report,
    scene: &str,
    identities: usize,
    open: bool,
) -> Result<(), Box<dyn Error>> {
    use std::{cell::RefCell, rc::Rc};

    use smithay::input::keyboard::{Keycode, Keysym, ModifiersState};

    use super::polkit::{Model, PolkitDialog, FIELD, IDENTITY};
    use crate::ui::{
        card_origin,
        kit::{widget_id, Theme},
        Dialog, Modal, ModalOwner, RepeatInfo, Ui, UiKey,
    };

    let name = output.name(scene);
    let host_size = output.logical();
    let scale = Scale::from(output.scale);
    let mut deco = Decorations::new(decorations);
    // The preview may wait for the fonts; the panel never does.
    deco.text_renderer();
    renderer.set_output_color(output.color);
    let theme = Theme::new(decorations, deco.generation());
    let model = Rc::new(RefCell::new(Model::fixture(identities, open)));
    let dialog = PolkitDialog::new(model.clone());
    let output_host = output.output("PREVIEW-1", (0, 0).into());
    let mut ui = Ui::default();
    ui.enqueue(
        Modal::new(PolkitDialog::new(model.clone())),
        ModalOwner::Polkit(1),
        None,
    );
    let entry = ui.next_entry().expect("the dialog was queued");
    ui.begin(None);
    ui.show(entry, &output_host, theme.clone(), Duration::ZERO);

    let state = ui.widget_state().cloned().unwrap_or_default();
    let card = dialog.layout(&theme, &state, host_size);
    let origin = card_origin(host_size, card.size);
    let behind = crate::ui::preview::backdrop(host_size);
    let mut dimmed = Frame::new(host_size);
    dimmed.fill((widget_id("scrim"), 0), dimmed.bounds(), theme.scrim, [0.0; 4]);

    let mut backdrop_painter = Painter::new();
    let no_pictures = Pictures::none();
    // What the manager draws on the output, over the desktop; and how many elements are its.
    let mut paint = |ui: &mut Ui, renderer: &mut VulkanRenderer, deco: &mut Decorations| {
        let mut elements = ui.output_elements(&output_host, renderer, deco, None, scale, &output.color);
        let dialog = elements.len();
        elements.extend(backdrop_painter.elements(
            &behind,
            (0, 0).into(),
            scale,
            renderer,
            deco,
            &no_pictures,
            &output.color,
        ));
        (elements, dialog)
    };
    let mut target = renderer.create_buffer(output.fourcc(), (output.size.w, output.size.h).into())?;
    let mut tracker = OutputDamageTracker::new(output.size, scale, Transform::Normal);

    // The first render draws everything; the scrim is one of the manager's elements.
    let (elements, dialog_elements) = paint(&mut ui, renderer, &mut deco);
    render(renderer, &mut tracker, &mut target, 0, &elements)?;
    let own = dialog_elements.saturating_sub(1);
    let prims = card.prims.len();
    let icons = icon_prims(&card);
    report.check(
        &format!("{name}: elements"),
        own <= prims && own + icons >= prims,
        format!("{own} elements for {prims} primitives, {icons} of them icons"),
    );
    // The card is the 440 wide of 03 §6.12 with 20 px margins, and several identities show as a
    // dropdown.
    let field = card
        .hits
        .iter()
        .find(|hit| hit.id == FIELD)
        .map(|hit| hit.rect)
        .unwrap_or_default();
    let dropdown = card.hits.iter().any(|hit| hit.id == IDENTITY);
    report.check(
        &format!("{name}: the dialog"),
        card.size.w == 440 && field.size.w == 400 && field.loc.x == 20 && dropdown == (identities > 1),
        format!("card {:?}, field {field:?}, identities {identities}", card.size),
    );
    let pixels = read(renderer, &target, output.fourcc())?;
    let path = dir.join(format!("{name}.png"));
    write_png(&path, output, &pixels)?;
    println!("wrote {}", path.display());
    check_pixels(
        &name,
        output,
        &pixels,
        &[(&behind, (0, 0).into()), (&dimmed, (0, 0).into()), (&card, origin)],
        &no_pictures,
        report,
    );

    // Drawn again, nothing changed: nothing is damaged.
    let (elements, _) = paint(&mut ui, renderer, &mut deco);
    let damage = render(renderer, &mut tracker, &mut target, 1, &elements)?;
    report.check(
        &format!("{name}: idle second render"),
        damage.is_none(),
        format!("damage {damage:?}"),
    );

    // A key typed through the manager: a dot in the field, none of it as text, the field alone
    // damaged.
    let key = UiKey {
        keycode: Keycode::new(0),
        modified: Keysym::q,
        raw_latin: Some(Keysym::q),
        mods: ModifiersState::default(),
        text: Some('q'),
    };
    ui.key(&key, Duration::from_millis(10), RepeatInfo::new(0, 0));
    let state = ui.widget_state().cloned().unwrap_or_default();
    let typed = dialog.layout(&theme, &state, host_size);
    let dots: Vec<usize> = typed
        .prims
        .iter()
        .filter_map(|prim| match prim {
            Prim::Dots { len, .. } => Some(usize::from(*len)),
            _ => None,
        })
        .collect();
    let leaked = typed
        .prims
        .iter()
        .any(|prim| matches!(prim, Prim::Text { text, .. } if text == "q"));
    let (elements, _) = paint(&mut ui, renderer, &mut deco);
    let damage = render(renderer, &mut tracker, &mut target, 1, &elements)?.unwrap_or_default();
    let within = physical_rect(origin, grow(field, 1), scale);
    report.check(
        &format!("{name}: a key damages the field only"),
        dots == [1] && !leaked && !damage.is_empty() && damage.iter().all(|r| within.contains_rect(*r)),
        format!("dots {dots:?}, damage {damage:?} within {within:?}"),
    );
    Ok(())
}

// ---- the control centre and the power grid (CMP.11) ----------------------------------------

/// Whether `damage` touches `must` and nothing outside `allowed` (a pixel for rounding).
fn damage_within(damage: &[Rectangle<i32, Physical>], must: Rect, allowed: &[Rect], scale: Scale<f64>) -> bool {
    let allowed: Vec<Rectangle<i32, Physical>> = allowed
        .iter()
        .map(|widget| physical_rect(Point::default(), grow(*widget, 1), scale))
        .collect();
    let must = physical_rect(Point::default(), grow(must, 1), scale);
    !damage.is_empty()
        && damage
            .iter()
            .all(|r| allowed.iter().any(|allowed| allowed.contains_rect(*r)))
        && damage.iter().any(|r| r.overlaps(must))
}

/// The `panel-control-centre` scene at `output` (CMP.11, 04 §2.5, 03 §6.8): the popup above its
/// button with the fixture's weather (partly cloudy over its bundled SVG, 24 chips), stats (one
/// dial of each colour), and two players (Spotify playing over its blurred cover, Firefox
/// paused), on an output tall enough for the whole 707 px. Checked as the bar is (the fills by the
/// CPU model, one element per primitive once the SVG and the cover have arrived), then: an idle
/// second render damages nothing, the pointer on the power button damages that button only, a
/// second passing damages the ring, the seek slider and its times only, and the CPU dial easing
/// to another value damages its own cell only, then nothing.
pub(crate) fn preview_control_centre(
    renderer: &mut VulkanRenderer,
    decorations: &DecorationsConfig,
    output: &PreviewOutput,
    dir: &Path,
    report: &mut Report,
) -> Result<(), Box<dyn Error>> {
    use std::sync::mpsc;

    use skarn_panel_proto::{
        common::DomainSet,
        panel::{Object, Stats},
    };

    use super::{
        control_centre::{self, clock_card, media, monitor, weather},
        core::{images, model::Staged},
    };
    use crate::{
        decor::Rgba,
        ui::{kit::image::ImageLimit, preview::sealed_image},
    };

    // Taller than the fixture's output, so that the popup shows whole, its batteries included.
    let tall = PreviewOutput::new(
        (output.size.w, (1000.0 * output.scale).round() as i32).into(),
        output.scale,
        output.color.is_hdr(),
    );
    let output = &tall;
    let name = output.name("panel-control-centre");
    let host_size = output.logical();
    let scale = Scale::from(output.scale);
    // A theme is named, so nothing asks gsettings for one; the raster thread answers into a
    // channel this scene drains between frames, as Skarn's loop would.
    let mut deco = Decorations::new(&DecorationsConfig {
        icon_theme: "hicolor".into(),
        ..decorations.clone()
    });
    let (sender, answers) = mpsc::channel();
    deco.enable_raster(Box::new(move |done| {
        let _ = sender.send(done);
    }));
    deco.text_renderer();
    weather::register(deco.images_mut());
    let cover = sealed_image(64, 64, |x, y| {
        Rgba::rgb(40 + (x * 3) as u8, 70 + (y * 2) as u8, 120 + ((x + y) % 64) as u8)
    })?;
    let defined = deco.images_mut().define(
        images::key(fixtures::PLAYER_ART),
        cover,
        64,
        64,
        64 * 4,
        ImageLimit::Picture,
    );
    report.check(&format!("{name}: defined"), defined.is_ok(), format!("{defined:?}"));

    let mut scene = BarScene::new(decorations, output);
    let mut model = fixtures::model();
    fixtures::with_control_centre(&mut model, scene.now);
    for component in &mut scene.ui.components {
        component.model_changed(&model, &scene.ui.world);
    }
    scene.ui.bump(&mut scene.host, scene.bar);
    scene.settle(&mut deco);
    scene.ui.world.wall.mono = scene.now;
    let popup = scene.open_popup(PopupId::ControlCentre);
    scene.settle(&mut deco);
    let surfaces = [scene.bar, popup];

    let behind = backdrop(host_size);
    let mut painters = [Painter::new(), Painter::new()];
    let mut backdrop_painter = Painter::new();
    let mut target = renderer.create_buffer(output.fourcc(), (output.size.w, output.size.h).into())?;
    let mut tracker = OutputDamageTracker::new(output.size, scale, Transform::Normal);
    renderer.set_output_color(output.color);
    // The elements front to back, whether every primitive became one (but the icons the
    // machine's theme lacks), and whether a picture is still on its way.
    let mut paint = |renderer: &mut VulkanRenderer, deco: &mut Decorations, scene: &BarScene| {
        let no_pictures = Pictures::none();
        let mut elements = Vec::new();
        let (mut whole, mut pending) = (true, false);
        for (id, painter) in surfaces.iter().zip(painters.iter_mut()).rev() {
            let (frame, origin) = scene.layer(*id);
            let own = painter.elements(frame, origin, scale, renderer, deco, &no_pictures, &output.color);
            let prims = frame.prims.len();
            whole &= own.len() <= prims && own.len() + icon_prims(frame) >= prims && !painter.provisional();
            pending |= painter.pending();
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
        (elements, whole, pending)
    };

    // Frames until the SVG's raster and the cover's upload are in.
    let (mut age, mut whole) = (0, false);
    let started = std::time::Instant::now();
    for frame in 0..64 {
        if frame > 0 {
            if let Ok(done) = answers.recv_timeout(Duration::from_millis(20)) {
                deco.on_raster_done(done);
            }
            while let Ok(done) = answers.try_recv() {
                deco.on_raster_done(done);
            }
        }
        deco.images_mut().begin_frame(renderer);
        let (elements, all, pending) = paint(renderer, &mut deco, &scene);
        render(renderer, &mut tracker, &mut target, age, &elements)?;
        (age, whole) = (1, all);
        if !pending {
            break;
        }
    }
    println!("  {name}: paint {:?}", started.elapsed());
    report.check(
        &format!("{name}: elements"),
        whole,
        "one element per primitive but missing icons",
    );

    let card = scene.host.rect(popup).unwrap_or_default();
    let button = scene.widget(control_centre::CONTROL_CENTRE);
    let anchors = scene.host.anchors(fixtures::OUTPUT, &scene.ui);
    let anchor = |key: &str| anchors.iter().find(|anchor| anchor.key == key);
    let label = |key: &str| anchor(key).and_then(|anchor| anchor.label.clone());
    let power = anchor("control-centre:power")
        .map(|anchor| anchor.rect)
        .unwrap_or_default();
    report.check(
        &format!("{name}: the control centre"),
        anchors
            .iter()
            .any(|anchor| anchor.key == "control-centre" && anchor.rect == card)
            && anchors
                .iter()
                .any(|anchor| anchor.key == "control-centre" && anchor.rect == button && anchor.state.open)
            && card.size.w == control_centre::WIDTH
            && card.size.h == control_centre::height(fixtures::batteries().devices.len())
            && label("control-centre:battery:0").as_deref() == Some("Battery 87% charging")
            && label("control-centre:battery:2").as_deref() == Some("Logitech G309 18%")
            && label("control-centre:battery:4").as_deref() == Some("Controller 64%")
            && card.loc.y + card.size.h + 5 == button.loc.y
            && power.size.w == clock_card::POWER_SIZE
            && power.loc.x + power.size.w + 8 + 12 == card.loc.x + card.size.w
            && power.loc.y == card.loc.y + 12 + 8
            && label("control-centre:clock").as_deref() == Some("14:05")
            && label("control-centre:date").as_deref() == Some("27th September 2026")
            && label("control-centre:weather:temperature").as_deref() == Some("14°")
            && label("control-centre:weather:place").as_deref() == Some("Stockholm")
            && anchors
                .iter()
                .filter(|anchor| anchor.key.starts_with("control-centre:weather:hour:"))
                .count()
                >= 8
            && anchor("control-centre:tab:0").is_some_and(|anchor| anchor.state.selected)
            && label("control-centre:title").as_deref() == Some("Aurora")
            && label("control-centre:dial:cpu").as_deref() == Some("37%")
            && label("control-centre:dial:vram").as_deref() == Some("94%"),
        format!(
            "card {card:?} above the button {button:?}, power {power:?}, {} anchors",
            anchors.len()
        ),
    );
    // Two cards side by side under the weather: the media card left, the monitor right.
    let media_card = anchor("control-centre:media")
        .map(|anchor| anchor.rect)
        .unwrap_or_default();
    let dial = |name: &str| {
        anchor(&format!("control-centre:dial:{name}"))
            .map(|anchor| anchor.rect)
            .unwrap_or_default()
    };
    report.check(
        &format!("{name}: the cards"),
        media_card.size.w == media::CARD
            && media_card.size.h == media::CARD
            && dial("cpu").loc.x < dial("gpu").loc.x
            && dial("cpu").loc.y < dial("ram").loc.y
            && dial("gpu").loc.y < dial("vram").loc.y
            && dial("cpu").loc.x > media_card.loc.x + media_card.size.w,
        format!(
            "media {media_card:?}, dials {:?} {:?} {:?}",
            dial("cpu"),
            dial("gpu"),
            dial("ram")
        ),
    );

    let pixels = read(renderer, &target, output.fourcc())?;
    let path = dir.join(format!("{name}.png"));
    write_png(&path, output, &pixels)?;
    println!("wrote {}", path.display());
    let frames: Vec<(&Frame, Point<i32, Logical>)> = std::iter::once((&behind, Point::default()))
        .chain(surfaces.iter().map(|id| scene.layer(*id)))
        .collect();
    check_pixels(&name, output, &pixels, &frames, &Pictures::none(), report);

    // Drawn again, nothing changed: nothing is damaged.
    let (elements, ..) = paint(renderer, &mut deco, &scene);
    let damage = render(renderer, &mut tracker, &mut target, 1, &elements)?;
    report.check(
        &format!("{name}: idle second render"),
        damage.is_none(),
        format!("damage {damage:?}"),
    );

    // What moves with time: the ring, and the seek slider with its times (the player's position
    // is anchored on the monotonic clock, which the scene's fixture wall does not follow). The
    // wall time is kept at the scene's instant before each layout, so a layout for another
    // reason (a hover, a dial) finds the ring where it was.
    let ring = scene
        .host
        .widget_rect(popup, clock_card::RING_WIDGET)
        .unwrap_or_default();
    let seek = scene.host.widget_rect(popup, media::SEEK).unwrap_or_default();
    let times = Rect::new((seek.loc.x, seek.loc.y + seek.size.h).into(), (seek.size.w, 18).into());

    // The pointer on the power button: its disc lights `negative`, nothing else changes but the
    // slider's position, which moves with the scene's clock.
    if let Some(state) = scene.host.state_mut(popup) {
        state.hover = Some(clock_card::POWER);
    }
    scene.host.invalidate(popup);
    scene.ui.world.wall.mono = scene.now;
    scene.settle(&mut deco);
    let (elements, ..) = paint(renderer, &mut deco, &scene);
    let damage = render(renderer, &mut tracker, &mut target, 1, &elements)?.unwrap_or_default();
    report.check(
        &format!("{name}: hovering the power button damages it only"),
        damage_within(&damage, power, &[power, seek, times], scale),
        format!("damage {damage:?} within {power:?}, {seek:?}, {times:?}"),
    );
    if let Some(state) = scene.host.state_mut(popup) {
        state.hover = None;
    }
    scene.host.invalidate(popup);
    scene.ui.world.wall.mono = scene.now;
    scene.settle(&mut deco);
    let (elements, ..) = paint(renderer, &mut deco, &scene);
    render(renderer, &mut tracker, &mut target, 1, &elements)?;

    // A second passes: the ring's arc grows, the knob and the times may move; nothing else.
    scene.advance_wall(Duration::from_secs(1));
    scene.ui.world.wall.mono = scene.now;
    scene.settle(&mut deco);
    let (elements, ..) = paint(renderer, &mut deco, &scene);
    let damage = render(renderer, &mut tracker, &mut target, 1, &elements)?.unwrap_or_default();
    report.check(
        &format!("{name}: a second damages the ring, the seek slider and its times only"),
        damage_within(&damage, ring, &[ring, seek, times], scale),
        format!("damage {damage:?} within {ring:?}, {seek:?}, {times:?}"),
    );

    // The CPU at 80 %: its dial eases over 300 ms, damaging its own cell; then nothing changes.
    let mut hot: Stats = fixtures::stats();
    hot.cpu_percent = Some(80.0);
    model
        .stage(Staged::Upsert(Object::Stats(hot)))
        .expect("the fixture stays within the bounds");
    model.apply_done().expect("the fixture applies");
    scene.ui.world.changed = DomainSet::STATS;
    for component in &mut scene.ui.components {
        component.model_changed(&model, &scene.ui.world);
    }
    let ui = &mut scene.ui;
    if let Some(open) = ui.popup.as_mut() {
        open.popup.model_changed(&model, &ui.world);
    }
    let cell = scene
        .host
        .widget_rect(popup, monitor::Dial::Cpu.widget())
        .unwrap_or_default();
    let mut halfway = Vec::new();
    for step in 0..5 {
        scene.now += Duration::from_millis(100);
        scene.ui.world.wall.mono = scene.now;
        scene.ui.bump(&mut scene.host, popup);
        scene
            .host
            .ensure_layouts(&scene.ui, &mut deco, &scene.theme, scene.now, &mut scene.stats);
        let (elements, ..) = paint(renderer, &mut deco, &scene);
        let damage = render(renderer, &mut tracker, &mut target, 1, &elements)?;
        if step == 0 {
            halfway = damage.unwrap_or_default();
        }
    }
    let settled = {
        scene.now += Duration::from_millis(100);
        scene.ui.world.wall.mono = scene.now;
        scene.ui.bump(&mut scene.host, popup);
        scene
            .host
            .ensure_layouts(&scene.ui, &mut deco, &scene.theme, scene.now, &mut scene.stats);
        let (elements, ..) = paint(renderer, &mut deco, &scene);
        render(renderer, &mut tracker, &mut target, 1, &elements)?
    };
    let cpu = scene
        .host
        .anchors(fixtures::OUTPUT, &scene.ui)
        .into_iter()
        .find(|anchor| anchor.key == "control-centre:dial:cpu")
        .and_then(|anchor| anchor.label);
    // Once it arrived only the time-bound slider and its times still change.
    let allowed: Vec<Rectangle<i32, Physical>> = [seek, times]
        .iter()
        .map(|widget| physical_rect(Point::default(), grow(*widget, 1), scale))
        .collect();
    let quiet = settled
        .iter()
        .flatten()
        .all(|r| allowed.iter().any(|allowed| allowed.contains_rect(*r)));
    report.check(
        &format!("{name}: the CPU dial eases within its own cell"),
        cpu.as_deref() == Some("80%") && damage_within(&halfway, cell, &[cell, seek, times], scale) && quiet,
        format!("{cpu:?}, halfway {halfway:?} within {cell:?}, settled {settled:?}"),
    );
    Ok(())
}

/// The `panel-power` scene at `output` (CMP.11, 04 §2.5, 03 §6.8.6): the power grid over the whole
/// fixture output as `panel-toggle power` opens it, six tiles (the fixture's machine can
/// hibernate), a 60 % scrim over the desktop and the bar. Checked by the CPU model, its anchors, an
/// idle second render; the pointer on Reboot damages that tile only; pressing it arms it (the
/// tile turns `negative`, the line under the grid says what the next press does) and damages the
/// tile and that line only.
pub(crate) fn preview_power_grid(
    renderer: &mut VulkanRenderer,
    decorations: &DecorationsConfig,
    output: &PreviewOutput,
    dir: &Path,
    report: &mut Report,
) -> Result<(), Box<dyn Error>> {
    use super::{
        component::PanelActivation,
        host::MouseButton,
        power_grid::{PowerChoice, TILE},
    };

    let name = output.name("panel-power");
    let host_size = output.logical();
    let scale = Scale::from(output.scale);
    let mut deco = Decorations::new(decorations);
    deco.text_renderer();
    renderer.set_output_color(output.color);
    let mut target = renderer.create_buffer(output.fourcc(), (output.size.w, output.size.h).into())?;

    let mut scene = BarScene::new(decorations, output);
    let mut model = fixtures::model();
    fixtures::with_control_centre(&mut model, scene.now);
    for component in &mut scene.ui.components {
        component.model_changed(&model, &scene.ui.world);
    }
    scene.settle(&mut deco);

    // The grid over the whole output, as the panel opens a popup that places itself.
    let (world, components) = (&scene.ui.world, &mut scene.ui.components);
    let cx = world.cx(fixtures::OUTPUT, None);
    let grid = components
        .iter_mut()
        .find_map(|component| component.popup(&PopupId::PowerGrid, &cx))
        .ok_or("a component has the power grid")?;
    let spec = SurfaceSpec {
        keyboard: grid.keyboard(),
        ..SurfaceSpec::new(Band::Popup, fixtures::OUTPUT, grid.place().unwrap_or(Place::Cover))
    };
    let surface = scene.host.open(spec, scene.now);
    scene.ui.surfaces.insert(surface, UiSurface::Popup);
    scene.ui.popup = Some(OpenPopup {
        id: surface,
        output: fixtures::OUTPUT.to_owned(),
        button: None,
        popup: grid,
    });
    scene.settle(&mut deco);
    let surfaces = [scene.bar, surface];
    let mut layers = Layers::new(host_size);
    let mut tracker = OutputDamageTracker::new(output.size, scale, Transform::Normal);
    let (elements, whole) = layers.elements(renderer, &mut deco, &scene, &surfaces, output);
    render(renderer, &mut tracker, &mut target, 0, &elements)?;
    report.check(
        &format!("{name}: elements"),
        whole,
        "one element per primitive but missing icons",
    );

    let anchors = scene.host.anchors(fixtures::OUTPUT, &scene.ui);
    let anchor = |key: &str| anchors.iter().find(|anchor| anchor.key == key);
    let tiles: Vec<&str> = anchors
        .iter()
        .filter(|anchor| anchor.key.starts_with("power:"))
        .map(|anchor| anchor.key.as_str())
        .collect();
    let tile = |key: &str| anchor(key).map(|anchor| anchor.rect).unwrap_or_default();
    report.check(
        &format!("{name}: the grid"),
        anchor("power-grid").is_some_and(|anchor| anchor.rect == Rectangle::from_size(host_size))
            && tiles
                == [
                    "power:lock",
                    "power:log-out",
                    "power:sleep",
                    "power:hibernate",
                    "power:reboot",
                    "power:shut-down",
                ]
            && tile("power:lock").size.w == TILE
            && tile("power:lock").loc.y == tile("power:sleep").loc.y
            && tile("power:hibernate").loc.y > tile("power:lock").loc.y
            && tile("power:hibernate").loc.x == tile("power:lock").loc.x
            && anchor("power:hibernate").is_some_and(|anchor| !anchor.state.disabled)
            && anchor("power-grid:hint").and_then(|anchor| anchor.label.as_deref())
                == Some("←→↑↓ to choose, Enter to press, Esc to close"),
        format!("{tiles:?}"),
    );

    let pixels = read(renderer, &target, output.fourcc())?;
    let path = dir.join(format!("{name}.png"));
    write_png(&path, output, &pixels)?;
    println!("wrote {}", path.display());
    let frames = layers.frames(&scene, &surfaces);
    check_pixels(&name, output, &pixels, &frames, &Pictures::none(), report);

    // Drawn again, nothing changed: nothing is damaged.
    scene.settle(&mut deco);
    let (elements, _) = layers.elements(renderer, &mut deco, &scene, &surfaces, output);
    let damage = render(renderer, &mut tracker, &mut target, 1, &elements)?;
    report.check(
        &format!("{name}: idle second render"),
        damage.is_none(),
        format!("damage {damage:?}"),
    );

    // The pointer on Reboot: that tile lights up, nothing else changes.
    let reboot = tile("power:reboot");
    if let Some(state) = scene.host.state_mut(surface) {
        state.hover = Some(PowerChoice::Reboot.widget());
    }
    scene.host.invalidate(surface);
    scene.settle(&mut deco);
    let (elements, _) = layers.elements(renderer, &mut deco, &scene, &surfaces, output);
    let damage = render(renderer, &mut tracker, &mut target, 1, &elements)?.unwrap_or_default();
    report.check(
        &format!("{name}: hovering a tile damages it only"),
        damaged_exactly(&damage, &[reboot], scale),
        format!("damage {damage:?} within {reboot:?}"),
    );

    // A press arms it: the tile turns `negative` and the line under the grid says what is next.
    let ui = &mut scene.ui;
    let cx = ui.world.cx(fixtures::OUTPUT, None);
    let open = ui.popup.as_mut().ok_or("the grid is open")?;
    let intents = open.popup.activate(
        &cx,
        PowerChoice::Reboot.widget(),
        PanelActivation::Click {
            button: MouseButton::Left,
            double: false,
        },
    );
    report.check(
        &format!("{name}: the first press only arms"),
        intents.is_empty(),
        format!("{intents:?}"),
    );
    scene.ui.bump(&mut scene.host, surface);
    scene.settle(&mut deco);
    let (elements, _) = layers.elements(renderer, &mut deco, &scene, &surfaces, output);
    let damage = render(renderer, &mut tracker, &mut target, 1, &elements)?.unwrap_or_default();
    let anchors = scene.host.anchors(fixtures::OUTPUT, &scene.ui);
    let armed = anchors.iter().find(|anchor| anchor.key == "power-grid:armed");
    let line = armed.map(|anchor| anchor.rect).unwrap_or_default();
    report.check(
        &format!("{name}: arming damages the tile and the line under the grid only"),
        armed.is_some_and(|anchor| anchor.label.as_deref() == Some("Press again to reboot"))
            && anchors
                .iter()
                .any(|anchor| anchor.key == "power:reboot" && anchor.state.open)
            && damage_within(&damage, reboot, &[reboot, line], scale),
        format!("damage {damage:?} within {reboot:?} and {line:?}"),
    );
    let pixels = read(renderer, &target, output.fourcc())?;
    let armed_name = output.name("panel-power-armed");
    let path = dir.join(format!("{armed_name}.png"));
    write_png(&path, output, &pixels)?;
    // Against the model as the first render is, which also leaves the icons of the bar under the
    // grid out of its golden: they are this machine's (a theme's, or the mark of a window that
    // has none), and judged whole the golden held them.
    let frames = layers.frames(&scene, &surfaces);
    check_pixels(&armed_name, output, &pixels, &frames, &Pictures::none(), report);
    Ok(())
}

// ---- the clipboard manager (CMP.12) --------------------------------------------------------

/// The `panel-clipboard` scene at `output` (04 §2.5, 03 §6.10.2): the manager opened at the
/// pointer over the fixture's bar, on the fixture's history (a word, code, a picture, files with a
/// thumbnail and "+2 more", a colour, a link) with the two stand-in thumbnails defined from sealed
/// memfds as the helper sends them. Checked: one element per primitive (a theme icon the machine
/// lacks draws nothing), the card at the pointer + (12, 12), the anchors, the picture's pixels, the
/// rest against the CPU model, an idle second render that damages nothing, the wipe button's first
/// press damaging only itself and its hint, and the pointer on a row damaging that row only.
pub(crate) fn preview_clipboard(
    renderer: &mut VulkanRenderer,
    decorations: &DecorationsConfig,
    output: &PreviewOutput,
    dir: &Path,
    report: &mut Report,
) -> Result<(), Box<dyn Error>> {
    use super::{
        clipboard::{entry_widget, CARD, POINTER_OFFSET, WIPE},
        component::PanelActivation,
        core::images,
        host::MouseButton,
    };
    use crate::ui::{
        kit::image::ImageLimit,
        preview::{matches, sealed_image},
    };
    use skarn_panel_proto::panel::ClipId;

    let name = output.name("panel-clipboard");
    let scale = Scale::from(output.scale);
    let host_size = output.logical();
    let mut deco = Decorations::new(decorations);
    deco.text_renderer();
    renderer.set_output_color(output.color);
    let mut target = renderer.create_buffer(output.fourcc(), (output.size.w, output.size.h).into())?;
    let no_pictures = Pictures::none();

    // The thumbnails as the helper sends them: the picture's at the card's width, the photo's
    // at a file row's size.
    let defined = [
        deco.images_mut().define(
            images::key(fixtures::CLIP_IMAGE),
            sealed_image(416, 234, |_, _| fixtures::CLIP_IMAGE_COLOUR)?,
            416,
            234,
            416 * 4,
            ImageLimit::Picture,
        ),
        deco.images_mut().define(
            images::key(fixtures::CLIP_FILE_THUMB),
            sealed_image(96, 96, |_, _| fixtures::CLIP_FILE_THUMB_COLOUR)?,
            96,
            96,
            96 * 4,
            ImageLimit::Picture,
        ),
    ];
    report.check(
        &format!("{name}: defined"),
        defined.iter().all(Result::is_ok),
        format!("{defined:?}"),
    );

    // The bar with the fixture's history, and the manager opened as `panel-toggle clipboard`
    // opens it, the pointer over the bar's right half above it.
    let mut model = fixtures::model();
    fixtures::with_clipboard(&mut model);
    let mut scene = BarScene::new(decorations, output);
    scene.ui.world.pointer = Point::from((600, 60));
    for component in &mut scene.ui.components {
        component.model_changed(&model, &scene.ui.world);
    }
    scene.settle(&mut deco);
    let popup = {
        let (world, components) = (&scene.ui.world, &mut scene.ui.components);
        let cx = world.cx(fixtures::OUTPUT, None);
        components
            .iter_mut()
            .find_map(|component| component.popup(&PopupId::Clipboard, &cx))
            .ok_or("a component has the manager")?
    };
    let spec = SurfaceSpec {
        keyboard: popup.keyboard(),
        ..SurfaceSpec::new(
            Band::Popup,
            fixtures::OUTPUT,
            popup.place().ok_or("the manager places itself")?,
        )
    };
    let surface = scene.host.open(spec, scene.now);
    scene.ui.surfaces.insert(surface, UiSurface::Popup);
    scene.ui.popup = Some(OpenPopup {
        id: surface,
        output: fixtures::OUTPUT.to_owned(),
        button: None,
        popup,
    });
    scene.settle(&mut deco);

    let surfaces = [scene.bar, surface];
    let mut layers = Layers::new(host_size);
    let mut tracker = OutputDamageTracker::new(output.size, scale, Transform::Normal);
    // Drawn until the thumbnails are uploaded.
    let mut whole = false;
    let mut age = 0;
    for _ in 0..64 {
        deco.images_mut().begin_frame(renderer);
        let (elements, all) = layers.elements(renderer, &mut deco, &scene, &surfaces, output);
        render(renderer, &mut tracker, &mut target, age, &elements)?;
        (age, whole) = (1, all);
        if !layers.painters.iter().any(|painter| painter.pending()) {
            break;
        }
    }
    report.check(
        &format!("{name}: elements"),
        whole,
        "one element per primitive but missing icons",
    );

    let anchors = scene.host.anchors(fixtures::OUTPUT, &scene.ui);
    let anchor = |key: &str| anchors.iter().find(|anchor| anchor.key == key);
    let entries: Vec<&str> = anchors
        .iter()
        .filter_map(|anchor| anchor.key.strip_prefix("clipboard:entry:"))
        .collect();
    let card = anchor("clipboard").map(|anchor| anchor.rect);
    report.check(
        &format!("{name}: the card"),
        card.is_some_and(|card| {
            (card.loc.x, card.loc.y) == (600 + POINTER_OFFSET.0, 60 + POINTER_OFFSET.1)
                && (card.size.w, card.size.h) == CARD
        }) && entries.len() >= 4
            && entries[0] == "6"
            && anchor("clipboard:entry:6").is_some_and(|anchor| anchor.state.selected)
            && anchor("clipboard:search").is_some()
            && anchor("clipboard:wipe").is_some_and(|anchor| !anchor.state.disabled)
            && anchor("clipboard:hint").is_none(),
        format!("card {card:?}, entries {entries:?}"),
    );

    // The picture's own pixels: the middle of its row's picture.
    let pixels = read(renderer, &target, output.fourcc())?;
    let row = anchor("clipboard:entry:4").map(|anchor| anchor.rect);
    let middle = row.map(|row| {
        Point::from((
            f64::from(row.loc.x + row.size.w / 2) + 0.5,
            f64::from(row.loc.y + 8 + 80) + 0.5,
        ))
    });
    let picture = middle.map(|middle| matches(output, &pixels, middle, &[fixtures::CLIP_IMAGE_COLOUR]));
    report.check(
        &format!("{name}: the picture's thumbnail"),
        picture.as_ref().is_some_and(Result::is_ok),
        format!("{picture:?} at {middle:?}"),
    );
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

    // The first press on the trash button arms it: the button and the hint over the list change,
    // nothing else.
    let now = scene.now;
    let armed = {
        let ui = &mut scene.ui;
        let open = ui.popup.as_mut().ok_or("the manager is open")?;
        let mut cx = ui.world.cx(fixtures::OUTPUT, None);
        cx.now.mono = now;
        let click = PanelActivation::Click {
            button: MouseButton::Left,
            double: false,
        };
        Some(open.popup.activate(&cx, WIPE, click))
    };
    scene.ui.bump(&mut scene.host, surface);
    scene
        .host
        .ensure_layouts(&scene.ui, &mut deco, &scene.theme, now, &mut scene.stats);
    let (elements, _) = layers.elements(renderer, &mut deco, &scene, &surfaces, output);
    let damage = render(renderer, &mut tracker, &mut target, 1, &elements)?.unwrap_or_default();
    let anchors = scene.host.anchors(fixtures::OUTPUT, &scene.ui);
    let rects: Vec<Rect> = ["clipboard:wipe", "clipboard:hint"]
        .iter()
        .filter_map(|key| anchors.iter().find(|anchor| anchor.key == *key))
        .map(|anchor| anchor.rect)
        .collect();
    report.check(
        &format!("{name}: arming the wipe damages its button and the hint only"),
        armed.as_ref().is_some_and(Vec::is_empty) && rects.len() == 2 && damaged_exactly(&damage, &rects, scale),
        format!("armed {armed:?}, damage {damage:?} within {rects:?}"),
    );

    // The pointer on the code's row: that row changes, nothing else.
    let code = entry_widget(ClipId(5));
    if let Some(state) = scene.host.state_mut(surface) {
        state.hover = Some(code);
    }
    scene.host.invalidate(surface);
    scene
        .host
        .ensure_layouts(&scene.ui, &mut deco, &scene.theme, now, &mut scene.stats);
    let (elements, _) = layers.elements(renderer, &mut deco, &scene, &surfaces, output);
    let damage = render(renderer, &mut tracker, &mut target, 1, &elements)?.unwrap_or_default();
    let anchors = scene.host.anchors(fixtures::OUTPUT, &scene.ui);
    let row: Vec<Rect> = anchors
        .iter()
        .filter(|anchor| anchor.key == "clipboard:entry:5")
        .map(|anchor| anchor.rect)
        .collect();
    report.check(
        &format!("{name}: hovering a row damages that row only"),
        row.len() == 1 && damaged_exactly(&damage, &row, scale),
        format!("damage {damage:?} within {row:?}"),
    );
    Ok(())
}
