//! Outputs of a GPU other than the one Skarn composes on ([`super::transfer`]), on a headless
//! compositor where a second renderer on the same render node stands in for the second GPU
//! (`gpu2`: its frames cross in a dma-buf; `gpu2-copy`: through memory). What such an output
//! shows is, to the bit, what an output of the composing GPU shows of the same desk: in SDR and
//! in HDR with real HDR content on it, turned and scaled, dimmed, as a mirror and as a mirror's
//! source, after it was off, and in a screenshot. Only what changed crosses.
//!
//! The tests need a render node Skarn can render on; without one they print why and pass.

use smithay::{
    backend::allocator::Fourcc,
    desktop::Window,
    output::Output,
    wayland::seat::WaylandFocus,
};

use super::{device::Naming, sink::RemoteSink, transfer::Crossing};
use crate::{
    color::{
        icc::tests::{colour, compositor, configure, count, plug, settle, shown, Frame},
        protocol::with_surface_state,
        ImageDescription,
    },
    input::seat_tests::{Harness, Watchdog},
    power::{OutputPower, PowerCause},
    screenshot::{
        hdr_tests::{save, scratch, Picture},
        request::ScreenshotTarget,
    },
};

/// White at half opacity, premultiplied (`wl_shm` ARGB8888: B, G, R, A).
const VEIL: [u8; 4] = [128, 128, 128, 128];
/// An opaque colour (B, G, R, A).
const PAINT: [u8; 4] = [37, 150, 201, 255];
/// [`PAINT`] as red, green and blue.
const PAINT_RGB: [u8; 3] = [PAINT[2], PAINT[1], PAINT[0]];
/// What [`VEIL`] over the background is, as red, green and blue.
const VEILED: [u8; 3] = [140, 140, 143];
/// The pixels of the opaque window (60 × 40) a frame that shows it has at least: all of it but
/// its rounded corners.
const SHOWN: usize = 60 * 40 - 200;

/// The ways a frame crosses to a second GPU, as output flags, with what each is.
const WAYS: [(&str, Crossing); 2] = [("gpu2", Crossing::DmaBuf), ("gpu2-copy", Crossing::Memory)];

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

/// The same desk on the screens `specs` every time: a translucent window and an opaque one,
/// apart from each other on the first screen, and the pointer over the background beside them.
/// `None` where the device cannot draw.
fn desk(config: &str, specs: &[&str]) -> Option<Harness> {
    let mut harness = compositor(config)?;
    for spec in specs {
        plug(&mut harness, spec);
    }
    let mut app = harness.connect();
    app.window_filled(&mut harness, 100, 80, VEIL);
    app.window_filled(&mut harness, 60, 40, PAINT);
    for (width, at) in [(100, (80, 80)), (60, (420, 300))] {
        let window = window(&harness, width);
        harness.state.space.map_element(window, at, false);
    }
    harness.state.warp_pointer((300.0, 200.0).into());
    settle(&mut harness);
    settle(&mut harness);
    // The client lives as long as the compositor it talks to.
    std::mem::forget(app);
    Some(harness)
}

/// The sink of the output `name`, which is of the second GPU.
fn remote<'a>(harness: &'a Harness, name: &str) -> &'a RemoteSink {
    harness
        .state
        .backend
        .devices
        .values()
        .flat_map(|device| device.surfaces.values())
        .find(|surface| surface.output.name() == name)
        .unwrap_or_else(|| panic!("{name} is on"))
        .sink
        .remote()
        .unwrap_or_else(|| panic!("{name} is an output of the second GPU"))
}

fn output(harness: &Harness, name: &str) -> Output {
    harness
        .state
        .backend
        .devices
        .values()
        .flat_map(|device| device.surfaces.values())
        .find(|surface| surface.output.name() == name)
        .unwrap_or_else(|| panic!("{name} is on"))
        .output
        .clone()
}

/// Asserts that two frames are the same picture, byte for byte, and says where they part.
fn same(shown: &Frame, expected: &Frame, what: &str) {
    assert_eq!((shown.0, shown.1, shown.2), (expected.0, expected.1, expected.2), "{what}: another target");
    if shown.3 == expected.3 {
        return;
    }
    let bpp = shown.3.len() / (shown.0 * shown.1) as usize;
    let differing = shown.3.chunks_exact(bpp).zip(expected.3.chunks_exact(bpp)).filter(|(a, b)| a != b).count();
    let first = shown
        .3
        .chunks_exact(bpp)
        .zip(expected.3.chunks_exact(bpp))
        .position(|(a, b)| a != b)
        .expect("a pixel differs");
    let (x, y) = (first as i32 % shown.0, first as i32 / shown.0);
    panic!(
        "{what}: {differing} pixels differ, the first at ({x}, {y}): {:?} where {:?} is expected",
        &shown.3[first * bpp..(first + 1) * bpp],
        &expected.3[first * bpp..(first + 1) * bpp]
    );
}

/// What `name` shows of the desk under `config` when it is `spec` with each of the two ways to a
/// second GPU, after `then` was done to it: each must be what the output of the composing GPU
/// shows after the same. Returns that frame; `None` where the device cannot draw.
fn compare(config: &str, spec: &str, name: &str, then: impl Fn(&mut Harness)) -> Option<Frame> {
    let mut local = desk(config, &[spec])?;
    then(&mut local);
    let expected = shown(&mut local, name);
    drop(local);
    for (flag, crossing) in WAYS {
        let mut harness = desk(config, &[&format!("{spec},{flag}")]).expect("the device drew a moment ago");
        then(&mut harness);
        assert_eq!(remote(&harness, name).crossing(), Some(crossing), "{flag}");
        let frame = shown(&mut harness, name);
        same(&frame, &expected, flag);
    }
    Some(expected)
}

#[test]
fn the_outputs_of_a_second_gpu_are_named_apart_where_the_first_has_the_name() {
    // The first GPU: the kernel's names.
    let first = Naming::default();
    assert_eq!(first.name("DP-1".into()), "DP-1");
    // A second one, after a GPU with DP-1, DP-2 and eDP-1: its own DP-1 is told apart, and its
    // HDMI-A-1, which the first has none of, is not.
    let taken = ["DP-1", "DP-2", "eDP-1"].into_iter().map(str::to_owned).collect();
    let second = Naming::new(taken, Naming::tag("nvidia-drm", &[String::new()]));
    assert_eq!(second.name("DP-1".into()), "DP-1-nvidia");
    assert_eq!(second.name("DP-2".into()), "DP-2-nvidia");
    assert_eq!(second.name("HDMI-A-1".into()), "HDMI-A-1");
    assert_eq!(second.name("DP-3".into()), "DP-3");

    // The tag is the driver's name in what an output name is made of.
    assert_eq!(Naming::tag("i915", &[]), "i915");
    assert_eq!(Naming::tag("amdgpu", &[]), "amdgpu");
    assert_eq!(Naming::tag("nvidia-drm", &[]), "nvidia");
    assert_eq!(Naming::tag("virtio_gpu", &[]), "virtiogpu");
    assert_eq!(Naming::tag("", &[]), "gpu");
    // A second card of the same driver, and a third.
    assert_eq!(Naming::tag("amdgpu", &["amdgpu".into()]), "amdgpu2");
    assert_eq!(Naming::tag("amdgpu", &["amdgpu".into(), "amdgpu2".into()]), "amdgpu3");
    for tag in ["nvidia", "virtiogpu", "amdgpu3"] {
        assert!(crate::backend::headless::valid_name(&format!("DP-1-{tag}")), "{tag}");
    }
}

#[test]
fn an_output_of_another_gpu_shows_to_the_bit_what_the_first_composed() {
    let _watchdog = Watchdog::new("an_output_of_another_gpu_shows_to_the_bit_what_the_first_composed");
    let Some(expected) = compare("", "DP-1=640x480@60", "DP-1", |_| ()) else {
        return;
    };
    // And that is the desk: the opaque window whole, the veil over the background.
    assert_eq!(expected.2, Fourcc::Argb8888);
    assert!(count(&expected, PAINT_RGB, 0) >= SHOWN, "the opaque window is not shown");
    assert!(count(&expected, PAINT_RGB, 0) < 640 * 480 / 2);
}

#[test]
fn an_hdr_frame_crosses_to_another_gpu_as_the_half_floats_it_is() {
    let _watchdog = Watchdog::new("an_hdr_frame_crosses_to_another_gpu_as_the_half_floats_it_is");
    let config = "[outputs.DP-1]\nhdr = \"on\"\n";
    // The paint is real HDR content: PQ with BT.2020 primaries, as its client says.
    let hdr_content = |harness: &mut Harness| {
        let surface = window(harness, 60).wl_surface().expect("a Wayland window").into_owned();
        with_surface_state(&surface, |state| state.current = Some(ImageDescription::HDR_PQ_BT2020));
        // What a surface is tagged with is no damage of its own: the frame is drawn anew.
        harness.state.backend.reset_device_buffers(None);
        settle(harness);
        settle(harness);
        assert!(colour(harness, "DP-1").0.is_hdr(), "the screen is in HDR mode");
    };
    let Some(expected) = compare(config, "DP-1=640x480@60,hdr", "DP-1", hdr_content) else {
        return;
    };
    assert_eq!(expected.2, Fourcc::Abgr16161616f);
    // The content's samples are the client's own on the screen of the composing GPU (to a step
    // of the half floats that hold them), so they are on the other's: the frames are the same.
    let at = ((300 + 20) * 640 + 420 + 30) * 8;
    for (channel, sent) in PAINT_RGB.into_iter().enumerate() {
        let half = u16::from_le_bytes([expected.3[at + channel * 2], expected.3[at + channel * 2 + 1]]);
        let (shown, sent) = (crate::backend::testctl::f16_to_f32(half), f32::from(sent) / 255.0);
        assert!((shown - sent).abs() <= sent / 1024.0, "{shown} is not the {sent} the client sent");
    }
}

#[test]
fn a_turned_scaled_and_dimmed_output_of_another_gpu_shows_the_same() {
    let _watchdog = Watchdog::new("a_turned_scaled_and_dimmed_output_of_another_gpu_shows_the_same");
    // Turned a quarter and at one and a half: the picture is composed upright and turned by
    // the GPU that shows it.
    let turned = "[outputs.DP-1]\ntransform = \"90\"\nscale = 1.5\n";
    let Some(frame) = compare(turned, "DP-1=640x480@60", "DP-1", |_| ()) else {
        return;
    };
    assert_eq!((frame.0, frame.1), (640, 480));
    // The veil over the background (100 × 80 at one and a half) is on it.
    assert!(count(&frame, VEILED, 3) >= 100 * 80 * 2, "the veil is not shown at its scale");
    // Dimmed, and in linear light: the display's resolve is in the picture that crosses.
    // (The key goes into the `[general]` table the compositor's configuration opens.)
    let dimmed = "linear_blending = true\n[outputs.DP-1]\nbrightness = 0.5\n";
    let frame = compare(dimmed, "DP-1=640x480@60", "DP-1", |_| ()).expect("the device drew a moment ago");
    assert_eq!(count(&frame, PAINT_RGB, 0), 0, "the screen is not dimmed");
    // And while its settings change: a new brightness, HDR on and off again.
    let changed = compare("", "DP-1=640x480@60,hdr", "DP-1", |harness| {
        configure(harness, serde_json::json!({ "output": "DP-1", "brightness": 0.7 })).unwrap();
        settle(harness);
        configure(harness, serde_json::json!({ "output": "DP-1", "hdr": "on" })).unwrap();
        settle(harness);
        settle(harness);
        assert!(colour(harness, "DP-1").0.is_hdr());
        configure(harness, serde_json::json!({ "output": "DP-1", "hdr": "off", "brightness": 1.0 })).unwrap();
        settle(harness);
        settle(harness);
        assert!(!colour(harness, "DP-1").0.is_hdr());
    })
    .expect("the device drew a moment ago");
    assert!(count(&changed, PAINT_RGB, 0) >= SHOWN, "the screen is not what it was");
}

#[test]
fn only_what_changed_crosses_to_another_gpu() {
    let _watchdog = Watchdog::new("only_what_changed_crosses_to_another_gpu");
    for (flag, crossing) in WAYS {
        let Some(mut harness) = desk("", &[&format!("DP-1=640x480@60,{flag}")]) else {
            return;
        };
        assert_eq!(remote(&harness, "DP-1").crossing(), Some(crossing));
        let (pictures, pixels) = remote(&harness, "DP-1").crossed();
        assert!(pictures >= 1, "{flag}: the desk crossed");
        assert!(pixels >= 640 * 480, "{flag}: the first picture crossed whole");

        // Nothing changes: frames are asked for, and nothing crosses.
        settle(&mut harness);
        assert_eq!(remote(&harness, "DP-1").crossed(), (pictures, pixels), "{flag}: an unchanged desk crossed");

        // The pointer moves a little: what crosses is around the pointer, not the screen.
        harness.state.warp_pointer((310.0, 205.0).into());
        settle(&mut harness);
        let (after, moved) = remote(&harness, "DP-1").crossed();
        assert!(after > pictures, "{flag}: the pointer's frame did not cross");
        let moved = moved - pixels;
        assert!(moved > 0 && moved < 640 * 480 / 8, "{flag}: {moved} pixels crossed for a pointer that moved");

        // After a reset of its buffers (a new mode, a GPU that was away) the next is whole.
        harness.state.backend.reset_device_buffers(None);
        settle(&mut harness);
        let (_, whole) = remote(&harness, "DP-1").crossed();
        assert!(whole - pixels - moved >= 640 * 480, "{flag}: the frame after a reset is not whole");
    }
}

#[test]
fn an_output_of_another_gpu_that_was_off_shows_the_desk_again() {
    let _watchdog = Watchdog::new("an_output_of_another_gpu_that_was_off_shows_the_desk_again");
    for (flag, _) in WAYS {
        let Some(mut harness) = desk("", &[&format!("DP-1=640x480@60,{flag}")]) else {
            return;
        };
        let lit = shown(&mut harness, "DP-1");
        let screen = output(&harness, "DP-1");
        harness.state.set_output_power(&screen, OutputPower::Off, PowerCause::Ipc);
        settle(&mut harness);
        let dark = shown(&mut harness, "DP-1");
        assert_eq!(count(&dark, [0, 0, 0], 0), 640 * 480, "{flag}: a screen that is off is black");
        harness.state.set_output_power(&screen, OutputPower::On, PowerCause::Ipc);
        settle(&mut harness);
        settle(&mut harness);
        same(&shown(&mut harness, "DP-1"), &lit, flag);
    }
}

#[test]
fn outputs_mirror_each_other_across_gpus() {
    let _watchdog = Watchdog::new("outputs_mirror_each_other_across_gpus");
    let mirrored = "[outputs.\"HDMI-A-1\"]\nmirror = \"DP-1\"\n";
    let Some(mut local) = desk(mirrored, &["DP-1=640x480@60", "HDMI-A-1=320x240@60"]) else {
        return;
    };
    let (screen, mirror) = (shown(&mut local, "DP-1"), shown(&mut local, "HDMI-A-1"));
    drop(local);
    assert!(count(&mirror, PAINT_RGB, 8) >= 30 * 20 / 2, "the mirror shows the desk");
    for (flag, _) in WAYS {
        // The mirror on the second GPU, of a screen on the first.
        let specs = ["DP-1=640x480@60".to_owned(), format!("HDMI-A-1=320x240@60,{flag}")];
        let specs: Vec<&str> = specs.iter().map(String::as_str).collect();
        let mut harness = desk(mirrored, &specs).expect("the device drew a moment ago");
        same(&shown(&mut harness, "DP-1"), &screen, &format!("{flag}: the screen"));
        same(&shown(&mut harness, "HDMI-A-1"), &mirror, &format!("{flag}: the mirror on the second GPU"));
        assert!(remote(&harness, "HDMI-A-1").crossing().is_some());
        drop(harness);
        // The screen on the second GPU, mirrored on the first.
        let specs = [format!("DP-1=640x480@60,{flag}"), "HDMI-A-1=320x240@60".to_owned()];
        let specs: Vec<&str> = specs.iter().map(String::as_str).collect();
        let mut harness = desk(mirrored, &specs).expect("the device drew a moment ago");
        same(&shown(&mut harness, "DP-1"), &screen, &format!("{flag}: the screen on the second GPU"));
        same(&shown(&mut harness, "HDMI-A-1"), &mirror, &format!("{flag}: its mirror"));
    }
}

#[test]
fn two_gpus_share_one_desk_and_a_screenshot_is_what_it_shows() {
    let _watchdog = Watchdog::new("two_gpus_share_one_desk_and_a_screenshot_is_what_it_shows");
    // The second screen right of the first; the opaque window on it.
    let onto_second = |harness: &mut Harness| {
        let window = window(harness, 60);
        harness.state.space.map_element(window, (640 + 100, 100), false);
        harness.state.warp_pointer((639.0, 479.0).into());
        settle(harness);
        settle(harness);
    };
    let two = ["DP-1=640x480@60", "DP-2=640x480@60"];
    let Some(mut local) = desk("", &two) else {
        return;
    };
    onto_second(&mut local);
    let expected = (shown(&mut local, "DP-1"), shown(&mut local, "DP-2"));
    let file = scratch("gpu-local").join("screen.png");
    save(&mut local, ScreenshotTarget::Output("DP-2".into()), &file);
    let saved = Picture::read(&file);
    drop(local);
    assert!(count(&expected.1, PAINT_RGB, 0) >= SHOWN, "the window is on the second screen");
    assert_eq!(count(&expected.0, PAINT_RGB, 0), 0, "and not on the first");

    for (flag, _) in WAYS {
        let specs = ["DP-1=640x480@60".to_owned(), format!("DP-2=640x480@60,{flag}")];
        let specs: Vec<&str> = specs.iter().map(String::as_str).collect();
        let mut harness = desk("", &specs).expect("the device drew a moment ago");
        onto_second(&mut harness);
        same(&shown(&mut harness, "DP-1"), &expected.0, &format!("{flag}: the first GPU's screen"));
        same(&shown(&mut harness, "DP-2"), &expected.1, &format!("{flag}: the second GPU's screen"));
        // A screenshot of the second GPU's screen is drawn on the first, as its frames are.
        let file = scratch(&format!("gpu-{flag}")).join("screen.png");
        save(&mut harness, ScreenshotTarget::Output("DP-2".into()), &file);
        let picture = Picture::read(&file);
        assert_eq!((picture.width, picture.height, picture.bits), (saved.width, saved.height, saved.bits));
        assert!(picture.samples == saved.samples, "{flag}: the screenshot is another picture");

        // The second GPU's screen is unplugged: its window comes to the first, and the device
        // that showed it has no output left.
        harness.state.remove_headless_output("DP-2").expect("the output is removed");
        settle(&mut harness);
        settle(&mut harness);
        let alone = shown(&mut harness, "DP-1");
        assert!(count(&alone, PAINT_RGB, 0) >= SHOWN, "{flag}: the window did not come to the first screen");
        // And plugged in again, on the second GPU as before.
        plug(&mut harness, &format!("DP-2=640x480@60,{flag}"));
        settle(&mut harness);
        settle(&mut harness);
        assert!(remote(&harness, "DP-2").crossing().is_some(), "{flag}: the screen is back on the second GPU");
    }
}

/// A compositor that goes takes its Vulkan devices along, with clients still connected and
/// their windows on the screens of both GPUs: nothing a client had, a frame crossing or a
/// screen showed keeps a device. (Devices left behind add up in a test process until the driver
/// refuses the next one.)
#[test]
fn a_compositor_that_goes_gives_both_gpus_back() {
    let _watchdog = Watchdog::new("a_compositor_that_goes_gives_both_gpus_back");
    for (flag, _) in WAYS {
        let specs = ["DP-1=640x480@60".to_owned(), format!("DP-2=640x480@60,{flag}")];
        let specs: Vec<&str> = specs.iter().map(String::as_str).collect();
        let Some(mut harness) = desk("", &specs) else {
            return;
        };
        // A window on the second GPU's screen too, and both screens drawn.
        let on_second = window(&harness, 60);
        harness.state.space.map_element(on_second, (640 + 100, 100), false);
        settle(&mut harness);
        shown(&mut harness, "DP-1");
        shown(&mut harness, "DP-2");
        let devices: Vec<_> = harness
            .state
            .backend
            .devices
            .values()
            .map(|device| device.renderer.device_watch())
            .collect();
        assert_eq!(devices.len(), 2, "{flag}: one device for each GPU");
        drop(harness);
        for device in devices {
            assert!(device.upgrade().is_none(), "{flag}: a Vulkan device outlived its compositor");
        }
    }
}
