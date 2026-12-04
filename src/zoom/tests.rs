//! Zoom: the arithmetic of the factor and of the shown part on its own, and zoomed outputs on a
//! whole headless compositor (the seat harness made headless): what a zoomed output's frames
//! hold, that the part follows the pointer, that an output at 100 % is drawn as before, and
//! that magnifying converts no colour of an HDR screen. The compositor tests need a render node
//! Skarn can render on; without one they print why and pass.

use std::time::{Duration, Instant};

use smithay::{
    backend::{
        allocator::Fourcc,
        renderer::{ExportMem, Texture},
    },
    utils::{Rectangle, Size},
};

use super::*;
use crate::{
    backend::headless::{headless_for_tests, HeadlessOutputSpec},
    config::{parse, Action},
    input::seat_tests::{Harness, Watchdog},
    ipc::actions::{ActionContext, ActionStart},
};

fn size(w: i32, h: i32) -> Size<i32, Physical> {
    (w, h).into()
}

#[test]
fn steps_in_and_out_undo_each_other_and_the_factor_stays_in_range() {
    assert_eq!(changed(1.0, ZoomChange::Set(200)), 2.0);
    assert_eq!(changed(3.0, ZoomChange::Set(100)), 1.0);
    assert_eq!(changed(1.0, ZoomChange::In(25)), 1.25);
    assert_eq!(changed(2.0, ZoomChange::In(100)), 4.0);
    assert_eq!(changed(4.0, ZoomChange::Out(100)), 2.0);
    // As many steps out as in end at exactly 100 %, whatever the steps' rounding.
    for percent in [1, 7, 10, 25, 33, 50, 100] {
        let mut factor = 1.0;
        for _ in 0..9 {
            factor = changed(factor, ZoomChange::In(percent));
        }
        assert!(factor > 1.0);
        for _ in 0..9 {
            factor = changed(factor, ZoomChange::Out(percent));
        }
        assert_eq!(factor, 1.0, "nine steps of {percent} % in and out");
    }
    // Never below 100 % and never above the most.
    assert_eq!(changed(1.0, ZoomChange::Out(50)), 1.0);
    assert_eq!(changed(1.1, ZoomChange::Out(100)), 1.0);
    assert_eq!(changed(30.0, ZoomChange::In(100)), MAX);
    assert_eq!(changed(1.0, ZoomChange::Set(ZoomChange::MAX)), MAX);
    assert_eq!(changed(f64::NAN, ZoomChange::In(10)), 1.0);
}

#[test]
fn the_shown_part_has_the_output_s_shape_and_follows_the_pointer_across_all_of_it() {
    let part = |factor, focus| view(size(3840, 2160), factor, focus);
    let rect = |x: f64, y: f64, w: f64, h: f64| Rectangle::<f64, Physical>::new((x, y).into(), (w, h).into());
    // At 100 %: all of it, wherever the pointer is.
    assert_eq!(part(1.0, (0.3, 0.9)), rect(0.0, 0.0, 3840.0, 2160.0));
    // Twice as large: a quarter of the picture, from the corner the pointer is in to the other.
    assert_eq!(part(2.0, (0.0, 0.0)), rect(0.0, 0.0, 1920.0, 1080.0));
    assert_eq!(part(2.0, (1.0, 1.0)), rect(1920.0, 1080.0, 1920.0, 1080.0));
    assert_eq!(part(2.0, (0.5, 0.5)), rect(960.0, 540.0, 1920.0, 1080.0));
    assert_eq!(part(4.0, (1.0, 0.0)), rect(2880.0, 0.0, 960.0, 540.0));
    // Always inside the picture, the pointer always inside the part, whatever is asked.
    for factor in [1.0, 1.25, 2.0, 3.7, 16.0, MAX, 1000.0, 0.5, f64::NAN, f64::INFINITY] {
        for focus in [(0.0, 0.0), (0.25, 0.75), (1.0, 1.0), (-3.0, 7.0), (f64::NAN, 0.5)] {
            let part = part(factor, focus);
            assert!(part.size.w > 0.0 && part.size.h > 0.0, "{factor} {focus:?}: {part:?}");
            assert!(
                part.loc.x >= 0.0 && part.loc.y >= 0.0 && part.loc.x + part.size.w <= 3840.0 + 1e-9 && part.loc.y + part.size.h <= 2160.0 + 1e-9,
                "{factor} {focus:?}: {part:?}"
            );
            assert!((part.size.w / part.size.h - 3840.0 / 2160.0).abs() < 1e-9, "{factor} {focus:?}: {part:?}");
            if focus.0.is_finite() && (0.0..=1.0).contains(&focus.0) && (0.0..=1.0).contains(&focus.1) {
                // The pointer's pixel (the last one at 1.0) is in the part.
                let pointer = (focus.0 * 3839.0, focus.1 * 2159.0);
                assert!(
                    pointer.0 >= part.loc.x - 1e-9 && pointer.0 <= part.loc.x + part.size.w + 1e-9,
                    "{factor} {focus:?}: {pointer:?} outside {part:?}"
                );
                assert!(pointer.1 >= part.loc.y - 1e-9 && pointer.1 <= part.loc.y + part.size.h + 1e-9);
            }
        }
    }
    // Nothing to show of nothing.
    assert_eq!(view(size(0, 0), 2.0, (0.5, 0.5)).size, (0.0, 0.0).into());
}

#[test]
fn the_pointer_s_place_is_a_fraction_of_the_output_it_is_on() {
    let geometry = Rectangle::<i32, Logical>::new((1920, 0).into(), (2560, 1440).into());
    assert_eq!(focus_in(geometry, (1920.0, 0.0).into()), Some((0.0, 0.0)));
    // The last pixel is as far as the pointer goes, and is the far edge.
    assert_eq!(focus_in(geometry, (4479.0, 1439.0).into()), Some((1.0, 1.0)));
    let (x, y) = focus_in(geometry, (3199.5, 719.5).into()).unwrap();
    assert!((x - 0.5).abs() < 1e-9 && (y - 0.5).abs() < 1e-9);
    // On another output: nothing.
    assert_eq!(focus_in(geometry, (100.0, 100.0).into()), None);
    assert_eq!(focus_in(geometry, (4480.0, 10.0).into()), None);
    assert_eq!(focus_in(Rectangle::default(), (0.0, 0.0).into()), None);
}

#[test]
fn a_finger_touches_what_the_zoomed_screen_shows_under_it() {
    let geometry = Rectangle::<i32, Logical>::new((1000, 0).into(), (800, 600).into());
    let zoom = |factor, focus| Zoom { factor, focus };
    let at = |zoom, x: f64, y: f64| unmap(geometry, zoom, (x, y).into());
    // The top-left quarter shown twice as large: the middle of the screen is its far corner.
    assert_eq!(at(zoom(2.0, (0.0, 0.0)), 1000.0, 0.0), (1000.0, 0.0).into());
    assert_eq!(at(zoom(2.0, (0.0, 0.0)), 1400.0, 300.0), (1200.0, 150.0).into());
    assert_eq!(at(zoom(2.0, (0.0, 0.0)), 1800.0, 600.0), (1400.0, 300.0).into());
    // The bottom-right quarter.
    assert_eq!(at(zoom(2.0, (1.0, 1.0)), 1000.0, 0.0), (1400.0, 300.0).into());
    assert_eq!(at(zoom(2.0, (1.0, 1.0)), 1800.0, 600.0), (1800.0, 600.0).into());
    // It is the shown part, laid over the screen: every point of the screen is the point of
    // `view` that is drawn there.
    for (factor, focus) in [(1.5, (0.2, 0.9)), (4.0, (0.5, 0.5)), (MAX, (1.0, 0.0))] {
        let part = view(size(800, 600), factor, focus);
        for (sx, sy) in [(0.0, 0.0), (800.0, 600.0), (123.0, 456.0)] {
            let touched = at(zoom(factor, focus), 1000.0 + sx, sy);
            let drawn = (1000.0 + part.loc.x + sx / 800.0 * part.size.w, part.loc.y + sy / 600.0 * part.size.h);
            assert!(
                (touched.x - drawn.0).abs() < 1e-9 && (touched.y - drawn.1).abs() < 1e-9,
                "{factor} {focus:?} at {sx},{sy}: {touched:?} is not {drawn:?}"
            );
        }
    }
}

// --- A whole compositor --------------------------------------------------------------------------

/// A headless compositor without a panel.
fn compositor(config: &str) -> Option<Harness> {
    let mut harness = Harness::new()?;
    if let Err(why) = headless_for_tests(&mut harness.state) {
        eprintln!("skipped: {why}");
        return None;
    }
    harness.state.config = parse(&format!("[general]\npanel = false\n{config}")).unwrap();
    Some(harness)
}

/// Plugs a monitor in (`NAME=WxH@HZ[,hdr]`).
fn plug(harness: &mut Harness, spec: &str) {
    let spec = HeadlessOutputSpec::parse(spec).unwrap();
    harness.state.add_headless_output(&spec).expect("the output is added");
}

/// A few turns of the event loop: the frames that are due are drawn and shown.
fn settle(harness: &mut Harness) {
    let until = Instant::now() + Duration::from_millis(120);
    while Instant::now() < until {
        harness
            .event_loop
            .dispatch(Some(Duration::from_millis(5)), &mut harness.state)
            .expect("the event loop dispatches");
        harness.state.space.refresh();
        harness.state.display_handle.flush_clients().expect("the clients are flushed");
    }
}

/// Runs the `zoom` action the JSON `arguments` spell.
fn zoom(harness: &mut Harness, arguments: serde_json::Value) -> Result<Option<String>, String> {
    let action: Action = serde_json::from_value(serde_json::json!({ "zoom": arguments })).unwrap();
    match harness.state.run_action(&action, &ActionContext::bind()) {
        ActionStart::Done(Ok(reply)) => Ok(reply.output),
        ActionStart::Done(Err(err)) => Err(err.message),
        _ => panic!("zoom did not finish at once"),
    }
}

/// Puts the pointer at `x`, `y` of the layout.
fn point(harness: &mut Harness, x: f64, y: f64) {
    harness.state.warp_pointer((x, y).into());
    harness.state.schedule_repaint_all();
}

/// A frame as an output shows it: width, height, format and bytes.
type Frame = (i32, i32, Fourcc, Vec<u8>);

/// What the output `name` shows: its framebuffer.
fn shown(harness: &mut Harness, name: &str) -> Frame {
    let device = harness
        .state
        .backend
        .devices
        .values_mut()
        .find(|device| device.surfaces.values().any(|surface| surface.output.name() == name))
        .unwrap_or_else(|| panic!("{name} is on"));
    let sink = device
        .surfaces
        .values()
        .find(|surface| surface.output.name() == name)
        .and_then(|surface| surface.sink.headless())
        .expect("a headless output");
    let (target, format) = (sink.target.clone(), sink.format);
    let size = target.size();
    let mapping = device
        .renderer
        .copy_texture(&target, Rectangle::from_size(size), format)
        .expect("a readback");
    let bytes = device.renderer.map_texture(&mapping).expect("mapped").to_vec();
    (size.w, size.h, format, bytes)
}

/// The bytes of the pixel at (`x`, `y`) of a frame: four of an 8-bit one, eight of an FP16 one.
fn texel(frame: &Frame, x: i32, y: i32) -> &[u8] {
    let (width, _, format, bytes) = frame;
    let each = match format {
        Fourcc::Abgr16161616f => 8,
        _ => 4,
    };
    let at = ((y * width + x) as usize) * each;
    &bytes[at..at + each]
}

/// Whether the pixel at (`x`, `y`) of a frame and the eight around it are the same: a flat
/// place, where a magnified pixel is the pixel itself however it is interpolated.
fn flat(frame: &Frame, x: i32, y: i32) -> bool {
    let (width, height, ..) = *frame;
    if x < 1 || y < 1 || x + 1 >= width || y + 1 >= height {
        return false;
    }
    let middle = texel(frame, x, y);
    (-1..=1).all(|dy| (-1..=1).all(|dx| texel(frame, x + dx, y + dy) == middle))
}

/// Checks that `zoomed` is `picture` with the part from (`left`, `top`) shown `factor` times as
/// large: every pixel of the screen whose place in the picture is flat is that place's pixel,
/// byte for byte. Returns how many pixels were compared.
fn assert_magnified(zoomed: &Frame, picture: &Frame, factor: i32, left: i32, top: i32) -> usize {
    assert_eq!((zoomed.0, zoomed.1, zoomed.2), (picture.0, picture.1, picture.2));
    let mut compared = 0;
    for y in 0..zoomed.1 {
        for x in 0..zoomed.0 {
            let (px, py) = (left + x / factor, top + y / factor);
            if flat(picture, px, py) {
                assert_eq!(texel(zoomed, x, y), texel(picture, px, py), "the screen at {x},{y} is not the picture at {px},{py}");
                compared += 1;
            }
        }
    }
    compared
}

const RED: [u8; 4] = [0, 0, 255, 255];

#[test]
fn a_zoomed_output_shows_a_part_of_itself_that_follows_the_pointer() {
    let _watchdog = Watchdog::new("a_zoomed_output_shows_a_part_of_itself_that_follows_the_pointer");
    let Some(mut harness) = compositor("") else {
        return;
    };
    plug(&mut harness, "DP-1=320x240@60");
    let mut app = harness.connect();
    app.window_filled(&mut harness, 100, 80, RED);
    point(&mut harness, 0.0, 0.0);
    settle(&mut harness);
    let corner = shown(&mut harness, "DP-1");
    point(&mut harness, 319.0, 239.0);
    settle(&mut harness);
    let far = shown(&mut harness, "DP-1");
    assert!(corner.3 != far.3, "the pointer is drawn where it is");

    // Twice as large, the pointer in the far corner: the bottom-right quarter of what the
    // output showed, pointer included.
    assert_eq!(zoom(&mut harness, serde_json::json!("200")), Ok(Some("DP-1".into())));
    assert_eq!(harness.state.zoom.factor("DP-1"), 2.0);
    settle(&mut harness);
    let zoomed = shown(&mut harness, "DP-1");
    let compared = assert_magnified(&zoomed, &far, 2, 160, 120);
    assert!(compared > 320 * 240 / 2, "only {compared} pixels were flat enough to compare");

    // The part follows the pointer to the other corner.
    point(&mut harness, 0.0, 0.0);
    settle(&mut harness);
    let zoomed = shown(&mut harness, "DP-1");
    let compared = assert_magnified(&zoomed, &corner, 2, 0, 0);
    assert!(compared > 320 * 240 / 2, "only {compared} pixels were flat enough to compare");

    // Nothing is drawn while nothing changes.
    let frames = |harness: &Harness| {
        harness
            .state
            .backend
            .devices
            .values()
            .flat_map(|device| device.surfaces.values())
            .find_map(|surface| surface.sink.headless().map(|sink| sink.presented))
            .unwrap()
    };
    let before = frames(&harness);
    settle(&mut harness);
    assert_eq!(frames(&harness), before, "an idle zoomed output draws nothing");

    // A step out of a step in, and 100 %: as it was, byte for byte.
    assert!(zoom(&mut harness, serde_json::json!("+50")).is_ok());
    assert_eq!(harness.state.zoom.factor("DP-1"), 3.0);
    assert!(zoom(&mut harness, serde_json::json!("-50")).is_ok());
    assert_eq!(harness.state.zoom.factor("DP-1"), 2.0);
    assert!(zoom(&mut harness, serde_json::json!({ "change": "100", "output": "DP-1" })).is_ok());
    assert_eq!(harness.state.zoom.of("DP-1"), None);
    settle(&mut harness);
    assert!(shown(&mut harness, "DP-1").3 == corner.3, "at 100 % the output is drawn as it was");

    // An output that is not there.
    assert!(zoom(&mut harness, serde_json::json!({ "change": "200", "output": "DP-9" })).is_err());
}

#[test]
fn the_part_stays_where_it_is_while_the_pointer_is_on_another_output() {
    let _watchdog = Watchdog::new("the_part_stays_where_it_is_while_the_pointer_is_on_another_output");
    let Some(mut harness) = compositor("[outputs.\"DP-2\"]\nposition = [320, 0]\n") else {
        return;
    };
    plug(&mut harness, "DP-1=320x240@60");
    plug(&mut harness, "DP-2=320x240@60");
    point(&mut harness, 319.0, 100.0);
    settle(&mut harness);
    // The output the pointer is on is the one that is zoomed.
    assert_eq!(zoom(&mut harness, serde_json::json!("+100")), Ok(Some("DP-1".into())));
    settle(&mut harness);
    let on_it = harness.state.zoom.of("DP-1").expect("zoomed");
    assert_eq!(on_it.factor, 2.0);
    assert_eq!(on_it.focus.0, 1.0);
    // Over to the other output: DP-1 keeps its part, DP-2 is not zoomed.
    point(&mut harness, 500.0, 200.0);
    settle(&mut harness);
    assert_eq!(harness.state.zoom.of("DP-1"), Some(on_it));
    assert_eq!(harness.state.zoom.of("DP-2"), None);
    // The IPC tells how each output is shown.
    let outputs = harness.state.ipc_outputs();
    let told: Vec<(String, f64)> = outputs.iter().map(|output| (output.name.clone(), output.zoom)).collect();
    assert_eq!(told, [("DP-1".to_owned(), 2.0), ("DP-2".to_owned(), 1.0)]);
    // A monitor that is unplugged keeps its zoom for when it is back.
    harness.state.remove_headless_output("DP-1").unwrap();
    settle(&mut harness);
    assert_eq!(harness.state.zoom.factor("DP-1"), 2.0);
}

/// Magnifying converts no colour: on an HDR screen every shown pixel of a flat place is the
/// frame's own value, byte for byte of its half floats, and at 100 % the frame is what it was.
#[test]
fn zoom_converts_no_colour_of_an_hdr_screen() {
    let _watchdog = Watchdog::new("zoom_converts_no_colour_of_an_hdr_screen");
    let Some(mut harness) = compositor("[outputs.\"DP-1\"]\nhdr = \"on\"\n") else {
        return;
    };
    plug(&mut harness, "DP-1=320x240@60,hdr");
    let mut app = harness.connect();
    app.window_filled(&mut harness, 100, 80, RED);
    point(&mut harness, 0.0, 0.0);
    settle(&mut harness);
    let is_hdr = harness
        .state
        .backend
        .devices
        .values()
        .flat_map(|device| device.surfaces.values())
        .any(|surface| surface.color.state.is_hdr());
    if !is_hdr {
        eprintln!("skipped: the renderer cannot draw an HDR target here");
        return;
    }
    let before = shown(&mut harness, "DP-1");
    assert_eq!(before.2, Fourcc::Abgr16161616f);

    assert!(zoom(&mut harness, serde_json::json!("400")).is_ok());
    settle(&mut harness);
    let zoomed = shown(&mut harness, "DP-1");
    let compared = assert_magnified(&zoomed, &before, 4, 0, 0);
    assert!(compared > 320 * 240 / 2, "only {compared} pixels were flat enough to compare");

    assert!(zoom(&mut harness, serde_json::json!("100")).is_ok());
    settle(&mut harness);
    assert!(shown(&mut harness, "DP-1").3 == before.3, "the HDR screen's frame changed when the zoom ended");
}

/// An output that mirrors a zoomed one shows what it shows.
#[test]
fn a_mirror_shows_the_part_the_zoomed_output_shows() {
    let _watchdog = Watchdog::new("a_mirror_shows_the_part_the_zoomed_output_shows");
    let Some(mut harness) = compositor("[outputs.\"HDMI-A-1\"]\nmirror = \"DP-1\"\n") else {
        return;
    };
    plug(&mut harness, "DP-1=320x240@60");
    plug(&mut harness, "HDMI-A-1=320x240@60");
    let mut app = harness.connect();
    app.window_filled(&mut harness, 100, 80, RED);
    point(&mut harness, 319.0, 239.0);
    settle(&mut harness);
    assert_eq!(harness.state.mirror_of("HDMI-A-1").as_deref(), Some("DP-1"));
    let picture = shown(&mut harness, "DP-1");
    assert!(shown(&mut harness, "HDMI-A-1").3 == picture.3);

    assert_eq!(zoom(&mut harness, serde_json::json!("200")), Ok(Some("DP-1".into())));
    settle(&mut harness);
    let mirror = shown(&mut harness, "HDMI-A-1");
    let compared = assert_magnified(&mirror, &picture, 2, 160, 120);
    assert!(compared > 320 * 240 / 2, "only {compared} pixels were flat enough to compare");
    // And follows it.
    point(&mut harness, 0.0, 0.0);
    settle(&mut harness);
    let moved = shown(&mut harness, "HDMI-A-1");
    assert!(moved.3 != mirror.3, "the mirror shows the part the pointer moved to");
    assert!(zoom(&mut harness, serde_json::json!("100")).is_ok());
    settle(&mut harness);
    assert!(shown(&mut harness, "HDMI-A-1").3 == shown(&mut harness, "DP-1").3);
}
