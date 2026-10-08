//! A client's change reaches the screen without the pointer (the missed-repaint report): a click
//! the client answers by repainting, a repaint that waits for a frame callback, and commits that
//! land at every point of the frame loop (just after a flip, while the repaint timer is armed,
//! during a flight). Each readback must show the change within a bounded time while the pointer
//! sits still.
//!
//! The headless backend has no planes and no vblank, but it runs the render loop's own code
//! (`render_surface`, `frame_finish`, a timer standing in for the flip), which is where a missed
//! repaint would be.

use std::time::{Duration, Instant};

use skarn_e2e::testctl::{BTN_LEFT, Press};
use skarn_e2e::*;

const OUT: &str = "HEADLESS-1";

/// How long a change may take to show on a 60 Hz headless output: a few frames.
const BOUND: Duration = Duration::from_millis(400);

/// A window of `app_id` mapped, its pointer parked over its middle, the session settled.
fn open(s: &Session, app_id: &str, options: &[&str]) -> (Client, Window) {
    let client = s.solid_window_with(app_id, [40, 120, 200], options);
    let window = s.wait_window(|w| w.app_id == app_id && w.visible);
    s.ctl().wait_idle();
    (client, window)
}

/// The middle of `window`, in logical pixels.
fn middle(window: &Window) -> (f64, f64) {
    (
        f64::from(window.geometry.x) + f64::from(window.geometry.width) / 2.0,
        f64::from(window.geometry.y) + f64::from(window.geometry.height) / 2.0,
    )
}

/// A 40x40 logical patch beside the pointer's resting place, away from the pointer image.
fn patch(window: &Window, output: &Output) -> LogicalRect {
    LogicalRect::new(
        window.geometry.x - output.logical.x + 20,
        window.geometry.y - output.logical.y + 20,
        40,
        40,
    )
}

/// How long the patch took to show `colour`, `None` if it never did within `BOUND`.
fn shows(s: &Session, rect: LogicalRect, colour: Rgb, bound: Duration) -> Option<Duration> {
    let started = Instant::now();
    loop {
        if s.readback(OUT, Some(rect)).all_near(colour, 0) {
            return Some(started.elapsed());
        }
        if started.elapsed() > bound {
            return None;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn output(s: &Session) -> Output {
    s.ipc()
        .outputs()
        .into_iter()
        .find(|o| o.name == OUT)
        .expect("no headless output")
}

scenario! {
    /// RD-1: a click the client answers with a repaint shows without the pointer moving.
    fn rd1_a_click_the_client_answers_shows_without_motion() -> Result<(), Skip> {
        gate()?;
        let s = SessionBuilder::new().start()?;
        let (_client, window) = open(&s, "rd-click", &["--click-colour", "00ff00"]);
        let out = output(&s);
        let (x, y) = middle(&window);
        s.ctl().pointer_move(x, y);
        s.ctl().wait_idle();
        let rect = patch(&window, &out);
        assert!(s.readback(OUT, Some(rect)).all_near(Rgb(40, 120, 200), 0), "the window starts blue");

        // Only the button: no motion, nothing else wakes the loop.
        s.ctl().pointer_button(BTN_LEFT, Press::Pressed);
        let took = shows(&s, rect, Rgb(0, 255, 0), BOUND);
        s.ctl().pointer_button(BTN_LEFT, Press::Released);
        assert!(took.is_some(), "the click's repaint did not show within {BOUND:?} without motion");
        Ok(())
    }
}

scenario! {
    /// RD-2: a repaint that waits for a frame callback (a toolkit's frame clock) shows without the
    /// pointer moving.
    fn rd2_a_repaint_behind_a_frame_callback_shows_without_motion() -> Result<(), Skip> {
        gate()?;
        let s = SessionBuilder::new().start()?;
        let (client, window) = open(&s, "rd-frame", &["--click-colour", "ff00ff", "--click-via-frame"]);
        let out = output(&s);
        let (x, y) = middle(&window);
        s.ctl().pointer_move(x, y);
        s.ctl().wait_idle();
        let rect = patch(&window, &out);

        s.ctl().pointer_button(BTN_LEFT, Press::Pressed);
        client.wait_json(|line| line["event"] == "click-painted");
        let took = shows(&s, rect, Rgb(255, 0, 255), BOUND);
        s.ctl().pointer_button(BTN_LEFT, Press::Released);
        assert!(took.is_some(), "the frame-callback repaint did not show within {BOUND:?} without motion");
        Ok(())
    }
}

scenario! {
    /// RD-3: commits at every phase of the frame loop all show, the pointer still. The client
    /// repaints in alternating colours at varying delays (0 to 24 ms, so some land just after a
    /// flip, some while the repaint timer is armed, some in a flight) and each must be on screen
    /// within the bound.
    fn rd3_commits_at_every_phase_of_the_frame_loop_show() -> Result<(), Skip> {
        gate()?;
        let s = SessionBuilder::new().start()?;
        let (mut client, window) = open(&s, "rd-phase", &[]);
        let out = output(&s);
        let (x, y) = middle(&window);
        s.ctl().pointer_move(x, y);
        s.ctl().wait_idle();
        let rect = patch(&window, &out);

        let colours = [("ff8000", Rgb(255, 128, 0)), ("0080ff", Rgb(0, 128, 255))];
        let mut slowest = Duration::ZERO;
        for n in 0..80u64 {
            let (text, rgb) = colours[(n % 2) as usize];
            client.send_line(&format!("colour {text}"));
            let took = shows(&s, rect, rgb, BOUND);
            let Some(took) = took else {
                panic!("commit {n} did not show within {BOUND:?}");
            };
            slowest = slowest.max(took);
            // 0..24 ms in steps that do not divide the frame, so the phase drifts.
            std::thread::sleep(Duration::from_millis((n * 7) % 25));
        }
        eprintln!("slowest change to show: {slowest:?}");
        Ok(())
    }
}

scenario! {
    /// RD-4: a commit right after a burst of pointer motion shows: the motion's frames may be in
    /// flight when the commit arrives, and the output goes idle behind them.
    fn rd4_a_commit_after_pointer_motion_shows() -> Result<(), Skip> {
        gate()?;
        let s = SessionBuilder::new().start()?;
        let (mut client, window) = open(&s, "rd-burst", &[]);
        let out = output(&s);
        let (x, y) = middle(&window);
        let rect = patch(&window, &out);
        let colours = [("ff8000", Rgb(255, 128, 0)), ("0080ff", Rgb(0, 128, 255))];
        for n in 0..30u64 {
            for step in 0..(3 + n % 6) {
                s.ctl().pointer_move(x + f64::from(step as u32) * 3.0, y);
                std::thread::sleep(Duration::from_millis(2));
            }
            let (text, rgb) = colours[(n % 2) as usize];
            client.send_line(&format!("colour {text}"));
            assert!(shows(&s, rect, rgb, BOUND).is_some(), "commit {n} after a burst did not show within {BOUND:?}");
            std::thread::sleep(Duration::from_millis((n * 5) % 20));
        }
        Ok(())
    }
}

scenario! {
    /// RD-8: a click answered by a commit that carries a commit-timing timestamp (Mesa's EGL on
    /// Wayland sets one on every swap: Slint and winit windows) shows without the pointer moving.
    /// The commit is held behind a barrier that only a render releases, and a held commit never
    /// reached the code that asks for a render: the window stalled until the pointer moved
    /// (Spectra, a Slint music player).
    fn rd8_a_click_answered_with_a_timed_commit_shows_without_motion() -> Result<(), Skip> {
        gate()?;
        let s = SessionBuilder::new().start()?;
        let (_client, window) = open(&s, "rd-timed", &["--click-colour", "00ff00", "--commit-timing"]);
        let out = output(&s);
        let (x, y) = middle(&window);
        s.ctl().pointer_move(x, y);
        s.ctl().wait_idle();
        let rect = patch(&window, &out);
        assert!(s.readback(OUT, Some(rect)).all_near(Rgb(40, 120, 200), 0), "the window starts blue");

        s.ctl().pointer_button(BTN_LEFT, Press::Pressed);
        let took = shows(&s, rect, Rgb(0, 255, 0), BOUND);
        s.ctl().pointer_button(BTN_LEFT, Press::Released);
        assert!(took.is_some(), "the timed commit did not show within {BOUND:?} without motion");
        Ok(())
    }
}

/// The user's output at its real rate: 3840x2160 at 240 Hz, scale 1.5, HDR.
fn fast_session() -> Result<Session, Skip> {
    SessionBuilder::new()
        .no_outputs()
        .hdr_output(OUT, 3840, 2160, 240)
        .scale(OUT, 1.5)
        .config("[panel.wallpaper]\nenable = false\n\n[outputs.HEADLESS-1]\nhdr = \"on\"\n")
        .start()
}

scenario! {
    /// RD-5: a pointer that keeps moving gets a frame every refresh of a 240 Hz output, not every
    /// second or fourth: the render after a flip starts early enough, by what a render costs, to
    /// be committed before the next vblank. Prints the rate (`--nocapture`).
    fn rd5_a_moving_pointer_is_shown_at_the_refresh_rate() -> Result<(), Skip> {
        gate()?;
        let s = fast_session()?;
        s.park_pointer();
        s.ctl().wait_idle();
        let before = s.ctl().frame_counters(OUT);
        let started = Instant::now();
        let mut step = 0u32;
        while started.elapsed() < Duration::from_secs(2) {
            // A sweep back and forth over the middle of the output, a step every millisecond.
            let t = f64::from(step % 1500) / 1500.0;
            s.ctl().pointer_move(200.0 + 2000.0 * t, 700.0 + 200.0 * (t * std::f64::consts::TAU).sin());
            step += 1;
            std::thread::sleep(Duration::from_millis(1));
        }
        let seconds = started.elapsed().as_secs_f64();
        let after = s.ctl().frame_counters(OUT);
        let rate = (after.presented - before.presented) as f64 / seconds;
        eprintln!("presented {:.0} frames a second for {step} moves", rate);
        // The compositor's own figures for it: the GPU time of the frames and the render's CPU time.
        for line in s.logs_contain("skarn::gpu").iter().chain(&s.logs_contain("skarn::frames")) {
            eprintln!("{line}");
        }
        assert!(rate > 200.0, "a 240 Hz output showed {rate:.0} frames a second under a moving pointer");
        Ok(())
    }
}

/// The bounding box (x0, y0, x1, y1 exclusive) of the pixels of `shown` that differ from the same
/// place in `base`.
fn changed_box(base: &Image, shown: &Image) -> Option<(u32, u32, u32, u32)> {
    assert_eq!((base.width, base.height), (shown.width, shown.height));
    let mut found: Option<(u32, u32, u32, u32)> = None;
    for y in 0..shown.height {
        for x in 0..shown.width {
            if base.pixel(x, y) != shown.pixel(x, y) {
                found = Some(match found {
                    None => (x, y, x + 1, y + 1),
                    Some((x0, y0, x1, y1)) => (x0.min(x), y0.min(y), x1.max(x + 1), y1.max(y + 1)),
                });
            }
        }
    }
    found
}

/// A client's cursor image of `size` px at buffer scale `scale` on a 1.5 output is drawn at its
/// logical size, 36 physical pixels for 24 logical, with the hotspot on the pointer: resampled on
/// the CPU to the physical size, which is what lets it go on the cursor plane.
fn client_cursor_at_scale(hdr: bool, size: u32, scale: i32) -> Result<(), Skip> {
    gate()?;
    let mut builder = SessionBuilder::new().no_outputs();
    builder = if hdr {
        builder.hdr_output(OUT, 1920, 1080, 60)
    } else {
        builder.output(OUT, 1920, 1080, 60)
    };
    let config = if hdr { "\n[outputs.HEADLESS-1]\nhdr = \"on\"\n" } else { "" };
    let s = builder
        .scale(OUT, 1.5)
        .config(&format!("[panel.wallpaper]\nenable = false\n{config}"))
        .start()?;
    let spec = format!("00ff00,{size},{scale}");
    let client = s.solid_window_with("rd-cursor", [40, 120, 200], &["--size", "900x600", "--cursor", &spec]);
    let window = s.wait_window(|w| w.app_id == "rd-cursor" && w.visible);
    s.park_pointer();
    s.ctl().wait_idle();
    let (x, y) = middle(&window);
    let around = LogicalRect::new((x as i32) - 40, (y as i32) - 40, 80, 80);
    let base = s.readback(OUT, Some(around));
    s.ctl().pointer_move(x, y);
    client.wait_json(|line| line["event"] == "cursor-set");
    s.ctl().wait_idle();
    let shown = s.readback(OUT, Some(around));
    let (x0, y0, x1, y1) = changed_box(&base, &shown).expect("the client's cursor did not appear");
    let logical = (size as i32 / scale) as f64;
    let physical = (logical * 1.5).round() as u32;
    assert!(
        x1 - x0 == physical && y1 - y0 == physical,
        "{size} px at scale {scale} drawn {}x{} px, wanted {physical}x{physical} (hdr {hdr})",
        x1 - x0,
        y1 - y0
    );
    // The hotspot is the middle of the image: the pointer is at the middle of the box.
    let (cx, cy) = (f64::from(x0 + x1) / 2.0, f64::from(y0 + y1) / 2.0);
    let (px, py) = ((x - f64::from(around.x)) * 1.5, (y - f64::from(around.y)) * 1.5);
    assert!((cx - px).abs() <= 1.5 && (cy - py).abs() <= 1.5, "centre ({cx}, {cy}), pointer ({px}, {py})");
    Ok(())
}

scenario! {
    /// RD-6: a client's cursor (an X11 program's 24 px at buffer scale 1, a Wayland client's 48 px
    /// at scale 2) is drawn at 36 physical pixels on a 1.5 output with its hotspot on the pointer,
    /// in SDR and in HDR.
    fn rd6_a_clients_cursor_is_drawn_at_the_output_scale() -> Result<(), Skip> {
        client_cursor_at_scale(false, 24, 1)?;
        client_cursor_at_scale(false, 48, 2)?;
        client_cursor_at_scale(true, 24, 1)?;
        client_cursor_at_scale(true, 48, 2)
    }
}

scenario! {
    /// RD-7: a commit that changes nothing on screen still gets its frame callback and its
    /// presentation feedback, the pointer still. A client that paces itself on them (a browser
    /// waits for the feedback of a frame before it draws the next) would otherwise stop until
    /// something else made the output draw, which is the pointer moving.
    fn rd7_a_commit_that_changes_nothing_still_gets_its_feedback() -> Result<(), Skip> {
        gate()?;
        let s = SessionBuilder::new().start()?;
        let (mut client, window) = open(&s, "rd-feedback", &[]);
        let (x, y) = middle(&window);
        s.ctl().pointer_move(x, y);
        s.ctl().wait_idle();
        for round in 0..5 {
            let before = client.json_lines().len();
            client.send_line("feedback");
            let seen = |lines: &[serde_json::Value], what: &str| {
                lines.iter().skip(before).any(|line| line["event"] == what)
            };
            let deadline = Instant::now() + BOUND;
            while Instant::now() < deadline {
                let lines = client.json_lines();
                if seen(&lines, "frame-done") && seen(&lines, "feedback") {
                    break;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            let lines = client.json_lines();
            assert!(seen(&lines, "frame-done"), "round {round}: no frame callback within {BOUND:?} without motion");
            assert!(seen(&lines, "feedback"), "round {round}: no presentation feedback within {BOUND:?} without motion");
            std::thread::sleep(Duration::from_millis(50));
        }
        Ok(())
    }
}
