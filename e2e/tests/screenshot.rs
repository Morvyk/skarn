//! The native screenshot end to end (04 §4.7, "Screenshot"): SH-1 and SH-4 are S1.SHOT.10's,
//! SH-2, SH-3, SH-5, SH-6 and SH-8 S1.SHOT.7's, SH-7 S1.IPC.15's (contract A32). Each owner
//! appends its scenarios here.
//!
//! Scenarios are written with `skarn_e2e::scenario!` and begin with `gate()?` (contract A32).
//! `Session::still(output)` takes a still through the bind the harness generates for each
//! output (`Super+Ctrl+Alt+Shift+<n>`, contract A32); stills land in the session's private
//! pictures directory.

use std::path::PathBuf;
use std::time::Duration;

use skarn_e2e::image::pq_to_nits;
use skarn_e2e::testctl::{BTN_LEFT, Press};
use skarn_e2e::*;

/// The PNGs in the session's screenshot directory (`[screenshot] path`'s).
fn saved(s: &Session) -> Vec<PathBuf> {
    let dir = s.dirs().pictures.join("stills");
    let mut found: Vec<PathBuf> = std::fs::read_dir(&dir)
        .map(|entries| {
            entries
                .filter_map(|entry| entry.ok().map(|entry| entry.path()))
                .filter(|path| path.extension().is_some_and(|ext| ext == "png"))
                .collect()
        })
        .unwrap_or_default();
    found.sort();
    found
}

/// Waits for a PNG that was not among `before`, and reads it once it is whole.
fn new_png(s: &Session, before: &[PathBuf]) -> Image {
    let path = wait_until("the screenshot's PNG", PATIENCE, || {
        saved(s).into_iter().find(|path| !before.contains(path))
    });
    wait_until("a complete PNG", PATIENCE, || Image::load(&path).ok())
}

/// A small patch in the middle of `window` on the first output, read back.
fn patch(s: &Session, window: &Window) -> Image {
    let g = window.geometry;
    s.readback(
        "HEADLESS-1",
        Some(LogicalRect::new(g.x + g.width / 2 - 4, g.y + g.height / 2 - 4, 8, 8)),
    )
}

/// Opens the editor with `Print` (Skarn's default bind) and waits until it shows: the screen
/// outside the (empty) selection is dimmed, so `window`'s colour darkens.
fn open_editor(s: &Session, window: &Window, colour: Rgb) {
    s.ctl().tap("Print");
    wait_until("the screenshot editor", PATIENCE, || {
        let image = patch(s, window);
        (!image.all_near(colour, 8)).then_some(())
    });
}

/// Drags a selection over `rect` (global logical), inside the first output.
fn drag(s: &Session, from: (f64, f64), to: (f64, f64)) {
    let ctl = s.ctl();
    ctl.pointer_move(from.0, from.1);
    ctl.pointer_button(BTN_LEFT, Press::Pressed);
    ctl.pointer_move((from.0 + to.0) / 2.0, (from.1 + to.1) / 2.0);
    ctl.pointer_move(to.0, to.1);
    ctl.pointer_button(BTN_LEFT, Press::Released);
}

/// The middle part of `window`'s client area, `margin` in from its edges.
fn inner(window: &Window, margin: i32) -> ((f64, f64), (f64, f64)) {
    let g = window.geometry;
    (
        (f64::from(g.x + margin), f64::from(g.y + margin)),
        (f64::from(g.x + g.width - margin), f64::from(g.y + g.height - margin)),
    )
}

scenario! {
    /// SH-2: the editor freezes the screen when it shows: a client that turns blue right after
    /// `Print` is still red in the screenshot taken with Enter, and blue on screen afterwards.
    fn sh2_the_editor_freezes_the_screen() -> Result<(), Skip> {
        gate()?;
        let s = SessionBuilder::new().start()?;
        let mut red = s.solid_window_with("red", [255, 0, 0], &["--size", "600x400"]);
        let window = s.wait_window(|w| w.app_id == "red" && w.visible);
        s.park_pointer();
        s.wait_idle();
        let before = saved(&s);
        open_editor(&s, &window, Rgb(255, 0, 0));
        red.send_line("colour 0000ff");
        std::thread::sleep(Duration::from_millis(200));
        let (from, to) = inner(&window, 20);
        drag(&s, from, to);
        s.ctl().tap("Return");
        let image = new_png(&s, &before);
        assert!(image.width > 100 && image.height > 100, "{}", image.describe());
        assert!(image.all_near(Rgb(255, 0, 0), 1), "not the frozen red: {}", image.describe());
        // The editor is gone and the client's blue shows.
        wait_until("the client's blue", PATIENCE, || patch(&s, &window).all_near(Rgb(0, 0, 255), 1).then_some(()));
        Ok(())
    }
}

scenario! {
    /// SH-3: a pen stroke in the palette's second colour (Shift and the wheel step the colour)
    /// is in the saved PNG.
    fn sh3_annotations_are_saved() -> Result<(), Skip> {
        gate()?;
        let s = SessionBuilder::new().start()?;
        let _white = s.solid_window_with("white", [255, 255, 255], &["--size", "600x400"]);
        let window = s.wait_window(|w| w.app_id == "white" && w.visible);
        s.park_pointer();
        s.wait_idle();
        let before = saved(&s);
        open_editor(&s, &window, Rgb(255, 255, 255));
        let (from, to) = inner(&window, 20);
        drag(&s, from, to);
        // The pen, then the next colour: Shift and the wheel turned up one notch.
        s.ctl().tap("2");
        s.ctl().key(42, Press::Pressed);
        s.ctl().axis(-15.0, 0.0, Some(-120));
        s.ctl().key(42, Press::Released);
        let y = (from.1 + to.1) / 2.0;
        drag(&s, (from.0 + 40.0, y), (to.0 - 40.0, y));
        s.ctl().tap("Return");
        let image = new_png(&s, &before);
        // #f67400, the old tool's orange.
        let orange = image.fraction(|p| p.near(Rgb(0xf6, 0x74, 0x00), 3));
        assert!(orange > 0.001, "no stroke in the second colour: {}", image.describe());
        assert!(image.fraction(|p| p.near(Rgb(255, 255, 255), 0)) > 0.5, "{}", image.describe());
        Ok(())
    }
}

/// The 8-bit value of a still's pixel's first channel.
fn red_of(image: &Image, x: u32, y: u32) -> u8 {
    image.pixel(x, y).0
}

scenario! {
    /// SH-5: a still of a headless HDR output (through a bind, contract A32) rolls HDR content
    /// off and keeps SDR content exact: an sRGB client's pixels equal an ext-image-copy-capture
    /// of it; a PQ client's paper white (203 cd/m²) lands at about 249, its 1000 cd/m² highlight
    /// above that and at most 255, grey kept grey; with `tone_mapping = "clip"` both are 255.
    fn sh5_hdr_tone_mapping_keeps_white_white() -> Result<(), Skip> {
        gate()?;
        for clip in [false, true] {
            let tone = if clip { "clip" } else { "rolloff" };
            let s = SessionBuilder::new()
                .no_outputs()
                .hdr_output("HEADLESS-1", 1920, 1080, 60)
                .config(&format!("[outputs.HEADLESS-1]\nhdr = \"on\"\n[screenshot]\ntone_mapping = \"{tone}\"\n"))
                .start()?;
            let pq = s.spawn(&[
                "e2e-pq-window", "--app-id", "pq", "--size", "1200x600", "--nits", "203", "--highlight", "1000",
            ]);
            let ready = pq.wait_json(|line| line["event"] == "ready" || line.get("error").is_some());
            assert_eq!(ready["event"], "ready", "{ready}");
            let pq_window = s.wait_window(|w| w.app_id == "pq" && w.visible);
            let _srgb = s.solid_window_with("srgb", [0xc0, 0x60, 0x30], &["--size", "300x200"]);
            let srgb = s.wait_window(|w| w.app_id == "srgb" && w.visible);
            s.park_pointer();
            s.wait_idle();
            let still = s.still("HEADLESS-1");
            assert_eq!((still.width, still.height), (1920, 1080));

            // The sRGB client: exactly what a capture of it has.
            let path = s.dirs().path().join(format!("capture-{tone}.png"));
            let captured = probes::capture_output(&s, "HEADLESS-1", &path);
            let g = srgb.geometry;
            let (x, y, w, h) = (g.x as u32 + 4, g.y as u32 + 4, g.width as u32 - 8, g.height as u32 - 8);
            let differences = still.crop(x, y, w, h).differences(&captured.crop(x, y, w, h), 0, |_, _| false);
            let first = &differences[..differences.len().min(8)];
            assert!(differences.is_empty(), "{tone}: the sRGB client differs at {first:?}");

            // The PQ client, where the sRGB window does not cover it.
            let p = pq_window.geometry;
            let paper = red_of(&still, p.x as u32 + 40, p.y as u32 + p.height as u32 / 2);
            let highlight = still.pixel(p.x as u32 + p.width as u32 - 40, p.y as u32 + p.height as u32 / 2);
            if clip {
                assert_eq!(paper, 255, "{tone}: paper white");
                assert_eq!(highlight, Rgb(255, 255, 255), "{tone}: the highlight");
            } else {
                assert!((247..=251).contains(&paper), "paper white is {paper}, not about 249");
                assert!(highlight.0 > paper, "the highlight {highlight:?} is not above paper white {paper}");
                let grey = highlight.0 == highlight.1 && highlight.1 == highlight.2;
                assert!(grey, "the highlight {highlight:?} is not grey");
            }
        }
        Ok(())
    }
}

scenario! {
    /// SH-5b: with `[screenshot] hdr`, a saved screenshot of HDR content on a screen in HDR mode
    /// also saves the picture that screen showed: the reply names it (`hdr_path`, the file's
    /// name with `-hdr`), it is a 16-bit PQ PNG, and the PQ client's window is in it sample for
    /// sample as the output's framebuffer has it, at the luminances the client asked for (203
    /// and 1000 cd/m², as near as the client's own buffer has them). The file itself stays 8
    /// bits. Without the key nothing but the file is saved.
    fn sh5b_an_hdr_screenshot_also_saves_the_screen_s_picture() -> Result<(), Skip> {
        gate()?;
        for hdr in [true, false] {
            let s = SessionBuilder::new()
                .no_outputs()
                .hdr_output("HEADLESS-1", 1920, 1080, 60)
                .config(&format!("[outputs.HEADLESS-1]\nhdr = \"on\"\n[screenshot]\nhdr = {hdr}\n"))
                .start()?;
            let ipc = s.require_ipc()?;
            let pq = s.spawn(&[
                "e2e-pq-window", "--app-id", "pq", "--size", "1200x600", "--nits", "203", "--highlight", "1000",
            ]);
            let ready = pq.wait_json(|line| line["event"] == "ready" || line.get("error").is_some());
            assert_eq!(ready["event"], "ready", "{ready}");
            let window = s.wait_window(|w| w.app_id == "pq" && w.visible);
            s.park_pointer();
            s.wait_idle();
            let shown = s.readback("HEADLESS-1", None);
            assert_eq!(shown.depth, 16, "the output is in HDR mode");
            let path = s.dirs().path().join("sh5b.png");
            let params = serde_json::json!({
                "target": {"output": "HEADLESS-1"},
                "save": {"file": path.to_str().expect("a UTF-8 path")},
            });
            let reply = ipc.request("screenshot", params).expect("the screenshot");
            let info = &reply["screenshot"];
            assert_eq!(info["hdr_content"], true, "{reply}");
            let file = Image::load(&path).expect("a complete PNG");
            assert_eq!((file.width, file.height, file.depth), (1920, 1080, 8), "the file is the SDR one");
            let picture = s.dirs().path().join("sh5b-hdr.png");
            if !hdr {
                assert!(info["hdr_path"].is_null(), "{reply}");
                assert!(!picture.exists(), "an HDR picture nobody asked for");
                continue;
            }
            assert_eq!(info["hdr_path"], picture.to_str().unwrap(), "{reply}");
            let image = Image::load(&picture).expect("a complete HDR PNG");
            assert_eq!((image.width, image.height, image.depth), (1920, 1080, 16));
            let g = window.geometry;
            let (left, top, width, height) = (g.x as u32 + 4, g.y as u32 + 4, g.width as u32 - 8, g.height as u32 - 8);
            for y in top..top + height {
                for x in left..left + width {
                    let (saved, screen) = (image.samples(x, y), shown.samples(x, y));
                    assert_eq!(saved, screen, "({x}, {y}): the picture is not what the screen showed");
                }
            }
            // A step of the client's own buffer is 1 % up there at 10 bits and 4 % at 8 (HL-7).
            let nits = |x: u32, y: u32| image.samples(x, y).map(|sample| pq_to_nits(f64::from(sample) / 65535.0));
            let paper = nits(g.x as u32 + 40, g.y as u32 + g.height as u32 / 2);
            let highlight = nits(g.x as u32 + g.width as u32 - 40, g.y as u32 + g.height as u32 / 2);
            for (shown, asked) in paper.iter().map(|shown| (shown, 203.0)).chain(highlight.iter().map(|shown| (shown, 1000.0))) {
                assert!(
                    (shown - asked).abs() <= asked * 0.05,
                    "the picture has {shown:.1} cd/m² where the client asked for {asked}"
                );
            }
        }
        Ok(())
    }
}

scenario! {
    /// SH-5c: under `[general] linear_blending` the editor's frozen screen and the saved
    /// screenshot are blended as the screen is: a white window at half opacity is the same
    /// colour live, frozen inside the selection, and in the PNG, and that colour is half of the
    /// light (far lighter than half of the code values).
    fn sh5c_a_screenshot_is_blended_as_the_screen_is() -> Result<(), Skip> {
        gate()?;
        let s = SessionBuilder::new().config("[general]\nlinear_blending = true\n").start()?;
        let _veil = s.solid_window_with("veil", [255, 255, 255], &["--size", "600x400", "--alpha", "0.5"]);
        let window = s.wait_window(|w| w.app_id == "veil" && w.visible);
        s.park_pointer();
        s.wait_idle();
        let live = patch(&s, &window).pixel(4, 4);
        assert!(live.0 > 170, "{live:?} is half of the code values, not of the light");
        assert!(patch(&s, &window).all_near(live, 0));
        let before = saved(&s);
        open_editor(&s, &window, live);
        let (from, to) = inner(&window, 20);
        drag(&s, from, to);
        // Inside the selection the frozen screen shows undimmed: what the screen showed live.
        wait_until("the frozen screen inside the selection", PATIENCE, || {
            patch(&s, &window).all_near(live, 1).then_some(())
        });
        s.ctl().tap("Return");
        let image = new_png(&s, &before);
        assert!(image.width > 100 && image.height > 100, "{}", image.describe());
        assert!(image.all_near(live, 1), "not the screen's {live:?}: {}", image.describe());
        Ok(())
    }
}

scenario! {
    /// SH-6: a screenshot is rendered offscreen: taking a still presents no frame on the output.
    fn sh6_a_still_presents_no_frame() -> Result<(), Skip> {
        gate()?;
        let s = SessionBuilder::new().start()?;
        let _red = s.solid_window_with("red", [255, 0, 0], &["--size", "400x300"]);
        s.wait_window(|w| w.app_id == "red" && w.visible);
        s.park_pointer();
        s.wait_idle();
        let before = s.ctl().frame_counters("HEADLESS-1");
        let still = s.still("HEADLESS-1");
        assert!(still.fraction(|p| p.near(Rgb(255, 0, 0), 1)) > 0.0, "{}", still.describe());
        s.wait_idle();
        let after = s.ctl().frame_counters("HEADLESS-1");
        assert_eq!(after.presented, before.presented, "the still presented frames: {before:?} → {after:?}");
        Ok(())
    }
}

scenario! {
    /// SH-8: `Print` again cancels the editor: it is gone and nothing is saved.
    fn sh8_print_again_cancels() -> Result<(), Skip> {
        gate()?;
        let s = SessionBuilder::new().start()?;
        let _red = s.solid_window_with("red", [255, 0, 0], &["--size", "600x400"]);
        let window = s.wait_window(|w| w.app_id == "red" && w.visible);
        s.park_pointer();
        s.wait_idle();
        let before = saved(&s);
        open_editor(&s, &window, Rgb(255, 0, 0));
        let (from, to) = inner(&window, 20);
        drag(&s, from, to);
        s.ctl().tap("Print");
        wait_until("the editor gone", PATIENCE, || patch(&s, &window).all_near(Rgb(255, 0, 0), 1).then_some(()));
        // And Esc cancels as well.
        open_editor(&s, &window, Rgb(255, 0, 0));
        s.ctl().tap("Escape");
        wait_until("the editor gone", PATIENCE, || patch(&s, &window).all_near(Rgb(255, 0, 0), 1).then_some(()));
        std::thread::sleep(Duration::from_millis(500));
        assert_eq!(saved(&s), before, "a cancelled screenshot saved something");
        Ok(())
    }
}

scenario! {
    /// SH-7: an IPC `screenshot` saved to a path replies once the file is in place (the file is
    /// there, as large as the reply's `bytes`, and decodes to what was on screen); under
    /// `[capture] clients = "portal"` the same request is `capture-denied` and writes nothing.
    fn sh7_ipc_screenshot_to_a_path() -> Result<(), Skip> {
        gate()?;
        for portal in [false, true] {
            let mut builder = SessionBuilder::new();
            if portal {
                builder = builder.config("[capture]\nclients = \"portal\"\n");
            }
            let s = builder.start()?;
            let ipc = s.require_ipc()?;
            let _red = s.solid_window_with("red", [255, 0, 0], &["--size", "400x300"]);
            let window = s.wait_window(|w| w.app_id == "red" && w.visible);
            s.park_pointer();
            s.wait_idle();
            let path = s.dirs().path().join("sh7.png");
            let g = window.geometry;
            let params = serde_json::json!({
                "target": {"region": {"x": g.x + 10, "y": g.y + 10, "width": 64, "height": 32}},
                "save": {"file": path.to_str().expect("a UTF-8 path")},
            });
            let result = ipc.request("screenshot", params);
            if portal {
                let err = result.expect_err("a screenshot under clients = \"portal\"");
                assert_eq!(err.code(), Some(skarn_ipc::ErrorCode::CaptureDenied), "{err}");
                assert!(!path.exists(), "a refused screenshot wrote {}", path.display());
                continue;
            }
            let reply = result.expect("the screenshot");
            let info = &reply["screenshot"];
            assert_eq!(info["path"], path.to_str().unwrap(), "{reply}");
            // Read right after the reply, without waiting: the file is complete already.
            let written = std::fs::metadata(&path).expect("the file is in place when the reply comes").len();
            assert_eq!(info["bytes"].as_u64(), Some(written), "{reply}");
            let image = Image::load(&path).expect("a complete PNG");
            // 64 × 32 logical pixels at the output's scale.
            let scale = info["scale"].as_f64().expect("the scale");
            let size = (u64::from(image.width), u64::from(image.height));
            assert_eq!(size, ((64.0 * scale) as u64, (32.0 * scale) as u64), "{}", image.describe());
            assert_eq!(Some(size), info["width"].as_u64().zip(info["height"].as_u64()), "{reply}");
            assert!(image.all_near(Rgb(255, 0, 0), 1), "not the window's red: {}", image.describe());
        }
        Ok(())
    }
}

/// Runs `argv` in the session to its end: whether it succeeded, and its output.
fn run(s: &Session, argv: &[&str]) -> (bool, String) {
    let mut client = s.spawn(argv);
    let status = client
        .wait_exit(PATIENCE)
        .unwrap_or_else(|| panic!("{} did not finish:\n{}", argv.join(" "), client.log()));
    (status.success(), client.log())
}

/// The clipboard's `image/png`, decoded, if it offers one (`wl-paste` writes the bytes to its
/// log, and nothing else when it succeeds).
fn pasted_png(s: &Session) -> Option<Image> {
    let mut paste = s.spawn(&["wl-paste", "--no-newline", "--type", "image/png"]);
    let status = paste.wait_exit(PATIENCE)?;
    let bytes = std::fs::read(paste.log_path()).ok()?;
    status.success().then(|| Image::decode(&bytes).ok()).flatten()
}

scenario! {
    /// SH-1: `Print`, a region dragged over a red window, Enter: the PNG is saved at the
    /// configured path and red, and the clipboard offers `image/png` with the file's pixels,
    /// which a `wl-paste --type image --watch cliphist store` history records. Ctrl+C (the window green by
    /// then) copies and also saves (`copy_saves`, contract A19).
    fn sh1_done_and_ctrl_c_save_and_copy() -> Result<(), Skip> {
        gate()?;
        tools::require_tools(&["wl-paste", "cliphist"])?;
        let s = SessionBuilder::new().start()?;
        // Images are watched on their own: without a type, wl-paste picks a text one, and
        // there is none (cliphist's README sets up a watcher per kind the same way).
        let _history = s.spawn(&["wl-paste", "--type", "image", "--watch", "cliphist", "store"]);
        let mut client = s.solid_window_with("red", [255, 0, 0], &["--size", "600x400"]);
        let window = s.wait_window(|w| w.app_id == "red" && w.visible);
        s.park_pointer();
        s.wait_idle();
        for (key, colour) in [("Return", Rgb(255, 0, 0)), ("Ctrl+c", Rgb(0, 255, 0))] {
            if key != "Return" {
                client.send_line("colour 00ff00");
                wait_until("the window's green", PATIENCE, || patch(&s, &window).all_near(colour, 1).then_some(()));
            }
            let before = saved(&s);
            open_editor(&s, &window, colour);
            let (from, to) = inner(&window, 20);
            drag(&s, from, to);
            s.ctl().tap(key);
            let image = new_png(&s, &before);
            assert!(image.width > 100 && image.height > 100, "{key}: {}", image.describe());
            assert!(image.all_near(colour, 1), "{key}: not the window's colour: {}", image.describe());
            // The clipboard's PNG is encoded apart from the file's (fast), so its pixels are compared.
            wait_until("the screenshot on the clipboard", PATIENCE, || {
                pasted_png(&s).filter(|pasted| *pasted == image)
            });
        }
        let (ok, types) = run(&s, &["wl-paste", "--list-types"]);
        assert!(ok && types.lines().any(|line| line == "image/png"), "offered: {types}");
        wait_until("cliphist to record the screenshot", PATIENCE, || {
            let (ok, list) = run(&s, &["cliphist", "list"]);
            (ok && list.contains("png")).then_some(())
        });
        Ok(())
    }
}

scenario! {
    /// SH-4: OCR (Ctrl+T) of a window showing `SKARN 123` puts text containing `SKARN` on the
    /// clipboard through Tesseract, and saves the image as well (`ocr_save`, contract A19).
    fn sh4_ocr_copies_the_text_and_saves_the_image() -> Result<(), Skip> {
        gate()?;
        tools::require_tools(&["wl-paste", "tesseract"])?;
        let s = SessionBuilder::new().start()?;
        let _text = s.solid_window_with("ocr", [255, 255, 255], &["--size", "640x200", "--text", "SKARN 123"]);
        let window = s.wait_window(|w| w.app_id == "ocr" && w.visible);
        s.park_pointer();
        s.wait_idle();
        let before = saved(&s);
        // The patch the editor darkens is the window's middle, below the text.
        open_editor(&s, &window, Rgb(255, 255, 255));
        let (from, to) = inner(&window, 4);
        drag(&s, from, to);
        s.ctl().tap("Ctrl+t");
        let image = new_png(&s, &before);
        let ink = image.fraction(|p| p.near(Rgb(0, 0, 0), 64));
        assert!(ink > 0.01, "the saved image has no text: {}", image.describe());
        let text = wait_until("the recognised text on the clipboard", PATIENCE, || {
            let (ok, text) = run(&s, &["wl-paste", "--no-newline"]);
            (ok && text.contains("SKARN")).then_some(text)
        });
        assert!(text.contains("123"), "{text:?}");
        Ok(())
    }
}
