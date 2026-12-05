//! `[screenshot] hdr` on a whole headless compositor (the seat harness made headless): a
//! screenshot of HDR content on a screen in HDR mode also saves the picture as that screen
//! showed it, the file itself is as without the key, and nothing is saved that was not asked
//! for. The tests need a render node Skarn can render on and an FP16 target; without one they
//! print why and pass.

use std::{
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use smithay::{
    backend::{
        allocator::Fourcc,
        renderer::{ExportMem, Texture},
    },
    utils::{Logical, Point, Rectangle},
    wayland::seat::WaylandFocus,
};

use super::*;
use crate::{
    backend::headless::{headless_for_tests, HeadlessOutputSpec},
    color::{protocol::with_surface_state, ImageDescription},
    config::parse,
    input::seat_tests::{Harness, Watchdog},
};

/// A headless compositor without a panel, with `[screenshot] hdr` as `hdr` says and a monitor
/// DP-1 in HDR mode; `None` (and why, printed) where that cannot be.
fn compositor(hdr: bool) -> Option<Harness> {
    let mut harness = Harness::new()?;
    if let Err(why) = headless_for_tests(&mut harness.state) {
        eprintln!("skipped: {why}");
        return None;
    }
    let config = format!(
        "[general]\npanel = false\n[outputs.\"DP-1\"]\nhdr = \"on\"\n[screenshot]\nhdr = {hdr}\nnotify = false\n"
    );
    harness.state.config = parse(&config).unwrap();
    let shots = harness.state.config.screenshot.clone();
    harness.state.screenshot.apply_config(&shots);
    let spec = HeadlessOutputSpec::parse("DP-1=320x240@60,hdr").unwrap();
    harness.state.add_headless_output(&spec).expect("the output is added");
    Some(harness)
}

/// A few turns of the event loop: the frames that are due are drawn and shown.
fn settle(harness: &mut Harness) {
    harness.state.schedule_repaint_all();
    let until = Instant::now() + Duration::from_millis(150);
    while Instant::now() < until {
        harness
            .event_loop
            .dispatch(Some(Duration::from_millis(5)), &mut harness.state)
            .expect("the event loop dispatches");
        harness.state.space.refresh();
        harness.state.display_handle.flush_clients().expect("the clients are flushed");
    }
}

/// Whether DP-1 is in HDR mode.
fn in_hdr(harness: &Harness) -> bool {
    harness
        .state
        .backend
        .devices
        .values()
        .flat_map(|device| device.surfaces.values())
        .any(|surface| surface.color.state.is_hdr())
}

/// Says what the only window's pixels are: `description`, as a client would with the colour
/// management protocol.
fn tag(harness: &mut Harness, description: Option<ImageDescription>) {
    let window = harness.state.space.elements().next().expect("a window").clone();
    let surface = window.wl_surface().expect("a Wayland window").into_owned();
    with_surface_state(&surface, |state| state.current = description);
    settle(harness);
}

/// The only window's client area.
fn client_area(harness: &Harness) -> Rectangle<i32, Logical> {
    let window = harness.state.space.elements().next().expect("a window");
    harness.state.space.element_geometry(window).expect("mapped")
}

/// A private directory for the files screenshots write.
pub(crate) fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir()
        .join(format!("skarn-shot-hdr-tests-{}", std::process::id()))
        .join(name);
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// Takes a screenshot of `target` saved at `path` and waits for it.
pub(crate) fn save(harness: &mut Harness, target: ScreenshotTarget, path: &Path) -> ScreenshotDone {
    let outcome: std::rc::Rc<std::cell::RefCell<Option<Result<ScreenshotDone, ScreenshotError>>>> = Default::default();
    let written = outcome.clone();
    let request = ScreenshotRequest {
        deliveries: Some(Deliveries {
            save: SaveTarget::Path {
                path: path.to_owned(),
                overwrite: false,
            },
            ..Deliveries::default()
        }),
        ..ScreenshotRequest::new(target, Requester::Bind)
    };
    harness
        .state
        .screenshot(request, Some(Box::new(move |_, result| *written.borrow_mut() = Some(result))))
        .expect("the screenshot is accepted");
    let deadline = Instant::now() + Duration::from_secs(20);
    while outcome.borrow().is_none() {
        assert!(Instant::now() < deadline, "the screenshot never finished");
        harness
            .event_loop
            .dispatch(Some(Duration::from_millis(5)), &mut harness.state)
            .expect("the loop dispatches");
    }
    let result = outcome.borrow_mut().take().unwrap();
    result.expect("the screenshot is taken")
}

/// A decoded PNG: size, channels, bits and samples (8-bit ones widened), and its `cICP`.
pub(crate) struct Picture {
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) channels: usize,
    pub(crate) bits: u8,
    pub(crate) samples: Vec<u16>,
    pub(crate) cicp: Option<(u8, u8, u8, bool)>,
}

impl Picture {
    pub(crate) fn read(path: &Path) -> Picture {
        let bytes = std::fs::read(path).unwrap_or_else(|err| panic!("{}: {err}", path.display()));
        let mut reader = ::png::Decoder::new(std::io::Cursor::new(bytes)).read_info().unwrap();
        let mut buf = vec![0; reader.output_buffer_size().unwrap()];
        let frame = reader.next_frame(&mut buf).unwrap();
        buf.truncate(frame.buffer_size());
        let bits = match frame.bit_depth {
            ::png::BitDepth::Sixteen => 16,
            _ => 8,
        };
        let samples = match bits {
            16 => buf.chunks_exact(2).map(|sample| u16::from_be_bytes([sample[0], sample[1]])).collect(),
            _ => buf.iter().map(|sample| u16::from(*sample)).collect(),
        };
        let cicp = reader.info().coding_independent_code_points.map(|cicp| {
            (
                cicp.color_primaries,
                cicp.transfer_function,
                cicp.matrix_coefficients,
                cicp.is_video_full_range_image,
            )
        });
        Picture {
            width: frame.width,
            height: frame.height,
            channels: frame.color_type.samples(),
            bits,
            samples,
            cicp,
        }
    }

    pub(crate) fn pixel(&self, x: i32, y: i32) -> &[u16] {
        let at = (y as usize * self.width as usize + x as usize) * self.channels;
        &self.samples[at..at + self.channels]
    }
}

/// The half floats of the pixel at (`x`, `y`) of what DP-1 shows: its framebuffer.
fn screen_texel(harness: &mut Harness, x: i32, y: i32) -> [u16; 4] {
    let device = harness
        .state
        .backend
        .devices
        .values_mut()
        .find(|device| device.surfaces.values().any(|surface| surface.output.name() == "DP-1"))
        .expect("DP-1 is on");
    let sink = device
        .surfaces
        .values()
        .find(|surface| surface.output.name() == "DP-1")
        .and_then(|surface| surface.sink.headless())
        .expect("a headless output");
    let (target, format) = (sink.target.clone(), sink.format);
    assert_eq!(format, Fourcc::Abgr16161616f);
    let size = target.size();
    let mapping = device
        .renderer
        .copy_texture(&target, Rectangle::from_size(size), format)
        .expect("a readback");
    let bytes = device.renderer.map_texture(&mapping).expect("mapped");
    let at = ((y * size.w + x) * 8) as usize;
    [0, 1, 2, 3].map(|channel| u16::from_le_bytes([bytes[at + channel * 2], bytes[at + channel * 2 + 1]]))
}

/// A half float as a 16-bit sample of its value in [0, 1].
fn sample_of(half: u16) -> u16 {
    (crate::backend::testctl::f16_to_f32(half).clamp(0.0, 1.0) * 65535.0).round() as u16
}

/// The window's pixels in a `wl_shm` buffer (B, G, R, A): as PQ they are three signals apart.
const SIGNAL: [u8; 4] = [64, 128, 191, 255];

/// A compositor with a window of [`SIGNAL`] that says it is PQ with BT.2020 primaries, the
/// pointer out of the way; `None` where the screen cannot be in HDR mode.
fn with_hdr_window(hdr: bool) -> Option<(Harness, crate::input::seat_tests::App)> {
    let mut harness = compositor(hdr)?;
    let mut app = harness.connect();
    app.window_filled(&mut harness, 100, 80, SIGNAL);
    harness.state.warp_pointer((319.0, 239.0).into());
    tag(&mut harness, Some(ImageDescription::HDR_PQ_BT2020));
    settle(&mut harness);
    if !in_hdr(&harness) {
        eprintln!("skipped: the renderer cannot draw an HDR target here");
        return None;
    }
    Some((harness, app))
}

#[test]
fn a_screenshot_of_hdr_content_also_saves_the_picture_the_screen_showed() {
    let _watchdog = Watchdog::new("a_screenshot_of_hdr_content_also_saves_the_picture_the_screen_showed");
    let Some((mut harness, _app)) = with_hdr_window(true) else {
        return;
    };
    let dir = scratch("output");
    let area = client_area(&harness);
    let inside: Point<i32, Logical> = area.loc + Point::from((50, 40));

    let file = dir.join("shot.png");
    let done = save(&mut harness, ScreenshotTarget::Output("DP-1".into()), &file);
    assert!(done.hdr_content);
    assert_eq!(done.path.as_deref(), Some(file.as_path()));
    let picture_path = dir.join("shot-hdr.png");
    assert_eq!(done.hdr_path.as_deref(), Some(picture_path.as_path()));

    // The picture: the screen's size, 16 bits, PQ with BT.2020 primaries.
    let picture = Picture::read(&picture_path);
    assert_eq!((picture.width, picture.height, picture.channels, picture.bits), (320, 240, 3, 16));
    assert_eq!(picture.cicp, Some((9, 16, 0, true)));
    // The HDR window in it is the signal the screen was sent: the framebuffer's half floats at
    // 16 bits, which are the client's own values.
    let on_screen = screen_texel(&mut harness, inside.x, inside.y);
    let shown = picture.pixel(inside.x, inside.y);
    assert_eq!(shown, [sample_of(on_screen[0]), sample_of(on_screen[1]), sample_of(on_screen[2])]);
    // (To a half float's precision: one step is 32 of 65535 between a half and one.)
    for (sample, byte) in shown.iter().zip([SIGNAL[2], SIGNAL[1], SIGNAL[0]]) {
        let own = f64::from(byte) / 255.0 * 65535.0;
        assert!((f64::from(*sample) - own).abs() <= 33.0, "{sample} is not the client's {own:.0}");
    }
    // And so is every pixel of the window.
    for y in (area.loc.y + 2..area.loc.y + area.size.h - 2).step_by(7) {
        for x in (area.loc.x + 2..area.loc.x + area.size.w - 2).step_by(7) {
            assert_eq!(picture.pixel(x, y), shown, "at {x},{y}");
        }
    }

    // The file itself is the SDR one: 8 bits, no cICP, the size of the screen.
    let plain = Picture::read(&file);
    assert_eq!((plain.width, plain.height, plain.channels, plain.bits), (320, 240, 3, 8));
    assert_eq!(plain.cicp, None);

    // A region of the window, and the window itself (with its alpha): their pictures too.
    let part = Rectangle::new(inside, (20, 10).into());
    let region = dir.join("region.png");
    let done = save(&mut harness, ScreenshotTarget::Region(part), &region);
    let picture = Picture::read(done.hdr_path.as_deref().expect("a region's HDR picture"));
    assert_eq!((picture.width, picture.height, picture.channels, picture.bits), (20, 10, 3, 16));
    assert!(picture.samples.chunks_exact(3).all(|pixel| pixel == shown));

    let window = dir.join("window.png");
    harness.state.capture_refresh();
    let id = harness.state.capture.toplevels().next().expect("listed").identifier.to_string();
    let done = save(&mut harness, ScreenshotTarget::Window(id), &window);
    let picture = Picture::read(done.hdr_path.as_deref().expect("a window's HDR picture"));
    assert_eq!((picture.width, picture.height, picture.channels, picture.bits), (100, 80, 4, 16));
    assert_eq!(picture.cicp, Some((9, 16, 0, true)));
    assert_eq!(picture.pixel(50, 40), [shown[0], shown[1], shown[2], 65535]);
}

/// The picture is asked for and made of HDR content: without the key, and without HDR content
/// on the screen, a screenshot saves its file and nothing else, and the file is the same one.
#[test]
fn no_hdr_picture_without_the_key_or_without_hdr_content() {
    let _watchdog = Watchdog::new("no_hdr_picture_without_the_key_or_without_hdr_content");
    let Some((mut harness, _app)) = with_hdr_window(true) else {
        return;
    };
    let dir = scratch("none");
    let files = |dir: &Path| {
        let mut names: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    };
    let target = || ScreenshotTarget::Output("DP-1".into());

    let with = dir.join("with.png");
    assert!(save(&mut harness, target(), &with).hdr_path.is_some());

    // Without the key (the default): the file alone, with the pixels it has with the key.
    let mut shots = harness.state.config.screenshot.clone();
    assert!(!crate::screenshot::config::ScreenshotConfig::default().hdr);
    shots.hdr = false;
    harness.state.screenshot.apply_config(&shots);
    let without = dir.join("without.png");
    let done = save(&mut harness, target(), &without);
    assert!(done.hdr_content);
    assert_eq!(done.hdr_path, None);
    assert_eq!(files(&dir), ["with-hdr.png", "with.png", "without.png"]);
    assert!(Picture::read(&with).samples == Picture::read(&without).samples, "the file changed with the key");

    // With the key and nothing HDR on the screen: the file alone.
    shots.hdr = true;
    harness.state.screenshot.apply_config(&shots);
    tag(&mut harness, None);
    let sdr = dir.join("sdr.png");
    let done = save(&mut harness, target(), &sdr);
    assert!(!done.hdr_content);
    assert_eq!(done.hdr_path, None);
    assert_eq!(files(&dir), ["sdr.png", "with-hdr.png", "with.png", "without.png"]);
}
