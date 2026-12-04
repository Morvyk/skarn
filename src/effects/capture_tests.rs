//! Captures and the blur (contract §3.5, §5.7, §10.1): an output capture shows a blurred window as
//! the display does, a window capture is the client's raw pixels, an idle scene runs no job. The
//! compositor is the headless one of [`super::render_tests`]; the captures are drawn as the output
//! hook of `capture::render` draws them (scene, `track`, `execute`, render) and read back.

use std::time::{Duration, Instant};

use smithay::{
    backend::{
        allocator::Fourcc,
        renderer::{ExportMem, Texture},
    },
    desktop::Window,
    output::Output,
    utils::{Point, Rectangle, Scale},
};

use super::{
    context::{BlurContext, Executed, Tracked},
    render_tests::{pump_for, settle, window_sized, world_at, TestSocket, BLUE, GREEN, RED},
    window::BlurRequest,
};
use crate::{
    capture::{
        geometry::SourceGeometry,
        scene::{self, CaptureBlur, CapturePointer},
    },
    color::OutputColorState,
    input::seat_tests::{App, Harness},
    screenshot::freeze::render_scene_into,
};

/// A capture as bytes (`Abgr8888`: R, G, B, A in memory).
struct Shot {
    width: usize,
    bytes: Vec<u8>,
    tracked: Tracked,
    executed: Executed,
}

impl Shot {
    fn at(&self, x: i32, y: i32) -> [u8; 3] {
        let i = (y as usize * self.width + x as usize) * 4;
        [self.bytes[i], self.bytes[i + 1], self.bytes[i + 2]]
    }
}

/// `output` captured as the hook does, without the pointer: its scene with `context`'s backdrops
/// (or none), `track`ed and `execute`d when asked.
fn capture(harness: &mut Harness, output: &Output, mut context: Option<&mut BlurContext>, execute: bool) -> Shot {
    let state = &mut harness.state;
    let node = state.backend.primary_node;
    let area = state.space.output_geometry(output).expect("the output is shown");
    let mode = output.current_mode().expect("a mode");
    let geometry = SourceGeometry::output(
        area.loc,
        mode.size,
        output.current_transform(),
        output.current_scale().fractional_scale(),
    );
    let pointer = CapturePointer {
        cursor: &state.backend.cursor,
        status: &state.cursor_status,
        location: state.pointer.current_location(),
        dnd_icon: None,
        now: Duration::ZERO,
    };
    let renderer = &mut state.backend.devices.get_mut(&node).expect("a device").renderer;
    let display = renderer.output_color();
    renderer.set_output_color(OutputColorState::SDR);
    let config = state.effects.blur();
    let scene = scene::output_scene(
        renderer,
        output,
        area,
        &state.space,
        &mut state.decorations,
        &pointer,
        geometry.scale,
        None,
        None,
        context.as_mut().map(|context| CaptureBlur {
            context,
            config,
        }),
        true,
    );
    let now = Instant::now();
    let mut tracked = Tracked::default();
    let mut executed = Executed::default();
    if let Some(context) = context.as_mut() {
        tracked = scene.track(context, now);
        if execute {
            executed = scene.execute(context, renderer, now);
        }
    }
    let (texture, sync) =
        render_scene_into(renderer, &scene, false, Fourcc::Abgr8888, geometry.size, geometry.scale).expect("a render");
    let _ = sync.wait();
    let size = texture.size();
    let mapping = renderer
        .copy_texture(&texture, Rectangle::from_size(size), Fourcc::Abgr8888)
        .expect("a readback");
    let bytes = renderer.map_texture(&mapping).expect("mapped").to_vec();
    renderer.set_output_color(display);
    Shot {
        width: size.w as usize,
        bytes,
        tracked,
        executed,
    }
}

struct World {
    harness: Harness,
    output: Output,
    socket: TestSocket,
    app: App,
    c: Window,
}

/// Red and blue windows side by side, a green one (half transparent, blurred) over their edge.
fn world(hdr: bool) -> Option<World> {
    let (mut harness, output) = world_at(hdr, 1.0)?;
    let socket = TestSocket::connect(&mut harness, "efx11-pixels");
    let mut app = harness.connect();
    let _a = window_sized(&mut harness, &mut app, RED, (12, 66), (120, 96));
    let _b = window_sized(&mut harness, &mut app, BLUE, (138, 66), (120, 96));
    let (c, _tc) = window_sized(&mut harness, &mut app, GREEN, (90, 84), (84, 60));
    settle(&mut harness, &output, &mut app);
    assert!(harness.state.set_window_opacity(&c.clone(), Some(0.5)).unwrap());
    assert!(harness.state.set_window_blur(&c.clone(), BlurRequest::On));
    harness.state.schedule_repaint_all();
    settle(&mut harness, &output, &mut app);
    Some(World {
        harness,
        output,
        socket,
        app,
        c,
    })
}

impl World {
    fn region(&self) -> Rectangle<i32, smithay::utils::Logical> {
        self.harness.state.space.element_geometry(&self.c).expect("mapped")
    }
}

/// The largest channel difference over a grid inside `region`, inset by `inset`.
fn worst(a: &Shot, b: &Shot, region: Rectangle<i32, smithay::utils::Logical>, inset: i32) -> u8 {
    let mut worst = 0;
    for y in (region.loc.y + inset..region.loc.y + region.size.h - inset).step_by(3) {
        for x in (region.loc.x + inset..region.loc.x + region.size.w - inset).step_by(3) {
            let (p, q) = (a.at(x, y), b.at(x, y));
            for k in 0..3 {
                worst = worst.max(p[k].abs_diff(q[k]));
            }
        }
    }
    worst
}

#[test]
fn an_output_capture_equals_the_display_in_sdr() {
    let Some(mut world) = world(false) else {
        return;
    };
    let mut context = BlurContext::default();
    let shot = capture(&mut world.harness, &world.output, Some(&mut context), true);
    assert!(shot.tracked.backdrops >= 1, "the blurred window has a backdrop in the capture's list");
    assert!(shot.executed.jobs >= 1, "and its picture was drawn");
    let display = world.socket.readback(&mut world.harness);
    let region = world.region();
    let mut worst_seen = 0.0f32;
    // Inside the client area's rounded corners, which the frame behind shows through.
    for y in (region.loc.y + 10..region.loc.y + region.size.h - 10).step_by(3) {
        for x in (region.loc.x + 10..region.loc.x + region.size.w - 10).step_by(3) {
            let shown = display.at(Point::from((x, y)));
            let captured = shot.at(x, y);
            for k in 0..3 {
                worst_seen = worst_seen.max((shown[k] - f32::from(captured[k]) / 255.0).abs());
            }
        }
    }
    eprintln!("capture vs display: {:.2}/255", worst_seen * 255.0);
    assert!(worst_seen <= 2.0 / 255.0, "{:.2}/255 off the display", worst_seen * 255.0);

    // The blur is in the capture: without it the window's backdrop is the unblurred scene.
    let flat = capture(&mut world.harness, &world.output, None, false);
    assert!(worst(&shot, &flat, region, 10) >= 4, "the capture without a context is not blurred");
    world.app.sync(&mut world.harness);
}

#[test]
fn an_output_capture_on_an_hdr_output_equals_the_sdr_one() {
    // One compositor at a time: the harness holds a process-wide lock.
    let shoot = |hdr: bool| {
        let mut world = world(hdr)?;
        let mut context = BlurContext::default();
        let shot = capture(&mut world.harness, &world.output, Some(&mut context), true);
        assert!(shot.executed.jobs >= 1);
        Some((shot, world.region()))
    };
    let Some((shot_hdr, _)) = shoot(true) else {
        return;
    };
    let Some((shot_sdr, region)) = shoot(false) else {
        return;
    };
    let difference = worst(&shot_hdr, &shot_sdr, region, 10);
    eprintln!("hdr capture vs sdr capture: {difference}/255");
    assert!(difference <= 3, "{difference}/255 apart");
}

#[test]
fn an_idle_scene_costs_no_job_and_a_change_costs_one() {
    let Some(mut world) = world(false) else {
        return;
    };
    let mut context = BlurContext::default();
    let first = capture(&mut world.harness, &world.output, Some(&mut context), true);
    assert!(first.executed.jobs >= 1);
    let jobs = context.stats().jobs;
    for _ in 0..3 {
        let idle = capture(&mut world.harness, &world.output, Some(&mut context), true);
        assert_eq!(idle.tracked.pending, 0, "nothing is pending on an unchanged scene");
        assert_eq!(idle.executed.jobs, 0);
    }
    assert_eq!(context.stats().jobs, jobs, "idle captures ran no job");

    // Tracked but never executed (no probe found anything): nothing is drawn, and it stays pending.
    let c = world.c.clone();
    world.harness.state.space.map_element(c, (60, 100), false);
    let tracked = capture(&mut world.harness, &world.output, Some(&mut context), false);
    assert_eq!(tracked.tracked.pending, 1);
    assert_eq!(context.stats().jobs, jobs, "track alone runs no job");
    let done = capture(&mut world.harness, &world.output, Some(&mut context), true);
    assert_eq!(done.executed.jobs, 1);
}

#[test]
fn a_window_capture_is_the_clients_raw_pixels() {
    let Some(mut world) = world(false) else {
        return;
    };
    let window = world.c.clone();
    let area = world.region();
    let state = &mut world.harness.state;
    let node = state.backend.primary_node;
    let geometry = SourceGeometry::toplevel(area, 1.0, 8192);
    let renderer = &mut state.backend.devices.get_mut(&node).expect("a device").renderer;
    renderer.set_output_color(OutputColorState::SDR);
    let scene = scene::window_scene(renderer, &window, area, &[], &geometry, None);
    let tracked = scene.track(&mut BlurContext::default(), Instant::now());
    assert_eq!(tracked.backdrops, 0, "a window scene has no backdrop");
    let (texture, sync) =
        render_scene_into(renderer, &scene, false, Fourcc::Abgr8888, geometry.size, geometry.content_scale())
            .expect("a render");
    let _ = sync.wait();
    let size = texture.size();
    let mapping = renderer
        .copy_texture(&texture, Rectangle::from_size(size), Fourcc::Abgr8888)
        .expect("a readback");
    let bytes = renderer.map_texture(&mapping).expect("mapped").to_vec();
    let at = |x: usize, y: usize| &bytes[(y * size.w as usize + x) * 4..][..4];
    // The window is half transparent and blurred on the screen; its capture is opaque green.
    for (x, y) in [(42, 30), (20, 20), (60, 40)] {
        assert_eq!(at(x, y), [0, 255, 0, 255], "raw pixel at ({x}, {y})");
    }
    let _ = (Scale::from(1.0), world.app.sync(&mut world.harness));
}

#[test]
fn a_screenshot_still_shows_the_blur_as_the_screen_does() {
    let Some(mut world) = world(false) else {
        return;
    };
    let output = world.output.clone();
    let frozen = world
        .harness
        .state
        .screenshot_render_stills(&[output], false, true, None)
        .expect("the stills render");
    let display = world.socket.readback(&mut world.harness);
    let region = world.region();
    let node = world.harness.state.backend.primary_node;
    let renderer = &mut world.harness.state.backend.devices.get_mut(&node).expect("a device").renderer;
    // The still and the frozen picture the editor shows (the display copy, or the still itself).
    let textures = [&frozen.stills[0].texture, &frozen.views[0].texture];
    for texture in textures {
        let size = texture.size();
        let mapping = renderer
            .copy_texture(texture, Rectangle::from_size(size), Fourcc::Abgr8888)
            .expect("a readback");
        let bytes = renderer.map_texture(&mapping).expect("mapped").to_vec();
        let mut worst_seen = 0.0f32;
        for y in (region.loc.y + 10..region.loc.y + region.size.h - 10).step_by(3) {
            for x in (region.loc.x + 10..region.loc.x + region.size.w - 10).step_by(3) {
                let i = (y as usize * size.w as usize + x as usize) * 4;
                let shown = display.at(Point::from((x, y)));
                for k in 0..3 {
                    worst_seen = worst_seen.max((shown[k] - f32::from(bytes[i + k]) / 255.0).abs());
                }
            }
        }
        assert!(worst_seen <= 2.0 / 255.0, "{:.2}/255 off the display", worst_seen * 255.0);
    }
    world.app.sync(&mut world.harness);
}

// ---- windows marked "no screen cast" (`capture::shield`) -----------------------------------

/// Red and blue windows side by side on the 320 × 240 output, nothing blurred.
struct Pair {
    harness: Harness,
    output: Output,
    socket: TestSocket,
    app: App,
    red: Window,
    blue: Window,
    red_toplevel: crate::input::seat_tests::Toplevel,
    blue_toplevel: crate::input::seat_tests::Toplevel,
}

fn pair() -> Option<Pair> {
    let (mut harness, output) = world_at(false, 1.0)?;
    let socket = TestSocket::connect(&mut harness, "shield-pixels");
    let mut app = harness.connect();
    let (red, red_toplevel) = window_sized(&mut harness, &mut app, RED, (12, 66), (120, 96));
    let (blue, blue_toplevel) = window_sized(&mut harness, &mut app, BLUE, (138, 66), (120, 96));
    settle(&mut harness, &output, &mut app);
    harness.state.capture_refresh();
    Some(Pair {
        harness,
        output,
        socket,
        app,
        red,
        blue,
        red_toplevel,
        blue_toplevel,
    })
}

const BLACK: [u8; 3] = [0, 0, 0];

/// Lets the compositor turn for a moment, as its loop does (the capture pass keeps the window
/// list the IPC names windows by), without waiting for a frame.
fn quiet(harness: &mut Harness) {
    pump_for(harness, Duration::from_millis(40));
    harness.state.capture_refresh();
}

/// Every pixel of `rect` in `shot` (the part of it on the 320 × 240 output), when they are all
/// one colour.
fn all_of(shot: &Shot, rect: Rectangle<i32, smithay::utils::Logical>) -> Option<[u8; 3]> {
    let rect = rect.intersection(Rectangle::from_size((320, 240).into())).expect("on the output");
    let first = shot.at(rect.loc.x, rect.loc.y);
    for y in rect.loc.y..rect.loc.y + rect.size.h {
        for x in rect.loc.x..rect.loc.x + rect.size.w {
            if shot.at(x, y) != first {
                return None;
            }
        }
    }
    Some(first)
}

/// The mark makes the window opaque black in an output's capture, all of its frame and nothing
/// else, while the display and Skarn's own screenshot go on showing it; lifting it brings the
/// window back.
#[test]
fn a_window_marked_no_screencast_is_black_in_a_capture_and_nowhere_else() {
    let Some(mut pair) = pair() else {
        return;
    };
    let (in_red, in_blue, desktop) = ((72, 114), (198, 114), (160, 20));
    let before = capture(&mut pair.harness, &pair.output, None, false);
    assert_eq!(before.at(in_red.0, in_red.1), [255, 0, 0]);
    assert_eq!(before.at(in_blue.0, in_blue.1), [0, 0, 255]);

    assert!(!crate::window::shielded(&pair.red));
    assert!(pair.harness.state.set_window_no_screencast(&pair.red, true));
    assert!(!pair.harness.state.set_window_no_screencast(&pair.red, true), "it was marked already");
    assert!(crate::window::shielded(&pair.red) && !crate::window::shielded(&pair.blue));
    // Nothing on the display changes with the mark, so no frame comes to wait for.
    quiet(&mut pair.harness);

    // The capture: black over the whole frame (its rounded corners included), the neighbour
    // and the desktop as they were, to the pixel next to the frame.
    let state = &pair.harness.state;
    let rects = crate::capture::shield::shield_rects(&pair.red, &state.space, &state.decorations).expect("mapped");
    let geometry = state.space.element_geometry(&pair.red).expect("mapped");
    assert_eq!(rects.len(), 1, "a window without popups is one rectangle");
    assert!(rects[0].contains_rect(geometry), "{:?} covers {geometry:?}", rects[0]);
    let shielded = capture(&mut pair.harness, &pair.output, None, false);
    assert_eq!(all_of(&shielded, rects[0]), Some(BLACK));
    assert_eq!(shielded.at(in_blue.0, in_blue.1), [0, 0, 255]);
    assert_eq!(shielded.at(desktop.0, desktop.1), before.at(desktop.0, desktop.1));
    let (left, right) = (rects[0].loc.x - 1, rects[0].loc.x + rects[0].size.w);
    assert_eq!(shielded.at(left, in_red.1), before.at(left, in_red.1));
    assert_eq!(shielded.at(right, in_red.1), before.at(right, in_red.1));

    // The display shows the window as ever.
    let display = pair.socket.readback(&mut pair.harness);
    let shown = display.at(Point::from(in_red));
    assert!(shown[0] > 0.95 && shown[1] < 0.05 && shown[2] < 0.05, "the display shows {shown:?}");

    // So does Skarn's own screenshot: the user's own act on their own screen.
    let output = pair.output.clone();
    let frozen = pair
        .harness
        .state
        .screenshot_render_stills(&[output], false, true, None)
        .expect("the stills render");
    let node = pair.harness.state.backend.primary_node;
    let renderer = &mut pair.harness.state.backend.devices.get_mut(&node).expect("a device").renderer;
    let still = &frozen.stills[0].texture;
    let size = still.size();
    let mapping = renderer
        .copy_texture(still, Rectangle::from_size(size), Fourcc::Abgr8888)
        .expect("a readback");
    let bytes = renderer.map_texture(&mapping).expect("mapped").to_vec();
    let i = (in_red.1 as usize * size.w as usize + in_red.0 as usize) * 4;
    assert_eq!(&bytes[i..i + 3], &[255, 0, 0], "the screenshot shows the window");

    // A capture of the window itself, and the share dialog's picture of it: black, all of it.
    let own = scene::shielded_window_scene();
    assert!(own.elements(true).is_empty());
    assert_eq!(own.clear(), crate::capture::shield::SHIELD);

    // Lifted: the capture shows it again.
    assert!(pair.harness.state.set_window_no_screencast(&pair.red, false));
    quiet(&mut pair.harness);
    let after = capture(&mut pair.harness, &pair.output, None, false);
    assert_eq!(after.at(in_red.0, in_red.1), [255, 0, 0]);
    pair.app.sync(&mut pair.harness);
}

/// What a marked window shows beyond itself is black too: a popup of it, and a window that is
/// a dialog of it (which is not marked itself, and comes back when the mark is lifted).
#[test]
fn the_popups_and_the_dialogs_of_a_marked_window_are_black_with_it() {
    use crate::window::{Transient, TransientKind};

    let Some(mut pair) = pair() else {
        return;
    };
    // A menu of the red window, drawn green, and the blue window made a dialog of the red one.
    let menu = pair.app.menu(&mut pair.harness, &pair.red_toplevel);
    pair.app.draw_menu(&mut pair.harness, &menu, GREEN);
    settle(&mut pair.harness, &pair.output, &mut pair.app);
    let before = capture(&mut pair.harness, &pair.output, None, false);
    let state = &pair.harness.state;
    let red = state.space.element_geometry(&pair.red).expect("mapped");
    let in_menu = (red.loc.x + 20, red.loc.y + 20);
    let in_blue = (198, 114);
    assert_eq!(before.at(in_menu.0, in_menu.1), [0, 255, 0], "the menu shows before the mark");

    crate::window::set_transient(
        &pair.blue,
        Some(Transient {
            parent: pair.red.clone(),
            modal: false,
            kind: TransientKind::Toplevel,
        }),
    );
    assert!(pair.harness.state.set_window_no_screencast(&pair.red, true));
    quiet(&mut pair.harness);
    assert!(crate::window::shielded(&pair.blue), "a dialog of a marked window");
    assert!(!crate::window::no_screencast(&pair.blue), "which is not marked itself");
    let stack: Vec<Window> = pair.harness.state.space.elements().cloned().collect();
    assert_eq!(crate::window::shielded_windows(&stack).len(), 2);

    // Two rectangles for the red window: its frame, and its menu.
    let state = &pair.harness.state;
    let rects = crate::capture::shield::shield_rects(&pair.red, &state.space, &state.decorations).expect("mapped");
    assert_eq!(rects.len(), 2, "{rects:?}");
    assert_eq!(rects[1].size, (100, 60).into(), "the menu's geometry");
    let shielded = capture(&mut pair.harness, &pair.output, None, false);
    assert_eq!(shielded.at(in_menu.0, in_menu.1), BLACK, "the menu is not in the capture");
    assert_eq!(all_of(&shielded, rects[0]), Some(BLACK));
    assert_eq!(all_of(&shielded, rects[1]), Some(BLACK));
    assert_eq!(shielded.at(in_blue.0, in_blue.1), BLACK, "nor is the dialog");

    // The dialog becomes a window of its own again: it shows, the red one stays black.
    crate::window::set_transient(&pair.blue, None);
    assert!(!crate::window::shielded(&pair.blue));
    let loose = capture(&mut pair.harness, &pair.output, None, false);
    assert_eq!(loose.at(in_blue.0, in_blue.1), [0, 0, 255]);
    assert_eq!(loose.at(in_menu.0, in_menu.1), BLACK);
    pair.app.sync(&mut pair.harness);
}

/// The action, as the IPC and the menus send it: one window by default, and with `app` every
/// window of the application, the ones it opens afterwards included, until `app` lifts it.
#[test]
fn the_action_marks_a_window_or_its_whole_application() {
    use skarn_ipc::action::{Action, Toggle};

    use crate::ipc::actions::{ActionContext, ActionStart};

    let Some(mut pair) = pair() else {
        return;
    };
    let id = |harness: &Harness, window: &Window| harness.state.ipc_window_id(window).expect("listed");
    let run = |harness: &mut Harness, state: Toggle, window: Option<&Window>, app: bool| {
        let action = Action::SetWindowNoScreencast {
            state,
            id: window.map(|window| id(harness, window)),
            app,
        };
        match harness.state.run_action(&action, &ActionContext::bind()) {
            ActionStart::Done(result) => result.expect("the action runs"),
            ActionStart::Pending(_) => panic!("the action does not wait"),
        }
    };
    let listed = |harness: &Harness, window: &Window| {
        let id = id(harness, window);
        let windows = harness.state.ipc_windows();
        windows.iter().find(|listed| listed.id == id).expect("listed").no_screencast
    };

    // One window: toggled on, off, and set.
    let reply = run(&mut pair.harness, Toggle::Toggle, Some(&pair.red), false);
    assert_eq!(reply.window, Some(id(&pair.harness, &pair.red)));
    assert!(listed(&pair.harness, &pair.red) && !listed(&pair.harness, &pair.blue));
    run(&mut pair.harness, Toggle::Toggle, Some(&pair.red), false);
    assert!(!listed(&pair.harness, &pair.red));
    run(&mut pair.harness, Toggle::Off, Some(&pair.red), false);
    assert!(!listed(&pair.harness, &pair.red));
    assert!(pair.harness.state.no_screencast_apps.is_empty(), "one window is no application");

    // The application: both windows are a mail client's, whatever the case of the id.
    pair.red_toplevel.set_app_id("org.example.Mail");
    pair.blue_toplevel.set_app_id("org.example.mail");
    pair.app.sync(&mut pair.harness);
    quiet(&mut pair.harness);
    let app_id = crate::window::app_id(&pair.red);
    assert_eq!(app_id, "org.example.Mail");
    run(&mut pair.harness, Toggle::Toggle, Some(&pair.red), true);
    assert!(listed(&pair.harness, &pair.red) && listed(&pair.harness, &pair.blue));
    assert!(pair.harness.state.no_screencast_apps.contains(&app_id.to_lowercase()));

    // A window it opens later is marked as it is listed, before it has ever been captured.
    // (Its compose window: a toplevel of its own, no dialog of anything.)
    let (green, green_toplevel) = window_sized(&mut pair.harness, &mut pair.app, GREEN, (60, 20), (80, 40));
    assert!(!crate::window::no_screencast(&green), "it has no application id yet");
    green_toplevel.set_app_id("org.example.Mail");
    pair.app.sync(&mut pair.harness);
    quiet(&mut pair.harness);
    assert!(crate::window::no_screencast(&green), "a new window of a marked application");
    assert!(listed(&pair.harness, &green));
    let shot = capture(&mut pair.harness, &pair.output, None, false);
    let geometry = pair.harness.state.space.element_geometry(&green).expect("mapped");
    assert_eq!(all_of(&shot, geometry), Some(BLACK));

    // One window let back in by itself; the application stays marked, so `toggle` with `app`
    // lifts it for all of them and forgets the application.
    run(&mut pair.harness, Toggle::Off, Some(&pair.blue), false);
    assert!(!listed(&pair.harness, &pair.blue) && listed(&pair.harness, &pair.red));
    run(&mut pair.harness, Toggle::Toggle, Some(&pair.blue), true);
    for window in [&pair.red, &pair.blue, &green] {
        assert!(!listed(&pair.harness, window));
    }
    assert!(pair.harness.state.no_screencast_apps.is_empty());
    let (later, later_toplevel) = window_sized(&mut pair.harness, &mut pair.app, GREEN, (200, 180), (60, 40));
    later_toplevel.set_app_id("org.example.Mail");
    pair.app.sync(&mut pair.harness);
    quiet(&mut pair.harness);
    assert!(!crate::window::no_screencast(&later), "the application was forgotten");

    // It needs the capture class: a peer that may only arrange windows cannot lift a mark.
    let action = Action::SetWindowNoScreencast {
        state: Toggle::Off,
        id: None,
        app: false,
    };
    assert_eq!(action.class(), skarn_ipc::Class::Capture);
    pair.app.sync(&mut pair.harness);
}
