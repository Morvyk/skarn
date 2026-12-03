//! Opacity as the renderer draws it (contract §3, §10.1): a compositor with a headless output whose
//! real Vulkan frames are read back through the test socket, windows of real clients under rules,
//! and the lists the display and the captures build. On a machine without a DRM render node, or
//! without FP16 for the HDR cases, the tests print why and pass.

use std::{
    io::{Read, Write},
    os::unix::{fs::DirBuilderExt, net::UnixStream},
    path::PathBuf,
    time::{Duration, Instant},
};

use serde_json::{json, Value};
use smithay::{
    backend::renderer::element::{Element, Id, RenderElement},
    desktop::Window,
    output::Output,
    reexports::wayland_server::Resource,
    utils::{Logical, Point, Rectangle, Scale},
    wayland::seat::WaylandFocus,
};
use wayland_protocols_wlr::layer_shell::v1::client::{zwlr_layer_shell_v1, zwlr_layer_surface_v1};

use super::view::EffectsMode;
use crate::{
    backend::{
        device::OutputId,
        headless::{headless_for_tests, HeadlessOutputSpec},
        render_elements::{framed_window_elements, output_elements_at, OutputContent, SkarnRenderElement},
    },
    color::{ColorMode, OutputColorState},
    config::{parse, OutputConfig},
    input::seat_tests::{App, Harness, Toplevel},
    layer::seat_tests::Shell,
    state::Skarn,
};

pub(crate) const RED: [u8; 4] = [0, 0, 255, 255];
pub(crate) const BLUE: [u8; 4] = [255, 0, 0, 255];
pub(crate) const GREEN: [u8; 4] = [0, 255, 0, 255];

/// A compositor with one 320x240 output, in HDR (PQ) when `hdr`, that has shown its first frame;
/// `None` (and why, printed) where that cannot be had.
fn world(hdr: bool) -> Option<(Harness, Output)> {
    world_at(hdr, 1.0)
}

/// [`world`] with the output at `scale`: its mode is 320x240 pixels, so the layout is 320/scale wide.
pub(crate) fn world_at(hdr: bool, scale: f64) -> Option<(Harness, Output)> {
    let mut harness = Harness::new()?;
    if let Err(why) = headless_for_tests(&mut harness.state) {
        eprintln!("skipped: {why}");
        return None;
    }
    let spec = HeadlessOutputSpec::parse(&format!("HEADLESS-1=320x240@60{}", if hdr { ",hdr" } else { "" })).unwrap();
    if hdr || scale != 1.0 {
        harness.state.config.outputs.insert(
            spec.name.clone(),
            OutputConfig {
                hdr: if hdr { ColorMode::Hdr } else { ColorMode::Sdr },
                scale: (scale != 1.0).then_some(scale),
                ..OutputConfig::default()
            },
        );
    }
    let output = harness
        .state
        .add_headless_output(&spec)
        .expect("the output is added")
        .expect("the output is enabled");
    let id = output.user_data().get::<OutputId>().copied().expect("a backend output");
    if hdr
        && !harness.state.backend.devices[&id.node].surfaces[&id.crtc]
            .color
            .hdr_capable
    {
        eprintln!("skipped: the renderer cannot draw FP16");
        return None;
    }
    let before = presented(&harness, &output);
    pump_until(&mut harness, "the first frame", |harness| {
        presented(harness, &output) > before
            && (!hdr || format_of(harness, &output) == smithay::backend::allocator::Fourcc::Abgr16161616f)
    });
    Some((harness, output))
}

pub(crate) fn surface_of<'a>(harness: &'a Harness, output: &Output) -> &'a crate::backend::surface::SurfaceData {
    let id = output.user_data().get::<OutputId>().copied().expect("a backend output");
    &harness.state.backend.devices[&id.node].surfaces[&id.crtc]
}

pub(crate) fn presented(harness: &Harness, output: &Output) -> u64 {
    surface_of(harness, output)
        .sink
        .headless()
        .expect("a headless sink")
        .presented
}

pub(crate) fn format_of(harness: &Harness, output: &Output) -> smithay::backend::allocator::Fourcc {
    surface_of(harness, output)
        .sink
        .headless()
        .expect("a headless sink")
        .format
}

pub(crate) fn pump_until(harness: &mut Harness, what: &str, mut done: impl FnMut(&mut Harness) -> bool) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while !done(harness) {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        harness
            .event_loop
            .dispatch(Some(Duration::from_millis(5)), &mut harness.state)
            .expect("the event loop dispatches");
        harness.state.space.refresh();
        harness.state.refresh_focus();
        harness
            .state
            .display_handle
            .flush_clients()
            .expect("the clients are flushed");
    }
}

pub(crate) fn pump_for(harness: &mut Harness, time: Duration) {
    let until = Instant::now() + time;
    pump_until(harness, "time to pass", |_| Instant::now() >= until);
}

/// Waits for the frame the last change asks for, and for the ones after it to settle.
pub(crate) fn settle(harness: &mut Harness, output: &Output, app: &mut App) {
    // The client answers what the compositor asked of it (a focus change configures the window).
    app.sync(harness);
    let before = presented(harness, output);
    pump_until(harness, "a frame", |harness| presented(harness, output) > before);
    pump_for(harness, Duration::from_millis(60));
}

pub(crate) struct Dir(PathBuf);

impl Dir {
    fn new(name: &str) -> Dir {
        let dir = std::env::temp_dir().join(format!("sk-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::DirBuilder::new().mode(0o700).create(&dir).unwrap();
        Dir(dir)
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// A frame read back through the test socket: RGB in 0..=1 (8-bit sRGB or 16-bit PQ samples).
pub(crate) struct Image {
    pub(crate) width: usize,
    pub(crate) pixels: Vec<[f32; 3]>,
}

impl Image {
    pub(crate) fn at(&self, point: Point<i32, Logical>) -> [f32; 3] {
        self.pixels[point.y as usize * self.width + point.x as usize]
    }
}

pub(crate) struct TestSocket {
    stream: UnixStream,
    buffer: Vec<u8>,
    next_id: u64,
    dir: Dir,
}

impl TestSocket {
    pub(crate) fn connect(harness: &mut Harness, name: &str) -> TestSocket {
        let dir = Dir::new(name);
        let path = dir.0.join("test.sock");
        harness.state.start_test_socket(&path).expect("the test socket listens");
        let stream = UnixStream::connect(&path).expect("the test socket accepts");
        stream.set_nonblocking(true).unwrap();
        TestSocket {
            stream,
            buffer: Vec::new(),
            next_id: 1,
            dir,
        }
    }

    pub(crate) fn request(&mut self, harness: &mut Harness, mut request: Value) {
        let id = self.next_id;
        self.next_id += 1;
        request["id"] = json!(id);
        let mut line = request.to_string();
        line.push('\n');
        self.stream.write_all(line.as_bytes()).unwrap();
        let mut reply = None;
        pump_until(harness, "a test socket reply", |_| {
            let mut chunk = [0u8; 4096];
            loop {
                match self.stream.read(&mut chunk) {
                    Ok(0) => panic!("the test socket closed"),
                    Ok(n) => self.buffer.extend_from_slice(&chunk[..n]),
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => break,
                    Err(err) => panic!("reading the test socket: {err}"),
                }
            }
            while let Some(end) = self.buffer.iter().position(|byte| *byte == b'\n') {
                let line: Vec<u8> = self.buffer.drain(..=end).collect();
                let value: Value = serde_json::from_slice(&line).unwrap();
                if value["id"] == json!(id) {
                    reply = Some(value);
                }
            }
            reply.is_some()
        });
        let reply = reply.unwrap();
        assert!(reply.get("error").is_none(), "{request}: {reply}");
    }

    pub(crate) fn readback(&mut self, harness: &mut Harness) -> Image {
        let path = self.dir.0.join(format!("readback-{}.png", self.next_id));
        self.request(
            harness,
            json!({"verb": "readback", "output": "HEADLESS-1", "path": path}),
        );
        let bytes = std::fs::read(&path).unwrap();
        let mut reader = png::Decoder::new(std::io::Cursor::new(bytes)).read_info().unwrap();
        let sixteen = reader.info().bit_depth == png::BitDepth::Sixteen;
        let mut buf = vec![0; reader.output_buffer_size().unwrap()];
        let frame = reader.next_frame(&mut buf).unwrap();
        buf.truncate(frame.buffer_size());
        let pixels = if sixteen {
            buf.chunks_exact(6)
                .map(|px| {
                    let sample = |i: usize| f32::from(u16::from_be_bytes([px[i], px[i + 1]])) / 65535.0;
                    [sample(0), sample(2), sample(4)]
                })
                .collect()
        } else {
            buf.chunks_exact(3)
                .map(|px| [px[0], px[1], px[2]].map(|v| f32::from(v) / 255.0))
                .collect()
        };
        Image {
            width: frame.width as usize,
            pixels,
        }
    }
}

pub(crate) fn apply(harness: &mut Harness, rules: &str) {
    let config = parse(rules).unwrap_or_else(|err| panic!("the test config parses: {err}"));
    harness.state.effects_apply_config(&config);
}

/// A window of `pixel`, mapped at `at`, with the client's handle of it.
pub(crate) fn window(harness: &mut Harness, app: &mut App, pixel: [u8; 4], at: (i32, i32)) -> (Window, Toplevel) {
    window_sized(harness, app, pixel, at, (100, 80))
}

/// [`window`] with a client area of `size`.
pub(crate) fn window_sized(
    harness: &mut Harness,
    app: &mut App,
    pixel: [u8; 4],
    at: (i32, i32),
    size: (i32, i32),
) -> (Window, Toplevel) {
    let toplevel = app.window_filled(harness, size.0, size.1, pixel);
    let id = wayland_client::Proxy::id(&toplevel.surface).protocol_id();
    pump_until(harness, "the window to map", |harness| {
        harness
            .state
            .space
            .elements()
            .any(|window| window.wl_surface().is_some_and(|s| s.id().protocol_id() == id))
    });
    let window = harness
        .state
        .space
        .elements()
        .find(|window| window.wl_surface().is_some_and(|s| s.id().protocol_id() == id))
        .cloned()
        .unwrap();
    harness.state.space.map_element(window.clone(), at, false);
    harness.state.schedule_repaint_all();
    (window, toplevel)
}

/// A point of the client area of `window`, `(dx, dy)` from its corner.
pub(crate) fn inside(harness: &Harness, window: &Window, dx: i32, dy: i32) -> Point<i32, Logical> {
    harness.state.space.element_geometry(window).unwrap().loc + Point::from((dx, dy))
}

/// `channel` of `blended` is `opacity` of `over` and the rest of `under`, within `tolerance`.
pub(crate) fn assert_blend(blended: [f32; 3], over: [f32; 3], under: [f32; 3], opacity: f32, tolerance: f32, what: &str) {
    for channel in 0..3 {
        let model = opacity * over[channel] + (1.0 - opacity) * under[channel];
        assert!(
            (blended[channel] - model).abs() <= tolerance,
            "{what}: channel {channel} is {} where the blend model says {model} (over {over:?}, under {under:?})",
            blended[channel]
        );
    }
}

pub(crate) fn same(a: [f32; 3], b: [f32; 3], tolerance: f32, what: &str) {
    for channel in 0..3 {
        assert!(
            (a[channel] - b[channel]).abs() <= tolerance,
            "{what}: {a:?} is not {b:?}"
        );
    }
}

/// The alpha of the surface element that belongs to `window`'s toplevel in a list.
fn alpha_in(elements: &[SkarnRenderElement], window: &Window) -> f32 {
    let id = Id::from_wayland_resource(&*window.wl_surface().unwrap());
    elements
        .iter()
        .find(|element| *element.id() == id)
        .map(|element| element.alpha())
        .expect("the window is in the list")
}

fn blend_case(hdr: bool) {
    let Some((mut harness, output)) = world(hdr) else {
        return;
    };
    let tolerance = if hdr { 0.003 } else { 2.5 / 255.0 };
    let mut socket = TestSocket::connect(&mut harness, if hdr { "efx7-hdr" } else { "efx7-sdr" });
    let mut app = harness.connect();
    let (window, _toplevel) = window(&mut harness, &mut app, RED, (20, 40));
    settle(&mut harness, &output, &mut app);
    let probe = inside(&harness, &window, 50, 40);
    let backdrop = Point::from((300, 230));
    let plain = socket.readback(&mut harness);
    let (full, bg) = (plain.at(probe), plain.at(backdrop));
    assert!(full[0] > bg[0] + 0.2, "the window shows: {full:?} over {bg:?}");

    // A rule of 0.5: the window's colour at half strength over what is behind it.
    apply(&mut harness, "[[window_rule]]\nopacity = 0.5\n");
    settle(&mut harness, &output, &mut app);
    let half = socket.readback(&mut harness);
    assert_blend(half.at(probe), full, bg, 0.5, tolerance, "opacity 0.5");
    same(half.at(backdrop), bg, tolerance, "the backdrop is untouched");

    // The display's list and an output capture's carry the alpha; a window capture's does not,
    // and nothing translucent is offered for a plane.
    let id = output.user_data().get::<OutputId>().copied().unwrap();
    let state = &mut harness.state;
    let (Some(device), output_geometry) = (
        state.backend.devices.get_mut(&id.node),
        state.space.output_geometry(&output),
    ) else {
        panic!("the device");
    };
    let sdr = OutputColorState::SDR;
    let (list, _, _) = output_elements_at(
        &output,
        &state.space,
        &mut state.decorations,
        Vec::new(),
        &mut device.renderer,
        &sdr,
        Scale::from(1.0),
        None,
    );
    assert_eq!(alpha_in(&list, &window), 0.5, "an output capture shows the opacity");
    let element = list
        .iter()
        .find(|element| *element.id() == Id::from_wayland_resource(&*window.wl_surface().unwrap()))
        .unwrap();
    assert!(
        element.underlying_storage(&mut device.renderer).is_none(),
        "a translucent element is composited"
    );
    let raw = framed_window_elements(
        &window,
        &state.space,
        &mut state.decorations,
        output_geometry.unwrap(),
        &mut device.renderer,
        Scale::from(1.0),
        &sdr,
        &mut OutputContent::default(),
        EffectsMode::Raw,
    );
    assert_eq!(
        alpha_in(&raw, &window),
        1.0,
        "a window capture shows the client's pixels"
    );

    // The IPC's override wins over the rule; resetting it returns to the rule; no rule, no effect.
    assert!(harness.state.set_window_opacity(&window, Some(0.25)).unwrap());
    settle(&mut harness, &output, &mut app);
    let quarter = socket.readback(&mut harness);
    assert_blend(quarter.at(probe), full, bg, 0.25, tolerance, "override 0.25");
    apply(&mut harness, "");
    assert!(harness.state.set_window_opacity(&window, None).unwrap());
    settle(&mut harness, &output, &mut app);
    let back = socket.readback(&mut harness);
    same(back.at(probe), full, tolerance, "no rule, no override");
}

#[test]
fn a_window_under_a_rule_reads_back_the_blend_model_in_sdr() {
    blend_case(false);
}

#[test]
fn a_window_under_a_rule_reads_back_the_blend_model_in_pq() {
    blend_case(true);
}

#[test]
fn a_popup_of_a_translucent_window_stays_opaque() {
    let Some((mut harness, output)) = world(false) else {
        return;
    };
    let mut socket = TestSocket::connect(&mut harness, "efx7-popup");
    let mut app = harness.connect();
    let (window, toplevel) = window(&mut harness, &mut app, RED, (20, 40));
    apply(&mut harness, "[[window_rule]]\nopacity = 0.5\n");
    settle(&mut harness, &output, &mut app);
    let before = socket.readback(&mut harness);
    let lower = inside(&harness, &window, 50, 70);
    // The menu is centred on the window's corner: its quarter inside the window is 50 x 30.
    let upper = inside(&harness, &window, 25, 15);
    let bg = before.at(Point::from((300, 230)));
    assert_blend(
        before.at(upper),
        [1.0, 0.0, 0.0],
        bg,
        0.5,
        3.0 / 255.0,
        "the window before its menu",
    );

    // A green menu over the window's top left corner.
    let menu = app.menu(&mut harness, &toplevel);
    app.draw_menu(&mut harness, &menu, GREEN);
    settle(&mut harness, &output, &mut app);
    let shown = socket.readback(&mut harness);
    same(shown.at(upper), [0.0, 1.0, 0.0], 2.5 / 255.0, "the popup is opaque");
    assert_blend(
        shown.at(lower),
        [1.0, 0.0, 0.0],
        bg,
        0.5,
        3.0 / 255.0,
        "the window under it stays translucent",
    );
}

/// Two windows far apart; `rules` over them.
fn two_windows(rules: &str) -> Option<(Harness, Output, Window, Window, TestSocket, App)> {
    let (mut harness, output) = world(false)?;
    let socket = TestSocket::connect(&mut harness, "efx7-two");
    let mut app = harness.connect();
    let (a, _a) = window(&mut harness, &mut app, RED, (20, 40));
    let (b, _b) = window(&mut harness, &mut app, BLUE, (190, 40));
    std::mem::forget((_a, _b));
    apply(&mut harness, rules);
    settle(&mut harness, &output, &mut app);
    Some((harness, output, a, b, socket, app))
}

#[test]
fn the_inactive_variant_follows_the_focus() {
    let Some((mut harness, output, a, b, mut socket, _app)) = two_windows("[[window_rule]]\nopacity_inactive = 0.5\n")
    else {
        return;
    };
    let (pa, pb) = (inside(&harness, &a, 50, 40), inside(&harness, &b, 50, 40));
    let bg = socket.readback(&mut harness).at(Point::from((160, 230)));
    // `b` was mapped last and has the focus: `a` is the inactive one.
    assert!(
        super::view::window_alpha(&a, EffectsMode::Display) == 0.5
            && super::view::window_alpha(&b, EffectsMode::Display) == 1.0
    );
    let first = socket.readback(&mut harness);
    same(
        first.at(pb),
        [0.0, 0.0, 1.0],
        2.5 / 255.0,
        "the focused window is opaque",
    );
    assert_blend(
        first.at(pa),
        [1.0, 0.0, 0.0],
        bg,
        0.5,
        3.0 / 255.0,
        "the inactive window",
    );

    let before = presented(&harness, &output);
    harness
        .state
        .focus_window(&a, smithay::utils::SERIAL_COUNTER.next_serial());
    // A client answers the activation with a commit, which is what repaints; this one does not.
    harness.state.schedule_repaint_all();
    pump_until(&mut harness, "the frame of the focus change", |harness| {
        presented(harness, &output) > before
    });
    pump_for(&mut harness, Duration::from_millis(60));
    let second = socket.readback(&mut harness);
    same(
        second.at(pa),
        [1.0, 0.0, 0.0],
        2.5 / 255.0,
        "the window that got the focus is opaque",
    );
    assert_blend(
        second.at(pb),
        [0.0, 0.0, 1.0],
        bg,
        0.5,
        3.0 / 255.0,
        "the window that lost it",
    );
}

#[test]
fn a_change_of_opacity_damages_only_its_window() {
    let Some((mut harness, output, a, b, _socket, _app)) = two_windows("") else {
        return;
    };
    pump_for(&mut harness, Duration::from_millis(100));
    let frame = |harness: &Harness, window: &Window| {
        let (rect, _) =
            crate::backend::render_elements::decoration_frame(&harness.state.decorations, &harness.state.space, window)
                .expect("a framed window");
        rect
    };
    let (frame_a, frame_b) = (frame(&harness, &a), frame(&harness, &b));
    assert!(!frame_a.overlaps(frame_b));

    let primary = surface_of(&harness, &output).damage.primary_frames;
    assert!(harness.state.set_window_opacity(&a, Some(0.5)).unwrap());
    pump_until(&mut harness, "the frame of the change", |harness| {
        surface_of(harness, &output).damage.primary_frames > primary
    });
    let damage = &surface_of(&harness, &output).damage;
    assert!(damage.damage_px_last > 0, "the change is drawn");
    let inside_a = |rect: &crate::panel::stats::DamageRect| {
        frame_a.contains_rect(Rectangle::<i32, Logical>::new(
            (rect.x, rect.y).into(),
            (rect.width, rect.height).into(),
        ))
    };
    assert!(
        damage.last_rects.iter().all(inside_a),
        "only the window's own frame is damaged: {:?} outside {frame_a:?}",
        damage.last_rects
    );
}

#[test]
fn a_layer_surface_gets_its_rule_opacity_and_a_window_capture_none() {
    let Some((mut harness, output)) = world(false) else {
        return;
    };
    apply(&mut harness, "[[layer_rule]]\nnamespace = \"bar\"\nopacity = 0.4\n");
    let mut shell = Shell::connect(&mut harness);
    let bar = shell.layer_named(
        &mut harness,
        "bar",
        None,
        zwlr_layer_shell_v1::Layer::Top,
        zwlr_layer_surface_v1::Anchor::Top,
        (300, 30),
        zwlr_layer_surface_v1::KeyboardInteractivity::None,
    );
    let other = shell.layer_named(
        &mut harness,
        "other",
        None,
        zwlr_layer_shell_v1::Layer::Top,
        zwlr_layer_surface_v1::Anchor::Bottom,
        (300, 30),
        zwlr_layer_surface_v1::KeyboardInteractivity::None,
    );
    let id = output.user_data().get::<OutputId>().copied().unwrap();
    let state: &mut Skarn = &mut harness.state;
    let device = state.backend.devices.get_mut(&id.node).unwrap();
    let (list, _, _) = output_elements_at(
        &output,
        &state.space,
        &mut state.decorations,
        Vec::new(),
        &mut device.renderer,
        &OutputColorState::SDR,
        Scale::from(1.0),
        None,
    );
    let alpha = |surface: &wayland_client::protocol::wl_surface::WlSurface| {
        let map = smithay::desktop::layer_map_for_output(&output);
        let layer = map
            .layers()
            .find(|layer| layer.wl_surface().id().protocol_id() == wayland_client::Proxy::id(surface).protocol_id())
            .cloned()
            .expect("the layer surface");
        let id = Id::from_wayland_resource(layer.wl_surface());
        list.iter()
            .find(|element| *element.id() == id)
            .map(|element| element.alpha())
    };
    assert_eq!(alpha(&bar.surface), Some(0.4));
    assert_eq!(alpha(&other.surface), Some(1.0));
}

/// `[shadows] windows` ([`crate::shadows`]): no window casts a shadow by default; with it on, a
/// window Skarn decorates casts one around its frame, as the renderer's own model has it, cast
/// downwards (`drop`) or the same above and below (`even`), fading with the window and never
/// drawn under it; a capture of the window alone has none, and neither has a maximized window.
#[test]
fn a_window_casts_a_shadow_only_when_shadows_asks_for_one() {
    use crate::{
        backend::render_elements::decoration_frame,
        shadows::{ShadowKind, ShadowLook},
    };

    let Some((mut harness, output)) = world(false) else {
        return;
    };
    let tolerance = 2.5 / 255.0;
    let mut socket = TestSocket::connect(&mut harness, "shadows");
    let mut app = harness.connect();
    // A wide green window, and a small red one over its middle: the red one's shadow falls on
    // the green.
    let (under, _under) = window_sized(&mut harness, &mut app, GREEN, (20, 40), (280, 180));
    let (over, over_toplevel) = window_sized(&mut harness, &mut app, RED, (110, 90), (100, 60));
    // Both as clients that asked Skarn to decorate them: only those cast a shadow of Skarn's.
    for window in [&under, &over] {
        let toplevel = window.toplevel().expect("a Wayland window");
        crate::window::set_decorations(toplevel, crate::window::Decorations::Server);
    }
    harness.state.schedule_repaint_all();
    settle(&mut harness, &output, &mut app);
    let (frame, layout) =
        decoration_frame(&harness.state.decorations, &harness.state.space, &over).expect("the window has a frame");
    assert!(layout.titlebar_height > 0, "Skarn draws its titlebar");
    let middle = frame.loc.x + frame.size.w / 2;
    let below = Point::from((middle, frame.loc.y + frame.size.h + 3));
    let above = Point::from((middle, frame.loc.y - 4));
    let far = inside(&harness, &under, 8, 170);
    let probe = inside(&harness, &over, 50, 30);
    let green = |image: &Image, at: Point<i32, Logical>| image.at(at)[1];

    // The display's shadows, and whether a capture of the red window alone has one.
    let shadows = |harness: &mut Harness| -> (usize, usize) {
        let id = output.user_data().get::<OutputId>().copied().unwrap();
        let state = &mut harness.state;
        let geometry = state.space.output_geometry(&output).unwrap();
        let device = state.backend.devices.get_mut(&id.node).unwrap();
        let sdr = OutputColorState::SDR;
        let count = |list: &[SkarnRenderElement]| {
            list.iter()
                .filter(|element| matches!(element, SkarnRenderElement::Shadow(_)))
                .count()
        };
        let (list, _, _) = output_elements_at(
            &output,
            &state.space,
            &mut state.decorations,
            Vec::new(),
            &mut device.renderer,
            &sdr,
            Scale::from(1.0),
            None,
        );
        let raw = framed_window_elements(
            &over,
            &state.space,
            &mut state.decorations,
            geometry,
            &mut device.renderer,
            Scale::from(1.0),
            &sdr,
            &mut OutputContent::default(),
            EffectsMode::Raw,
        );
        (count(&list), count(&raw))
    };
    let look = |harness: &mut Harness, kind: ShadowKind| {
        let look = ShadowLook {
            kind,
            size: 20.0,
            opacity: 0.4,
        };
        harness.state.decorations.set_window_shadow(look);
        harness.state.schedule_repaint_all();
    };

    // Off, as it is by default: the green shows as it is all round the red window.
    assert_eq!(harness.state.decorations.window_shadow_look().kind, ShadowKind::Off);
    let plain = socket.readback(&mut harness);
    let lit = green(&plain, far);
    assert!(lit > 0.9, "the green window shows: {lit}");
    assert!((green(&plain, below) - lit).abs() <= tolerance && (green(&plain, above) - lit).abs() <= tolerance);
    let red = plain.at(probe);
    assert_eq!(shadows(&mut harness), (0, 0));

    // A drop shadow: darker under the frame than above it, as the renderer's model says, and
    // nothing of it far away or on the window itself.
    look(&mut harness, ShadowKind::Drop);
    settle(&mut harness, &output, &mut app);
    let drop = socket.readback(&mut harness);
    let model = |at: Point<i32, Logical>, offset: i32, opacity: f32| {
        let coverage = crate::render::shadow_coverage(
            (at.x as f32 + 0.5, at.y as f32 + 0.5),
            [
                frame.loc.x as f32,
                (frame.loc.y + offset) as f32,
                frame.size.w as f32,
                frame.size.h as f32,
            ],
            [layout.radius as f32; 4],
            20.0,
        );
        lit * (1.0 - opacity * coverage)
    };
    let (under_it, over_it) = (green(&drop, below), green(&drop, above));
    assert!((under_it - model(below, 7, 0.4)).abs() < 0.02, "below: {under_it} for {}", model(below, 7, 0.4));
    assert!((over_it - model(above, 7, 0.4)).abs() < 0.02, "above: {over_it} for {}", model(above, 7, 0.4));
    assert!(under_it < lit - 0.15 && under_it < over_it - 0.05, "cast downwards: {under_it} {over_it} {lit}");
    same(drop.at(probe), red, tolerance, "the window itself is not shaded");
    // Both decorated windows cast one on the display; the capture of a window has none.
    assert_eq!(shadows(&mut harness), (2, 0));
    // A window that draws its own titlebar draws its own shadow too: none from Skarn.
    crate::window::set_decorations(under.toplevel().unwrap(), crate::window::Decorations::ClientOnly);
    assert_eq!(shadows(&mut harness), (1, 0));
    crate::window::set_decorations(under.toplevel().unwrap(), crate::window::Decorations::Server);

    // An even shadow: as dark above the frame as below it.
    look(&mut harness, ShadowKind::Even);
    settle(&mut harness, &output, &mut app);
    let even = socket.readback(&mut harness);
    let (under_it, over_it) = (green(&even, below), green(&even, above));
    assert!((under_it - model(below, 0, 0.4)).abs() < 0.02 && (over_it - model(above, 0, 0.4)).abs() < 0.02);
    assert!((under_it - over_it).abs() < 0.03 && under_it < lit - 0.1, "{under_it} {over_it}");

    // A translucent window: its shadow fades with it, and none of it is under the window (the
    // green shows through the red at full strength).
    look(&mut harness, ShadowKind::Drop);
    assert!(harness.state.set_window_opacity(&over, Some(0.5)).unwrap());
    settle(&mut harness, &output, &mut app);
    let faded = socket.readback(&mut harness);
    assert!((green(&faded, below) - model(below, 7, 0.2)).abs() < 0.02, "{}", green(&faded, below));
    assert_blend(faded.at(probe), red, plain.at(far), 0.5, tolerance, "no shadow under the window");
    assert!(harness.state.set_window_opacity(&over, None).unwrap());

    // Maximized, it has nothing around it to cast one on: only the green window's is left.
    harness.state.maximize_window(&over);
    app.sync(&mut harness);
    over_toplevel.surface.commit();
    app.sync(&mut harness);
    settle(&mut harness, &output, &mut app);
    assert_eq!(shadows(&mut harness), (1, 0));
    harness.state.unmaximize_window(&over);
    app.sync(&mut harness);
    over_toplevel.surface.commit();
    app.sync(&mut harness);

    // Off again: as it was.
    look(&mut harness, ShadowKind::Off);
    settle(&mut harness, &output, &mut app);
    let off = socket.readback(&mut harness);
    assert!((green(&off, below) - lit).abs() <= tolerance);
    assert_eq!(shadows(&mut harness), (0, 0));
    std::mem::forget(_under);
}

/// Applying the config hands `[shadows] windows` to the decorations, and the panel's look to its
/// theme: a reload restyles both.
#[test]
fn applying_the_config_sets_both_shadow_looks() {
    use crate::shadows::{ShadowKind, ShadowLook};

    let Some(mut harness) = Harness::new() else {
        return;
    };
    harness.add_output("OUT-1", (1280, 720), (0, 0));
    let base = crate::config::Config::default();
    harness.state.apply_config(&base);
    assert_eq!(harness.state.decorations.window_shadow_look().kind, ShadowKind::Off);
    let config = parse(
        "[shadows]\nwindows = \"drop\"\nwindows_size = 30\nwindows_opacity = 0.5\npanel = \"even\"\npanel_size = 16\n",
    )
    .unwrap();
    harness.state.apply_config(&config);
    harness.state.apply_panel_config(&base, &config);
    harness.dispatch();
    assert_eq!(
        harness.state.decorations.window_shadow_look(),
        ShadowLook {
            kind: ShadowKind::Drop,
            size: 30.0,
            opacity: 0.5
        }
    );
    assert_eq!(
        harness.state.panel.theme.shadows,
        ShadowLook {
            kind: ShadowKind::Even,
            size: 16.0,
            opacity: 0.4
        }
    );
    // Back to the defaults.
    harness.state.apply_config(&base);
    harness.state.apply_panel_config(&config, &base);
    harness.dispatch();
    assert_eq!(harness.state.decorations.window_shadow_look().kind, ShadowKind::Off);
    assert_eq!(harness.state.panel.theme.shadows, ShadowLook::PANEL);
}
