//! `[general] linear_blending` on headless outputs: what is translucent is blended in linear
//! light when it is asked for, what is opaque is shown as it was, the brightness goes with it,
//! and a frame with real HDR content in it, or under a fullscreen window, is composed exactly as
//! without the key.

use smithay::{backend::allocator::Fourcc, desktop::Window, utils::Rectangle, wayland::seat::WaylandFocus};

use crate::{
    backend::testctl::f16_to_f32,
    color::{
        icc::tests::{colour, compositor, configure, count, plug, settle, shown, Frame},
        protocol::with_surface_state,
        ImageDescription, OutputColorState,
    },
    config::Action,
    input::seat_tests::{Harness, Watchdog},
    ipc::actions::{ActionContext, ActionStart},
    render::blur::{from_working, to_working},
    screenshot::{
        hdr_tests::{save, scratch, Picture},
        request::ScreenshotTarget,
    },
};

/// White at half opacity, premultiplied (`wl_shm` ARGB8888: B, G, R, A).
const VEIL: [u8; 4] = [128, 128, 128, 128];
/// How opaque [`VEIL`] is.
const ALPHA: f32 = 128.0 / 255.0;
/// An opaque colour (B, G, R, A).
const PAINT: [u8; 4] = [37, 150, 201, 255];

/// The window whose buffer is `width` wide.
fn window(harness: &Harness, width: i32) -> Window {
    harness
        .state
        .space
        .elements()
        .find(|window| window.geometry().size.w == width)
        .unwrap_or_else(|| panic!("no window {width} wide"))
        .clone()
}

/// The middle of the window whose buffer is `width` wide, in the output's pixels (scale 1).
fn middle(harness: &Harness, width: i32) -> (i32, i32) {
    let window = window(harness, width);
    let area = harness.state.space.element_geometry(&window).expect("mapped");
    (area.loc.x + area.size.w / 2, area.loc.y + area.size.h / 2)
}

/// A point of the screen no window is at or near.
fn beside(harness: &Harness, frame: &Frame) -> (i32, i32) {
    let windows: Vec<Rectangle<i32, smithay::utils::Logical>> = harness
        .state
        .space
        .elements()
        .filter_map(|window| harness.state.space.element_geometry(window))
        .collect();
    [(4, frame.1 - 4), (frame.0 - 4, 4), (4, 4)]
        .into_iter()
        .find(|&(x, y)| {
            windows.iter().all(|area| {
                let far = |at: i32, from: i32, size: i32| at < from - 60 || at > from + size + 60;
                far(x, area.loc.x, area.size.w) || far(y, area.loc.y, area.size.h)
            })
        })
        .expect("a corner of the screen is free")
}

/// The red, green and blue of an 8-bit frame at (`x`, `y`).
fn rgb(frame: &Frame, (x, y): (i32, i32)) -> [u8; 3] {
    let (width, _, format, bytes) = frame;
    let at = ((y * width + x) * 4) as usize;
    match format {
        Fourcc::Argb8888 | Fourcc::Xrgb8888 => [bytes[at + 2], bytes[at + 1], bytes[at]],
        Fourcc::Abgr8888 | Fourcc::Xbgr8888 => [bytes[at], bytes[at + 1], bytes[at + 2]],
        other => panic!("not an 8-bit target: {other:?}"),
    }
}

/// The half floats (red, green, blue) of an FP16 frame at (`x`, `y`).
fn halves(frame: &Frame, (x, y): (i32, i32)) -> [u16; 3] {
    let (width, _, format, bytes) = frame;
    assert_eq!(*format, Fourcc::Abgr16161616f);
    let at = ((y * width + x) * 8) as usize;
    [0, 1, 2].map(|channel| u16::from_le_bytes([bytes[at + channel * 2], bytes[at + channel * 2 + 1]]))
}

/// The signal (red, green, blue) of an FP16 frame at (`x`, `y`).
fn signal(frame: &Frame, at: (i32, i32)) -> [f32; 3] {
    halves(frame, at).map(f16_to_f32)
}

/// [`VEIL`] over `behind` (straight sRGB) blended in linear light, as `state`'s framebuffer has
/// it, `brightness` times as bright.
fn veiled(state: &OutputColorState, behind: [f32; 3], brightness: f32) -> [f32; 3] {
    let srgb = ImageDescription::SDR_SRGB;
    let veil = to_working(state, &srgb, [1.0; 3]);
    let behind = to_working(state, &srgb, behind);
    let light = [0, 1, 2].map(|channel| (veil[channel] * ALPHA + behind[channel] * (1.0 - ALPHA)) * brightness);
    from_working(state, light)
}

/// Switches `[general] linear_blending` and draws the frame that follows.
fn blend(harness: &mut Harness, linear: bool) {
    harness.state.config.general.linear_blending = linear;
    settle(harness);
    settle(harness);
}

/// A compositor with one screen (`spec`, 640 × 480), the veil and the paint as two windows apart
/// from each other, and the pointer in a corner; `None` where the device cannot draw.
fn desk(config: &str, spec: &str) -> Option<Harness> {
    let mut harness = compositor(config)?;
    plug(&mut harness, spec);
    let mut app = harness.connect();
    app.window_filled(&mut harness, 100, 80, VEIL);
    app.window_filled(&mut harness, 60, 40, PAINT);
    for (width, at) in [(100, (80, 80)), (60, (420, 300))] {
        let window = window(&harness, width);
        harness.state.space.map_element(window, at, false);
    }
    harness.state.warp_pointer((639.0, 479.0).into());
    settle(&mut harness);
    settle(&mut harness);
    // The client lives as long as the compositor it talks to.
    std::mem::forget(app);
    Some(harness)
}

#[test]
fn what_is_translucent_is_blended_in_linear_light_when_it_is_asked_for() {
    let _watchdog = Watchdog::new("what_is_translucent_is_blended_in_linear_light_when_it_is_asked_for");
    let Some(mut harness) = desk("", "DP-1=640x480@60") else {
        return;
    };
    let (state, _) = colour(&harness, "DP-1");
    let (veil, paint) = (middle(&harness, 100), middle(&harness, 60));

    // As it always was: blended in the framebuffer's encoding, half of the code values.
    let encoded = shown(&mut harness, "DP-1");
    let free = beside(&harness, &encoded);
    let behind = rgb(&encoded, free);
    let was = rgb(&encoded, veil);
    for channel in 0..3 {
        let expected = 128.0 + f32::from(behind[channel]) * (1.0 - ALPHA);
        assert!((f32::from(was[channel]) - expected).abs() <= 1.0, "{was:?} over {behind:?}");
    }
    assert_eq!(rgb(&encoded, paint), [PAINT[2], PAINT[1], PAINT[0]]);

    // Asked for: half of the light. What is opaque is the same bytes.
    blend(&mut harness, true);
    let linear = shown(&mut harness, "DP-1");
    let now = rgb(&linear, veil);
    let expected = veiled(&state, behind.map(|code| f32::from(code) / 255.0), 1.0);
    for channel in 0..3 {
        assert!((f32::from(now[channel]) - expected[channel] * 255.0).abs() <= 1.0, "{now:?}, not {expected:?}");
        assert!(now[channel] > was[channel] + 30, "{now:?} is no lighter than {was:?}");
    }
    assert_eq!(rgb(&linear, free), behind, "the background changed");
    assert_eq!(rgb(&linear, paint), [PAINT[2], PAINT[1], PAINT[0]], "an opaque window changed");

    // The screen's brightness is one multiplication of that light more.
    configure(&mut harness, serde_json::json!({ "output": "DP-1", "brightness": 0.5 })).unwrap();
    settle(&mut harness);
    settle(&mut harness);
    let dimmed = shown(&mut harness, "DP-1");
    let half = rgb(&dimmed, veil);
    let expected = veiled(&state, behind.map(|code| f32::from(code) / 255.0), 0.5);
    for channel in 0..3 {
        assert!((f32::from(half[channel]) - expected[channel] * 255.0).abs() <= 1.0, "{half:?}, not {expected:?}");
    }
    configure(&mut harness, serde_json::json!({ "output": "DP-1", "brightness": 1.0 })).unwrap();
    settle(&mut harness);
    settle(&mut harness);
    assert!(shown(&mut harness, "DP-1").3 == linear.3, "the frame is not what it was before the brightness");

    // A screenshot of that screen is blended as the screen is, and what is opaque is as it is.
    let file = scratch("linear").join("screen.png");
    save(&mut harness, ScreenshotTarget::Output("DP-1".into()), &file);
    let picture = Picture::read(&file);
    assert_eq!((picture.width, picture.height, picture.bits), (640, 480, 8));
    for (at, shown) in [(veil, now), (free, behind), (paint, [PAINT[2], PAINT[1], PAINT[0]])] {
        let saved = picture.pixel(at.0, at.1);
        for channel in 0..3 {
            assert!(saved[channel].abs_diff(u16::from(shown[channel])) <= 1, "{saved:?} is saved where the screen shows {shown:?}");
        }
    }

    // And no longer asked for: the frame it was at first, and a screenshot as it always was.
    blend(&mut harness, false);
    let file = scratch("encoded").join("screen.png");
    save(&mut harness, ScreenshotTarget::Output("DP-1".into()), &file);
    let saved = Picture::read(&file);
    let saved = saved.pixel(veil.0, veil.1);
    for channel in 0..3 {
        assert!(saved[channel].abs_diff(u16::from(was[channel])) <= 1, "{saved:?} is saved where the screen shows {was:?}");
    }
    assert!(shown(&mut harness, "DP-1").3 == encoded.3, "the frame is not what it was without the key");
}

/// The rule for HDR: a frame that shows real HDR content is composed exactly as without the key,
/// so that content is the same bytes. Without such content the HDR screen blends in linear light
/// like any other.
#[test]
fn a_frame_with_real_hdr_content_is_the_same_bytes_whatever_the_blending() {
    let _watchdog = Watchdog::new("a_frame_with_real_hdr_content_is_the_same_bytes_whatever_the_blending");
    let Some(mut harness) = desk("[outputs.\"DP-1\"]\nhdr = \"on\"\n", "DP-1=640x480@60,hdr") else {
        return;
    };
    let (state, _) = colour(&harness, "DP-1");
    if !state.is_hdr() {
        eprintln!("skipped: the renderer cannot draw an HDR target here");
        return;
    }
    let (veil, paint) = (middle(&harness, 100), middle(&harness, 60));
    let srgb = ImageDescription::SDR_SRGB;
    let white = from_working(&state, to_working(&state, &srgb, [1.0; 3]));

    // SDR content only. Without the key the veil is blended as PQ signal.
    let encoded = shown(&mut harness, "DP-1");
    let free = beside(&harness, &encoded);
    let behind = signal(&encoded, free);
    let was = signal(&encoded, veil);
    for channel in 0..3 {
        let expected = white[channel] * ALPHA + behind[channel] * (1.0 - ALPHA);
        assert!((was[channel] - expected).abs() < 2e-3, "{was:?}, not {expected}");
    }
    // With it, in light: half of white's and half of the background's, far above that signal.
    blend(&mut harness, true);
    let linear = shown(&mut harness, "DP-1");
    let now = signal(&linear, veil);
    let background = crate::backend::render_elements::CLEAR_COLOR;
    let expected = veiled(&state, [background.r(), background.g(), background.b()], 1.0);
    for channel in 0..3 {
        assert!((now[channel] - expected[channel]).abs() < 2e-3, "{now:?}, not {expected:?}");
        assert!(now[channel] > was[channel] + 0.1, "{now:?} is no lighter than {was:?}");
    }
    // What is opaque went through linear light and back: the same half floats, or their
    // neighbours.
    for at in [paint, free] {
        for (now, was) in halves(&linear, at).into_iter().zip(halves(&encoded, at)) {
            assert!(now.abs_diff(was) <= 1, "an opaque pixel moved from {was:#06x} to {now:#06x}");
        }
    }

    // The paint is HDR content now: PQ with BT.2020 primaries, as its client says.
    let surface = window(&harness, 60).wl_surface().expect("a Wayland window").into_owned();
    with_surface_state(&surface, |state| state.current = Some(ImageDescription::HDR_PQ_BT2020));
    blend(&mut harness, true);
    let asked = shown(&mut harness, "DP-1");
    blend(&mut harness, false);
    let not_asked = shown(&mut harness, "DP-1");
    assert!(asked.3 == not_asked.3, "a frame with HDR content in it changed with the blending");
    // Its samples are the client's own, to a step of the half floats that hold them (a 1024th
    // of the value at most), and the veil beside it is blended as it is without the key.
    let content = signal(&asked, paint);
    for (shown, sent) in content.into_iter().zip([PAINT[2], PAINT[1], PAINT[0]]) {
        let sent = f32::from(sent) / 255.0;
        assert!((shown - sent).abs() <= sent / 1024.0, "{content:?} is not what the client sent");
    }
    assert_eq!(halves(&asked, veil), halves(&encoded, veil));

    // The content leaves: linear light again, the frame it was.
    with_surface_state(&surface, |state| state.current = None);
    blend(&mut harness, true);
    assert!(shown(&mut harness, "DP-1").3 == linear.3, "the frame is not what it was before the HDR content");
}

/// A fullscreen window's frame is not composed apart, so that it can be scanned out directly:
/// it is the same bytes with the key and without.
#[test]
fn a_fullscreen_window_s_frame_is_not_blended_apart() {
    let _watchdog = Watchdog::new("a_fullscreen_window_s_frame_is_not_blended_apart");
    let Some(mut harness) = compositor("") else {
        return;
    };
    plug(&mut harness, "DP-1=640x480@60");
    let mut app = harness.connect();
    app.window_filled(&mut harness, 100, 80, VEIL);
    harness.state.warp_pointer((639.0, 479.0).into());
    settle(&mut harness);
    let action: Action = serde_json::from_value(serde_json::json!("toggle-fullscreen")).unwrap();
    assert!(matches!(harness.state.run_action(&action, &ActionContext::bind()), ActionStart::Done(Ok(_))));
    settle(&mut harness);
    settle(&mut harness);

    let encoded = shown(&mut harness, "DP-1");
    // The veil over the black a fullscreen window has behind it: half of the code values.
    assert!(count(&encoded, [128, 128, 128], 0) >= 100 * 80 / 2, "the fullscreen window is not shown");
    blend(&mut harness, true);
    let asked = shown(&mut harness, "DP-1");
    assert!(asked.3 == encoded.3, "a fullscreen window's frame changed with the blending");
}
