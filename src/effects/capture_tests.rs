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
    render_tests::{settle, window_sized, world_at, TestSocket, BLUE, GREEN, RED},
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
