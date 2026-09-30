//! Damage and frame accounting end to end (DMG.1): what an idle session, the pointer, a client
//! that changes a little, a window drag and a fullscreen window cost, counted by Skarn itself
//! (`damage-stats`, `src/backend/damage.rs`) on the real Vulkan renderer of the headless backend.
//!
//! Every scenario runs on the user's output, 3840x2160 at scale 1.5, unless it says otherwise.
//! The headless backend has no planes, so the pointer is the software cursor here: the figures for
//! the primary plane are those of a compositor that has to draw it. What a real KMS device does
//! with the cursor plane is the user's to check with the `skarn::damage` log (docs/ARCHITECTURE.md,
//! "Damage and frame accounting").
//!
//! The `matrix_*` scenarios print the table of the whole matrix (run with `--nocapture`); the others
//! assert one guarantee each.

use std::time::{Duration, Instant};

use skarn_e2e::testctl::{BTN_LEFT, OutputDamage, Press};
use skarn_e2e::*;

const OUT: &str = "HEADLESS-1";

/// The user's output: 3840x2160 (2560x1440 logical at 1.5).
const WIDTH: i32 = 3840;
const HEIGHT: i32 = 2160;

/// A session on one output of the given kind.
fn session(hdr: bool, scale: f64, panel: bool) -> Result<Session, Skip> {
    let mut builder = SessionBuilder::new().no_outputs();
    builder = if hdr {
        builder.hdr_output(OUT, WIDTH, HEIGHT, 60)
    } else {
        builder.output(OUT, WIDTH, HEIGHT, 60)
    };
    if scale != 1.0 {
        builder = builder.scale(OUT, scale);
    }
    let mut config = String::from("[panel.wallpaper]\nenable = false\n");
    if hdr {
        config.push_str("\n[outputs.HEADLESS-1]\nhdr = \"on\"\n");
    }
    if panel {
        builder = builder.panel();
    }
    builder.config(&config).start()
}

/// Skarn's CPU time (ticks) over all its threads and the voluntary context switches of its main
/// thread, which runs the event loop (each is one return from a wait: one wakeup of the loop). The
/// NVIDIA driver's helper threads wake about a hundred times a second whatever Skarn does, which
/// is why the others are not counted.
fn process_load(pid: u32) -> (u64, u64) {
    let mut ticks = 0;
    let mut wakeups = 0;
    let Ok(tasks) = std::fs::read_dir(format!("/proc/{pid}/task")) else {
        return (0, 0);
    };
    for task in tasks.flatten() {
        let path = task.path();
        if let Ok(stat) = std::fs::read_to_string(path.join("stat")) {
            // The fields after the command's closing parenthesis; utime and stime are the 12th and
            // 13th of them.
            if let Some(rest) = stat.rsplit_once(')').map(|(_, rest)| rest) {
                let fields: Vec<&str> = rest.split_whitespace().collect();
                let field = |at: usize| fields.get(at).and_then(|f| f.parse::<u64>().ok()).unwrap_or(0);
                ticks += field(11) + field(12);
            }
        }
        if task.file_name().to_string_lossy() != pid.to_string() {
            continue;
        }
        if let Ok(status) = std::fs::read_to_string(path.join("status")) {
            for line in status.lines() {
                if let Some(count) = line.strip_prefix("voluntary_ctxt_switches:") {
                    wakeups += count.trim().parse::<u64>().unwrap_or(0);
                }
            }
        }
    }
    (ticks, wakeups)
}

/// Voluntary context switches per thread of `pid`, by `tid comm`.
fn thread_wakeups(pid: u32) -> std::collections::BTreeMap<String, u64> {
    let mut found = std::collections::BTreeMap::new();
    let Ok(tasks) = std::fs::read_dir(format!("/proc/{pid}/task")) else {
        return found;
    };
    for task in tasks.flatten() {
        let path = task.path();
        let comm = std::fs::read_to_string(path.join("comm")).unwrap_or_default();
        let count = std::fs::read_to_string(path.join("status"))
            .unwrap_or_default()
            .lines()
            .find_map(|line| {
                line.strip_prefix("voluntary_ctxt_switches:")
                    .and_then(|c| c.trim().parse::<u64>().ok())
            })
            .unwrap_or(0);
        found.insert(format!("{} {}", task.file_name().to_string_lossy(), comm.trim()), count);
    }
    found
}

/// One measured scenario.
struct Row {
    label: String,
    damage: OutputDamage,
    /// Skarn's CPU ticks and wakeups over it.
    load: (u64, u64),
}

impl Row {
    /// The mean painted area of a frame that painted, as a fraction of the output.
    fn mean_fraction(&self) -> f64 {
        self.damage.damage_px_total as f64
            / self.damage.primary_frames.max(1) as f64
            / self.damage.output_px.max(1) as f64
    }

    fn max_fraction(&self) -> f64 {
        self.damage.damage_px_max as f64 / self.damage.output_px.max(1) as f64
    }

    /// What the scissors covered in a frame that painted, on average, as a fraction of the output.
    fn mean_scissored(&self) -> f64 {
        self.damage.scissored_total.total.area as f64
            / self.damage.primary_frames.max(1) as f64
            / self.damage.output_px.max(1) as f64
    }
}

/// Runs `f` between two quiet points and returns what it cost.
fn measure(s: &Session, label: &str, f: impl FnOnce()) -> Row {
    let ctl = s.ctl();
    ctl.wait_idle();
    // Nothing of what came before may still be counted.
    std::thread::sleep(Duration::from_millis(100));
    ctl.wait_idle();
    let _ = ctl.damage_stats_reset();
    let before = process_load(s.pid());
    f();
    ctl.wait_idle();
    let after = process_load(s.pid());
    let stats = ctl.damage_stats();
    Row {
        label: label.to_owned(),
        damage: stats.of(OUT).clone(),
        load: (after.0 - before.0, after.1 - before.1),
    }
}

/// The header of the table.
fn header(title: &str) {
    eprintln!("\n== {title}");
    eprintln!(
        "{:<26} {:>6} {:>6} {:>6} {:>5} {:>5} {:>5} {:>9} {:>9} {:>9} {:>6} {:>6}",
        "scenario",
        "renders",
        "frames",
        "empty",
        "prim",
        "plane",
        "scan",
        "mean dmg%",
        "max dmg%",
        "scissor%",
        "ticks",
        "wakes"
    );
}

/// One line of the table.
fn print(row: &Row) {
    let d = &row.damage;
    eprintln!(
        "{:<26} {:>6} {:>6} {:>6} {:>5} {:>5} {:>5} {:>9.4} {:>9.4} {:>9.4} {:>6} {:>6}",
        row.label,
        d.renders,
        d.frames_rendered,
        d.empty_frames,
        d.primary_frames,
        d.plane_only_frames,
        d.scanout_frames,
        row.mean_fraction() * 100.0,
        row.max_fraction() * 100.0,
        row.mean_scissored() * 100.0,
        row.load.0,
        row.load.1,
    );
}

/// The pointer along the segment from `from` to `to` (global logical) in `steps` moves, a few
/// milliseconds apart as a mouse's events come.
fn sweep(s: &Session, from: (f64, f64), to: (f64, f64), steps: u32) {
    for step in 0..=steps {
        let t = f64::from(step) / f64::from(steps);
        s.ctl()
            .pointer_move(from.0 + (to.0 - from.0) * t, from.1 + (to.1 - from.1) * t);
        std::thread::sleep(Duration::from_millis(4));
    }
}

/// A window of `app_id` mapped and settled, its rectangles known.
fn open(s: &Session, app_id: &str, options: &[&str]) -> (Client, Window) {
    let client = s.solid_window_with(app_id, [40, 120, 200], options);
    let window = s.wait_window(|w| w.app_id == app_id && w.visible);
    s.ctl().wait_idle();
    (client, window)
}

/// The output's logical size.
fn logical(scale: f64) -> (f64, f64) {
    (f64::from(WIDTH) / scale, f64::from(HEIGHT) / scale)
}

/// The whole matrix on one kind of session.
fn matrix(title: &str, hdr: bool, scale: f64, panel: bool) -> Result<(), Skip> {
    gate()?;
    let s = session(hdr, scale, panel)?;
    let (lw, lh) = logical(scale);
    let mut rows = Vec::new();
    s.park_pointer();
    s.ctl().wait_idle();

    rows.push(measure(&s, "idle 5 s", || std::thread::sleep(Duration::from_secs(5))));
    rows.push(measure(&s, "pointer, empty desktop", || {
        sweep(&s, (200.0, lh / 2.0), (lw - 200.0, lh / 2.0), 120)
    }));
    if panel {
        let (layout, bar) = {
            let layout = s.panel_layout(OUT);
            let bar = layout.bar.expect("the panel shows no bar");
            (layout, bar)
        };
        let _ = layout;
        let y = f64::from(bar.y) + f64::from(bar.height) / 2.0;
        rows.push(measure(&s, "pointer, along the bar", || {
            sweep(
                &s,
                (f64::from(bar.x) + 10.0, y),
                (f64::from(bar.x + bar.width) - 10.0, y),
                120,
            )
        }));
    }
    let (mut client, window) = open(&s, "dmg-a", &["--size", "800x600"]);
    let g = window.geometry;
    let f = window.frame;
    rows.push(measure(&s, "pointer, over the window", || {
        sweep(
            &s,
            (f64::from(g.x) + 20.0, f64::from(g.y) + 300.0),
            (f64::from(g.x + g.width) - 20.0, f64::from(g.y) + 300.0),
            120,
        )
    }));
    let title_y = f64::from(f.y) + f64::from(g.y - f.y) / 2.0;
    rows.push(measure(&s, "pointer, over the titlebar", || {
        sweep(
            &s,
            (f64::from(f.x) + 4.0, title_y),
            (f64::from(f.x + f.width) - 4.0, title_y),
            120,
        )
    }));
    rows.push(measure(&s, "pointer, across the border", || {
        sweep(
            &s,
            (f64::from(f.x) - 40.0, f64::from(g.y) + 200.0),
            (f64::from(g.x) + 40.0, f64::from(g.y) + 200.0),
            80,
        )
    }));
    rows.push(measure(&s, "client patch 16x16 x40", || {
        for n in 0..40u32 {
            client.send_line(&format!(
                "patch {} {} 16x16 {:02x}{:02x}00",
                20 + n * 8,
                20 + n * 4,
                n * 6,
                255 - n * 6
            ));
            std::thread::sleep(Duration::from_millis(30));
        }
    }));
    rows.push(measure(&s, "window drag 40 steps", || {
        let (x, y) = (f64::from(f.x) + f64::from(f.width) / 2.0, title_y);
        s.ctl().pointer_move(x, y);
        s.ctl().pointer_button(BTN_LEFT, Press::Pressed);
        for n in 1..=40 {
            s.ctl().pointer_move(x + f64::from(n) * 5.0, y + f64::from(n) * 3.0);
            std::thread::sleep(Duration::from_millis(8));
        }
        s.ctl().pointer_button(BTN_LEFT, Press::Released);
    }));
    let (_second, second_window) = open(&s, "dmg-b", &["--size", "500x400"]);
    let second = second_window.geometry;
    rows.push(measure(&s, "focus a, then b", || {
        let a = window_now(&s, "dmg-a").geometry;
        s.ctl().click(f64::from(a.x) + 40.0, f64::from(a.y) + 40.0);
        std::thread::sleep(Duration::from_millis(300));
        s.ctl().click(f64::from(second.x) + 40.0, f64::from(second.y) + 40.0);
    }));
    client.terminate();
    let _ = second_window;
    let (_full, _) = open(&s, "dmg-full", &["--fullscreen"]);
    rows.push(measure(&s, "fullscreen, idle 3 s", || {
        std::thread::sleep(Duration::from_secs(3))
    }));
    rows.push(measure(&s, "fullscreen, pointer", || {
        sweep(&s, (200.0, lh / 2.0), (lw - 200.0, lh / 2.0), 120)
    }));

    header(title);
    for row in &rows {
        print(row);
    }
    Ok(())
}

/// The window of `app_id` as Skarn lists it now.
fn window_now(s: &Session, app_id: &str) -> Window {
    s.wait_window(|w| w.app_id == app_id)
}

scenario! {
    /// The matrix on the user's output, SDR, no panel.
    fn matrix_sdr_scale_1_5() -> Result<(), Skip> {
        matrix("SDR, scale 1.5, no panel", false, 1.5, false)
    }

    /// The matrix on the user's output with the panel.
    fn matrix_sdr_scale_1_5_panel() -> Result<(), Skip> {
        matrix("SDR, scale 1.5, panel", false, 1.5, true)
    }

    /// The matrix with HDR on and the panel.
    fn matrix_hdr_scale_1_5_panel() -> Result<(), Skip> {
        matrix("HDR (PQ), scale 1.5, panel", true, 1.5, true)
    }

    /// The matrix at scale 1, no panel.
    fn matrix_sdr_scale_1() -> Result<(), Skip> {
        matrix("SDR, scale 1, no panel", false, 1.0, false)
    }
}

scenario! {
    /// Diagnostic: what an idle Skarn logs at trace level over 5 s (each line is a wakeup's cause).
    fn diag_idle_log() -> Result<(), Skip> {
        gate()?;
        let mut builder = SessionBuilder::new().skarn_env("RUST_LOG", "trace").config("[panel.wallpaper]\nenable = false\n");
        if std::env::var_os("DMG_PANEL").is_some() {
            builder = builder.panel();
        }
        let s = builder.start()?;
        s.park_pointer();
        s.ctl().wait_idle();
        std::thread::sleep(Duration::from_millis(1500));
        let before = s.log().lines().count();
        let (t0, w0) = process_load(s.pid());
        std::thread::sleep(Duration::from_secs(5));
        let (t1, w1) = process_load(s.pid());
        let log = s.log();
        eprintln!("idle 5 s: {} ticks, {} wakeups", t1 - t0, w1 - w0);
        for line in log.lines().skip(before) {
            eprintln!("idle log: {line}");
        }
        Ok(())
    }
}

scenario! {
    /// Diagnostic: which thread of an idle Skarn wakes, over 4 s.
    fn diag_idle_threads() -> Result<(), Skip> {
        gate()?;
        let s = session(false, 1.5, false)?;
        s.park_pointer();
        s.ctl().wait_idle();
        std::thread::sleep(Duration::from_millis(500));
        let before = thread_wakeups(s.pid());
        std::thread::sleep(Duration::from_secs(4));
        let after = thread_wakeups(s.pid());
        for (thread, count) in &after {
            let delta = count - before.get(thread).copied().unwrap_or(0);
            eprintln!("idle wakeups {thread}: {delta} in 4 s");
        }
        // For a debugger: `DMG_HOLD=<seconds>` keeps the session up and prints its pid.
        if let Some(hold) = std::env::var("DMG_HOLD").ok().and_then(|v| v.parse::<u64>().ok()) {
            eprintln!("holding skarn pid {} for {hold} s", s.pid());
            std::thread::sleep(Duration::from_secs(hold));
        }
        Ok(())
    }
}

// ---- the guarantees ------------------------------------------------------------------------

/// The physical size of the pointer's image: the default theme's 24 px at the output's scale.
fn cursor_px(scale: f64) -> u64 {
    (24.0 * scale).ceil() as u64
}

/// The most a frame in which only the pointer moved may paint: its old and its new rectangle, each
/// with two pixels of slack for the rounding of the position.
fn cursor_pair(scale: f64) -> u64 {
    2 * (cursor_px(scale) + 2).pow(2)
}

/// Waits until no render was counted for `quiet` (a panel session settling: icons, the first
/// samples), and zeroes the counters.
fn settle(s: &Session, quiet: Duration) {
    s.ctl().wait_idle();
    let mut last = s.ctl().damage_stats().of(OUT).renders;
    let mut since = Instant::now();
    let deadline = Instant::now() + Duration::from_secs(30);
    while since.elapsed() < quiet {
        assert!(Instant::now() < deadline, "the session did not settle in 30 s");
        std::thread::sleep(Duration::from_millis(100));
        let now = s.ctl().damage_stats().of(OUT).renders;
        if now != last {
            since = Instant::now();
            last = now;
        }
    }
    let _ = s.ctl().damage_stats_reset();
}

/// Asserts that the frames of `row` painted the pointer's old and new place and nothing else.
fn assert_only_the_pointer(row: &Row, scale: f64) {
    let d = &row.damage;
    eprintln!(
        "{}: {} frames, max {} px (pointer pair {} px), scissored max {} px",
        row.label,
        d.frames_rendered,
        d.damage_px_max,
        cursor_pair(scale),
        d.scissored_px_max
    );
    assert!(d.frames_rendered > 0, "{}: the pointer drew no frame", row.label);
    assert!(
        d.damage_px_max <= cursor_pair(scale),
        "{}: a frame painted {} px, more than the pointer's old and new place ({} px): {:?}",
        row.label,
        d.damage_px_max,
        cursor_pair(scale),
        d.last_rects
    );
    // What the GPU was asked to cover: the damage, with a layer or two under the pointer (the
    // clear, a window, its shadow).
    assert!(
        d.scissored_total.total.area <= 4 * d.damage_px_total,
        "{}: the scissors covered {} px for {} px of damage",
        row.label,
        d.scissored_total.total.area,
        d.damage_px_total
    );
    assert_eq!(d.empty_frames, 0, "{}: renders that found nothing to draw", row.label);
}

scenario! {
    /// DMG-1: an idle session renders nothing, flips nothing and wakes nothing: over 5 s with the
    /// panel (its clock frozen: the minute is PN-44's) and a window, no render, no flip, no
    /// frame, and the event loop returns from its wait at most twice (nothing of the IPC's, the
    /// panel's or the pointer's runs on a timer while they have nothing to do).
    fn dmg1_an_idle_session_does_nothing() -> Result<(), Skip> {
        gate()?;
        let s = session(false, 1.5, true)?;
        s.set_wall_clock(WallClockSet::at(1_790_517_910_000).frozen());
        s.park_pointer();
        let (_window, _) = open(&s, "dmg-idle", &["--size", "640x480"]);
        settle(&s, Duration::from_millis(1500));
        let before = process_load(s.pid());
        std::thread::sleep(Duration::from_secs(5));
        let after = process_load(s.pid());
        let d = s.ctl().damage_stats().of(OUT).clone();
        eprintln!("idle 5 s: {:?}, ticks {}, wakeups {}", d.wakeups, after.0 - before.0, after.1 - before.1);
        assert_eq!(d.renders, 0, "renders while idle");
        assert_eq!(d.frames_rendered, 0, "frames while idle");
        assert_eq!(d.wakeups.flip, 0, "flips while idle");
        assert_eq!(d.damage_px_total, 0, "damage while idle");
        assert!(after.1 - before.1 <= 2, "the event loop woke {} times in 5 s", after.1 - before.1);
        Ok(())
    }
}

scenario! {
    /// DMG-2: the pointer over an empty desktop, over a window, across its titlebar and its border
    /// paints its old and new rectangle and nothing else (the software cursor: what the fallback
    /// path costs), at scale 1.5 and at scale 1.
    fn dmg2_the_pointer_paints_only_itself() -> Result<(), Skip> {
        gate()?;
        for scale in [1.5, 1.0] {
            let s = session(false, scale, false)?;
            let (lw, lh) = logical(scale);
            s.park_pointer();
            let empty = measure(&s, "pointer, empty desktop", || {
                sweep(&s, (200.0, lh / 2.0), (lw - 200.0, lh / 2.0), 100)
            });
            assert_only_the_pointer(&empty, scale);
            let (_client, window) = open(&s, "dmg-a", &["--size", "800x600"]);
            let (g, f) = (window.geometry, window.frame);
            let over = measure(&s, "pointer, over the window", || {
                let y = f64::from(g.y) + 300.0;
                sweep(&s, (f64::from(g.x) + 20.0, y), (f64::from(g.x + g.width) - 20.0, y), 100)
            });
            assert_only_the_pointer(&over, scale);
            let title_y = f64::from(f.y) + f64::from(g.y - f.y) / 2.0;
            let title = measure(&s, "pointer, over the titlebar", || {
                sweep(&s, (f64::from(f.x) + 4.0, title_y), (f64::from(f.x + f.width) - 4.0, title_y), 100)
            });
            // The titlebar's buttons may light up under it: a few small rectangles more.
            assert!(
                title.damage.damage_px_max <= cursor_pair(scale) + 3 * 40 * 40,
                "titlebar: {:?}",
                title.damage.last_rects
            );
            let border = measure(&s, "pointer, across the border", || {
                let y = f64::from(g.y) + 200.0;
                sweep(&s, (f64::from(f.x) - 40.0, y), (f64::from(g.x) + 40.0, y), 80)
            });
            assert_only_the_pointer(&border, scale);
        }
        Ok(())
    }
}

scenario! {
    /// DMG-3: a client that changes 16x16 pixels of its window paints those and no more, one frame
    /// a commit, none for nothing: each of 40 commits is one frame whose damage is the patch (in
    /// physical pixels), and no render after a flip finds nothing to draw. One pixel of damage
    /// covers about one pixel of scissors, in SDR and in HDR alike.
    fn dmg3_a_small_client_change_paints_only_itself() -> Result<(), Skip> {
        gate()?;
        for (scale, hdr) in [(1.5, false), (1.0, true)] {
            let s = session(hdr, scale, false)?;
            s.park_pointer();
            let (mut client, _window) = open(&s, "dmg-patch", &["--size", "800x600"]);
            let row = measure(&s, "client patch 16x16 x40", || {
                for n in 0..40u32 {
                    client.send_line(&format!("patch {} {} 16x16 {:02x}{:02x}00", 20 + n * 8, 20 + n * 4, n * 6, 255 - n * 6));
                    std::thread::sleep(Duration::from_millis(30));
                }
            });
            let d = &row.damage;
            let side = (16.0 * scale).ceil() as u64 + 2;
            eprintln!(
                "hdr {hdr} scale {scale}: {} frames, max {} px, scissored max {} px",
                d.frames_rendered, d.damage_px_max, d.scissored_px_max
            );
            assert_eq!(d.frames_rendered, 40, "one frame a commit");
            assert_eq!(d.empty_frames, 0, "renders that found nothing to draw");
            assert!(
                d.damage_px_max <= side * side,
                "a frame painted {} px for a {side}x{side} patch: {:?}",
                d.damage_px_max,
                d.last_rects
            );
            // The window is opaque: the patch is drawn once, with nothing under it.
            assert!(d.scissored_px_max <= 2 * side * side, "the scissors covered {} px", d.scissored_px_max);
            let one = measure(&s, "client patch 1x1", || {
                client.send_line("patch 300 300 1x1 ff00ff");
                std::thread::sleep(Duration::from_millis(100));
            });
            let d = &one.damage;
            let px = (scale.ceil() as u64 + 1).pow(2);
            assert_eq!(d.frames_rendered, 1);
            assert!(d.damage_px_total <= px, "one pixel of damage painted {} px: {:?}", d.damage_px_total, d.last_rects);
            assert!(
                d.scissored_total.total.area <= 2 * px,
                "one pixel of damage covered {} px",
                d.scissored_total.total.area
            );
        }
        Ok(())
    }
}

scenario! {
    /// DMG-4: moving a window paints its old and its new outline: at most the two frames' areas,
    /// and the scissors follow the damage.
    fn dmg4_a_window_drag_paints_the_old_and_new_place() -> Result<(), Skip> {
        gate()?;
        let scale = 1.5;
        let s = session(false, scale, false)?;
        s.park_pointer();
        let (_client, window) = open(&s, "dmg-drag", &["--size", "800x600"]);
        let f = window.frame;
        let title_y = f64::from(f.y) + 8.0;
        let row = measure(&s, "window drag 40 steps", || {
            let (x, y) = (f64::from(f.x) + f64::from(f.width) / 2.0, title_y);
            s.ctl().pointer_move(x, y);
            s.ctl().pointer_button(BTN_LEFT, Press::Pressed);
            for n in 1..=40 {
                s.ctl().pointer_move(x + f64::from(n) * 5.0, y + f64::from(n) * 3.0);
                std::thread::sleep(Duration::from_millis(8));
            }
            s.ctl().pointer_button(BTN_LEFT, Press::Released);
        });
        let d = &row.damage;
        let area = (f64::from(f.width) * scale).ceil() as u64 * (f64::from(f.height) * scale).ceil() as u64;
        eprintln!("drag: max {} px for a frame of {area} px", d.damage_px_max);
        assert!(d.frames_rendered >= 10, "the drag drew {} frames", d.frames_rendered);
        assert!(
            d.damage_px_max <= 2 * area + area / 4,
            "a drag frame painted {} px, the window frame is {area} px",
            d.damage_px_max
        );
        assert!(
            d.scissored_total.total.area <= 3 * d.damage_px_total,
            "the scissors covered {} px for {} px of damage",
            d.scissored_total.total.area,
            d.damage_px_total
        );
        assert_eq!(d.empty_frames, 0);
        Ok(())
    }
}

scenario! {
    /// DMG-5: a fullscreen window and an idle session: nothing renders, and the pointer over it
    /// paints itself alone.
    fn dmg5_a_fullscreen_window_costs_nothing_idle() -> Result<(), Skip> {
        gate()?;
        let scale = 1.5;
        let s = session(false, scale, true)?;
        s.park_pointer();
        let (_client, _window) = open(&s, "dmg-full", &["--fullscreen"]);
        settle(&s, Duration::from_millis(1500));
        let idle = measure(&s, "fullscreen, idle 3 s", || std::thread::sleep(Duration::from_secs(3)));
        assert_eq!(idle.damage.renders, 0, "renders under a fullscreen window");
        let (lw, lh) = logical(scale);
        let moved = measure(&s, "fullscreen, pointer", || sweep(&s, (200.0, lh / 2.0), (lw - 200.0, lh / 2.0), 100));
        assert_only_the_pointer(&moved, scale);
        Ok(())
    }
}

scenario! {
    /// DMG-6: the pointer along the panel's bar paints the pointer and the buttons it touches,
    /// each frame inside the bar (grown by the pointer's size), and never the rest of the screen.
    fn dmg6_the_pointer_along_the_bar_paints_the_buttons() -> Result<(), Skip> {
        gate()?;
        let scale = 1.5;
        let s = session(false, scale, true)?;
        s.set_wall_clock(WallClockSet::at(1_790_517_910_000).frozen());
        s.park_pointer();
        let bar = s.panel_layout(OUT).bar.expect("the panel shows no bar");
        let y = f64::from(bar.y) + f64::from(bar.height) / 2.0;
        // Start on the bar: the first move would paint the place the pointer left.
        s.ctl().pointer_move(f64::from(bar.x) + 10.0, y);
        settle(&s, Duration::from_millis(1500));
        // The bar in physical pixels, grown by the pointer's image all round.
        let slack = cursor_px(scale) as i32 + 4;
        let phys = |v: i32| (f64::from(v) * scale).round() as i32;
        let (x0, y0) = (phys(bar.x) - slack, phys(bar.y) - slack);
        let (x1, y1) = (phys(bar.x + bar.width) + slack, phys(bar.y + bar.height) + slack);
        let mut outside = Vec::new();
        let mut frames = 0;
        let mut painted = 0;
        for step in 0..=80 {
            let x = f64::from(bar.x) + 10.0 + f64::from(step) * f64::from(bar.width - 20) / 80.0;
            s.ctl().pointer_move(x, y);
            std::thread::sleep(Duration::from_millis(20));
            let d = s.ctl().damage_stats().of(OUT).clone();
            if d.frames_rendered > frames {
                frames = d.frames_rendered;
                painted = painted.max(d.damage_px_last);
                for rect in &d.last_rects {
                    if rect.x < x0 || rect.y < y0 || rect.x + rect.width > x1 || rect.y + rect.height > y1 {
                        outside.push(*rect);
                    }
                }
            }
        }
        s.ctl().wait_idle();
        let d = s.ctl().damage_stats().of(OUT).clone();
        eprintln!(
            "bar sweep: {} frames, largest {painted} px, {} renders that drew nothing",
            d.frames_rendered, d.empty_frames
        );
        assert!(frames > 20, "the sweep drew {frames} frames");
        assert!(outside.is_empty(), "damage outside the bar {x0},{y0} to {x1},{y1}: {outside:?}");
        // A frame paints the pointer and a button or two, a small part of the bar's strip.
        let strip = u64::from(bar.width.unsigned_abs()) * u64::from(bar.height.unsigned_abs()) * 9 / 4;
        assert!(painted < strip / 4, "a frame painted {painted} px of a {strip} px bar");
        Ok(())
    }
}

/// Keeps the compiler quiet about what only some scenarios use.
#[allow(dead_code)]
fn _uses(_: OutputDamage) {}
