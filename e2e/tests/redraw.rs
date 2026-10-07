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
            s.ctl().pointer_move(200.0 + 2000.0 * t, 700.0 + 200.0 * (t * 6.28).sin());
            step += 1;
            std::thread::sleep(Duration::from_millis(1));
        }
        let seconds = started.elapsed().as_secs_f64();
        let after = s.ctl().frame_counters(OUT);
        let rate = (after.presented - before.presented) as f64 / seconds;
        eprintln!("presented {:.0} frames a second for {step} moves", rate);
        assert!(rate > 200.0, "a 240 Hz output showed {rate:.0} frames a second under a moving pointer");
        Ok(())
    }
}
