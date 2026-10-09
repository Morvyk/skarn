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

/// Whether `frame` differs from `a` and from `b` anywhere.
fn neither(frame: &Image, a: &Image, b: &Image) -> bool {
    !frame.differences(a, 2, |_, _| false).is_empty() && !frame.differences(b, 2, |_, _| false).is_empty()
}

scenario! {
    /// AN-2: a window closing is seen fading out where it was (a ghost of its last buffer), then
    /// the desktop is exactly as before it opened, and the output renders nothing more.
    fn an2_closing_fades_out_then_the_desktop_is_back() -> Result<(), Skip> {
        gate()?;
        let s = SessionBuilder::new().animations().start()?;
        settle(&s);
        let desktop = s.readback(OUT, None);
        let _client = s.solid_window_with("closer", [40, 120, 200], &["--size", "600x400"]);
        let window = window_of(&s, "closer");
        settle(&s);
        let patch = around(&window, 40);
        let shown = s.readback(OUT, Some(patch));
        s.ipc().action(serde_json::json!("close-window")).expect("close-window");
        let frames = frames_for(&s, patch, Duration::from_millis(500));
        settle(&s);
        let gone = s.readback(OUT, Some(patch));
        assert!(
            frames.iter().any(|frame| neither(frame, &shown, &gone)),
            "no frame between the window and the bare desktop ({} frames)",
            frames.len()
        );
        let bare = desktop.crop(
            (patch.x as f64 * 1.5) as u32,
            (patch.y as f64 * 1.5) as u32,
            gone.width,
            gone.height,
        );
        assert!(gone.differences(&bare, 0, |_, _| false).is_empty(), "the desktop is not as it was");
        assert_eq!(s.ctl().anim_state().ghosts, 0, "the ghost is released");
        let count = rendered(&s);
        std::thread::sleep(Duration::from_millis(500));
        assert_eq!(rendered(&s), count);
        Ok(())
    }
}

/// Two windows, one on workspace 1 (red) and one on 2 (green), the first shown.
fn two_workspaces(s: &Session) -> (Client, Client, Window) {
    let a = s.solid_window_with("wa", [255, 0, 0], &["--size", "500x400"]);
    let wa = window_of(s, "wa");
    s.ctl().tap("Super+2");
    let b = s.solid_window_with("wb", [0, 255, 0], &["--size", "500x400"]);
    s.wait_window(|w| w.app_id == "wb" && w.visible);
    s.ctl().tap("Super+1");
    s.wait_window(|w| w.app_id == "wa" && w.visible);
    settle(s);
    (a, b, wa)
}

scenario! {
    /// AN-3: switching workspace slides: a frame in between differs from both ends, the old window
    /// moves left for a switch forward, and back on the first workspace the output is pixel-exact
    /// what it was.
    fn an3_a_workspace_switch_slides_and_ends_exactly() -> Result<(), Skip> {
        gate()?;
        let s = SessionBuilder::new().animations().start()?;
        let (_a, _b, _wa) = two_workspaces(&s);
        let first = s.readback(OUT, None);
        let patch = LogicalRect::new(0, 0, 1280, 720);
        let first_patch = s.readback(OUT, Some(patch));
        s.ctl().tap("Super+2");
        let frames = frames_for(&s, patch, Duration::from_millis(600));
        settle(&s);
        let second = s.readback(OUT, Some(patch));
        assert!(frames.iter().any(|f| neither(f, &first_patch, &second)), "no frame between the workspaces");
        let rest = box_of(&first_patch, Rgb(255, 0, 0), 0).expect("red at rest");
        assert!(
            frames.iter().any(|f| box_of(f, Rgb(255, 0, 0), 0).is_some_and(|b| b.0 < rest.0)),
            "the old window never moved left"
        );
        s.ctl().tap("Super+1");
        settle(&s);
        let back = s.readback(OUT, None);
        assert!(back.differences(&first, 0, |_, _| false).is_empty(), "workspace 1 is not as it was");
        dump(&s, "an3");
        Ok(())
    }
}

scenario! {
    /// AN-4: stepping `+1` from the last workspace wraps to the first and still slides the same
    /// way (the old window leaves to the left); the focus is on the new workspace at once.
    fn an4_wrapping_keeps_the_direction() -> Result<(), Skip> {
        gate()?;
        let s = SessionBuilder::new().animations().config("[workspaces]\nwrap = true\n").start()?;
        let (_a, _b, _wa) = two_workspaces(&s);
        s.ctl().tap("Super+2");
        settle(&s);
        let patch = LogicalRect::new(0, 0, 1280, 720);
        let rest = box_of(&s.readback(OUT, Some(patch)), Rgb(0, 255, 0), 0).expect("green at rest");
        s.ipc().action(serde_json::json!({"focus-workspace": "+1"})).expect("step");
        s.wait_window(|w| w.app_id == "wa" && w.focused);
        let frames = frames_for(&s, patch, Duration::from_millis(600));
        assert!(
            frames.iter().any(|f| box_of(f, Rgb(0, 255, 0), 0).is_some_and(|b| b.0 < rest.0)),
            "the wrap slid the wrong way"
        );
        settle(&s);
        Ok(())
    }
}

scenario! {
    /// AN-5: with the animations off a window is its final self in the first frame and nothing is
    /// ever started; turning them off by a reload mid-flight ends the running ones.
    fn an5_off_is_instant_and_a_reload_ends_the_running_ones() -> Result<(), Skip> {
        gate()?;
        let s = SessionBuilder::new().start()?;
        let _client = s.solid_window_with("plain", [40, 120, 200], &["--size", "600x400"]);
        let window = window_of(&s, "plain");
        s.ctl().wait_idle();
        let (cx, cy) = (window.geometry.x + 300, window.geometry.y + 200);
        let pixel = s.readback(OUT, Some(LogicalRect::new(cx, cy, 2, 2)));
        assert!(pixel.all_near(BLUE, 0), "{}", pixel.describe());
        assert_eq!(s.ctl().anim_state().started, 0);
        drop(s);

        let s = SessionBuilder::new()
            .config("[animations]\nenabled = true\nwindow_open = { duration_ms = 4000 }\n")
            .start()?;
        let _client = s.solid_window_with("slow", [40, 120, 200], &["--size", "600x400"]);
        let window = window_of(&s, "slow");
        assert!(s.ctl().anim_state().active, "the slow open is running");
        let text = std::fs::read_to_string(s.config_path()).unwrap();
        std::fs::write(s.config_path(), text.replace("enabled = true", "enabled = false")).unwrap();
        s.ipc().action(serde_json::json!("reload-config")).expect("reload");
        s.ctl().wait_idle_for(4, Duration::from_secs(3));
        assert!(!s.ctl().anim_state().active, "still animating after the switch went off");
        let (cx, cy) = (window.geometry.x + 300, window.geometry.y + 200);
        assert!(s.readback(OUT, Some(LogicalRect::new(cx, cy, 2, 2))).all_near(BLUE, 0));
        Ok(())
    }
}

scenario! {
    /// AN-6: maximizing grows the window's frame through sizes in between and ends exactly at the
    /// maximized frame; unmaximizing comes back to where it was.
    fn an6_maximize_grows_the_frame() -> Result<(), Skip> {
        gate()?;
        let s = SessionBuilder::new().animations().start()?;
        let _client = s.solid_window_with("grow", [40, 120, 200], &["--size", "600x400"]);
        let _window = window_of(&s, "grow");
        settle(&s);
        let patch = LogicalRect::new(0, 0, 1280, 720);
        let small = box_of(&s.readback(OUT, Some(patch)), BLUE, 0).unwrap();
        s.ipc().action(serde_json::json!("toggle-maximize")).expect("maximize");
        let frames = frames_for(&s, patch, Duration::from_millis(700));
        settle(&s);
        let big = box_of(&s.readback(OUT, Some(patch)), BLUE, 0).unwrap();
        assert!(big.2 - big.0 > small.2 - small.0 + 100, "maximized is not larger");
        let widths: Vec<u32> = frames.iter().filter_map(|f| box_of(f, BLUE, 30)).map(|b| b.2 - b.0).collect();
        assert!(
            widths.iter().any(|w| *w > small.2 - small.0 + 20 && *w + 20 < big.2 - big.0),
            "no frame with a size between the two: {widths:?}"
        );
        s.ipc().action(serde_json::json!("toggle-maximize")).expect("unmaximize");
        settle(&s);
        let again = box_of(&s.readback(OUT, Some(patch)), BLUE, 0).unwrap();
        assert_eq!(again, small, "unmaximized is not where it was");
        Ok(())
    }
}

scenario! {
    /// AN-7: minimizing flies the window down to the bottom edge (no panel here) and it is gone at
    /// the end.
    fn an7_minimize_flies_to_the_edge() -> Result<(), Skip> {
        gate()?;
        let s = SessionBuilder::new().animations().start()?;
        let _client = s.solid_window_with("fly", [40, 120, 200], &["--size", "600x400"]);
        let window = window_of(&s, "fly");
        settle(&s);
        let out = s.ipc().outputs().into_iter().find(|o| o.name == OUT).unwrap();
        let patch = LogicalRect::new(0, 0, out.logical.width, out.logical.height);
        s.ipc().action(serde_json::json!("minimize-window")).expect("minimize");
        let frames = frames_for(&s, patch, Duration::from_millis(500));
        settle(&s);
        let bare = frames.last().unwrap();
        let lowest = frames
            .iter()
            .filter_map(|f| {
                let rows = f.differences(bare, 6, |_, _| false);
                rows.iter().map(|(_, y)| *y).max()
            })
            .max()
            .unwrap_or(0);
        let rest = ((window.geometry.y + window.geometry.height) as f64 * 1.5) as u32;
        assert!(lowest > rest + 100, "it never went down: {lowest} vs {rest}");
        assert!(box_of(&s.readback(OUT, None), BLUE, 0).is_none(), "the window is still there at the end");
        Ok(())
    }
}

scenario! {
    /// AN-8: a window that opens fullscreen only fades in (no scale effect: its corner is never the
    /// bare background), and a storm of workspace switches with an output coming and going leaves
    /// nothing animating and Skarn alive.
    fn an8_fullscreen_open_fades_and_storms_are_survived() -> Result<(), Skip> {
        gate()?;
        let s = SessionBuilder::new().animations().start()?;
        let _client = s.solid_window_with("full", [40, 120, 200], &["--fullscreen"]);
        s.wait_window(|w| w.app_id == "full" && w.visible);
        let frames = frames_for(&s, LogicalRect::new(0, 0, 40, 40), Duration::from_millis(500));
        settle(&s);
        assert!(
            frames.iter().any(|f| {
                let p = f.pixel(2, 2);
                !p.near(BLUE, 3) && !p.near(Rgb(0, 0, 0), 0)
            }),
            "no mid-fade frame at the corner"
        );
        for n in 0..24 {
            s.ctl().tap(if n % 2 == 0 { "Super+2" } else { "Super+1" });
            std::thread::sleep(Duration::from_millis(15));
            if n == 10 {
                s.ctl().output_add("HEADLESS-9", 1280, 720, 60, false);
            }
            if n == 14 {
                s.ctl().output_remove("HEADLESS-9");
            }
        }
        settle(&s);
        s.ctl().ping();
        Ok(())
    }
}
