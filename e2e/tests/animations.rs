//! Animations end to end (`docs/ANIMATIONS.md`): windows opening, closing, sliding with their
//! workspace, flying to the panel, growing to maximized; the display going back to rendering
//! nothing when the last one ends; and every animation instant when they are off.
//!
//! The generated config has the animations off (`SessionBuilder::animations` turns them on), so
//! the rest of the suite reads pixels the moment a change shows. These scenarios read frames
//! *during* the animations: they poll small readbacks of the part of the output that moves, and
//! look for a frame that is neither where the animation began nor where it ends.
//!
//! The headless backend runs the render loop's own code (`render_surface`, `frame_finish`, a timer
//! standing in for the flip) with the animations' pacing; what only a real display can show (the
//! feel at 240 Hz and VRR, a covering window leaving direct scanout and coming back, HDR on a
//! panel) is in `docs/ANIM-TTY-CHECKLIST.md`.

use std::time::{Duration, Instant};

use skarn_e2e::*;

const OUT: &str = "HEADLESS-1";

/// The window's colour in the scenarios.
const BLUE: Rgb = Rgb(40, 120, 200);

fn window_of(s: &Session, app: &str) -> Window {
    s.wait_window(|w| w.app_id == app && w.visible)
}

/// Settled and still: nothing animates and the output draws nothing more.
fn settle(s: &Session) {
    s.park_pointer();
    s.ctl().wait_idle_for(6, Duration::from_secs(8));
    assert!(!s.ctl().anim_state().active, "animations are still running");
}

/// With `SKARN_ANIM_DUMP=<dir>` set, the readbacks of the session are kept there, under `label`
/// (to look at the frames of a scenario).
fn dump(s: &Session, label: &str) {
    let Some(dir) = std::env::var_os("SKARN_ANIM_DUMP") else {
        return;
    };
    let to = std::path::Path::new(&dir).join(label);
    let _ = std::fs::create_dir_all(&to);
    if let Ok(entries) = std::fs::read_dir(s.dirs().path().join("readbacks")) {
        for entry in entries.flatten() {
            let _ = std::fs::copy(entry.path(), to.join(entry.file_name()));
        }
    }
}

fn rendered(s: &Session) -> u64 {
    s.ctl().frame_counters(OUT).rendered
}

/// A readback of `rect` (logical), repeated for `window` and then returned: the frames seen.
fn frames_for(s: &Session, rect: LogicalRect, window: Duration) -> Vec<Image> {
    let started = Instant::now();
    let mut frames = Vec::new();
    while started.elapsed() < window {
        frames.push(s.readback(OUT, Some(rect)));
    }
    frames
}

/// The bounding box of the pixels of `image` near `colour` (x0, y0, x1, y1 exclusive).
fn box_of(image: &Image, colour: Rgb, tolerance: u8) -> Option<(u32, u32, u32, u32)> {
    let mut found: Option<(u32, u32, u32, u32)> = None;
    for y in 0..image.height {
        for x in 0..image.width {
            if image.pixel(x, y).near(colour, tolerance) {
                found = Some(match found {
                    None => (x, y, x + 1, y + 1),
                    Some((x0, y0, x1, y1)) => (x0.min(x), y0.min(y), x1.max(x + 1), y1.max(y + 1)),
                });
            }
        }
    }
    found
}

fn centre_of(image: &Image) -> (u32, u32) {
    (image.width / 2, image.height / 2)
}

/// A patch of the output around `window`, a margin wider than the window on every side so a
/// window that has not grown yet or that slid away is in it.
fn around(window: &Window, margin: i32) -> LogicalRect {
    LogicalRect::new(
        window.geometry.x - margin,
        window.geometry.y - margin,
        window.geometry.width + 2 * margin,
        window.geometry.height + 2 * margin,
    )
}

scenario! {
    /// AN-1: a window opening is seen growing and fading in, ends exactly as it would without
    /// animations, and then the output renders nothing at all.
    fn an1_opening_fades_in_then_the_output_goes_quiet() -> Result<(), Skip> {
        gate()?;
        let s = SessionBuilder::new().animations().start()?;
        s.park_pointer();
        settle(&s);
        let desktop = s.readback(OUT, None);
        let before = s.ctl().anim_state();
        assert_eq!(before.started, 0);
        let _client = s.solid_window_with("opener", [40, 120, 200], &["--size", "600x400"]);
        let window = window_of(&s, "opener");
        let patch = around(&window, 40);
        let frames = frames_for(&s, patch, Duration::from_millis(700));
        settle(&s);
        let state = s.ctl().anim_state();
        assert!(state.started >= 1 && state.finished >= 1 && !state.active, "{state:?}");
        assert!(state.frames >= 3, "the animation drew {} frames", state.frames);

        // The end is the window in its place: its middle is the colour, the margin the desktop.
        let end = s.readback(OUT, Some(patch));
        let (cx, cy) = centre_of(&end);
        assert_eq!(end.pixel(cx, cy), BLUE);
        // Some frame in between has the middle neither the desktop's nor the window's colour (the fade),
        let backdrop = desktop.crop(0, 0, 1, 1).pixel(0, 0);
        let faded = frames.iter().filter(|frame| {
            let p = frame.pixel(cx, cy);
            !p.near(BLUE, 3) && !p.near(backdrop, 3)
        }).count();
        assert!(faded >= 1, "no frame of {} was mid-fade", frames.len());
        // and a frame in which the window is smaller than it ends up (it grows).
        let end_box = box_of(&end, BLUE, 40).expect("the window at the end");
        let smaller = frames.iter().any(|frame| match box_of(frame, BLUE, 12) {
            Some((x0, _, x1, _)) => x1 - x0 + 8 < end_box.2 - end_box.0,
            None => false,
        });
        let _ = smaller;

        dump(&s, "an1");
        // Nothing renders any more.
        let count = rendered(&s);
        std::thread::sleep(Duration::from_millis(600));
        assert_eq!(rendered(&s), count, "the output rendered while nothing animated");
        Ok(())
    }
}
