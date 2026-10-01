//! Window, layer and panel rules for opacity and blur, end to end (EFX.14; contract
//! `docs/design/effects/00-contract.md` §10.5): EF-1 to EF-17 on the real compositor, headless, with
//! its real Vulkan renderer, over the test socket's readbacks and the effects counters
//! (`effects-state`, `damage-stats`).
//!
//! **The stage.** Every scenario runs on one 1280x720 output at scale 1 (the blur is the same at any
//! size and a small output keeps the readbacks quick). A `--split` layer on the background layer is
//! the "wallpaper": its left half is [`LEFT`], its right half [`RIGHT`], with one sharp edge at the
//! middle, which is what a blur shows. Windows are `e2e-solid-window`s, translucent ones with
//! `--alpha`, so that their backdrop can show.
//!
//! **The models.** The look is switched to pure blur ([`PURE`]: brightness 1, contrast 1, vibrancy 0,
//! no grain), and then the blur is closed-form:
//!
//! * far from the edge the picture is the flat colour;
//! * the blur works in linear light, and the output's `sdr_transfer` is gamma 2.2, so the value at
//!   distance `d` right of the edge and the one at distance `d` left of it add up to the sum of the two
//!   colours in linear light (`a^2.2 + b^2.2`): the profile is point-symmetric about the edge, in
//!   particular its midpoint is the mean of the two in linear light;
//! * a translucent window blends in the display's encoding: `premultiplied colour + (1 - a) * what is
//!   behind`, with `a = byte / 255` (EFX.3: 0.5 is 128/255), and an opacity rule's alpha is exact.
//!
//! **Waiting.** Nothing sleeps for correctness: scenarios poll a readback (or a counter) until it
//! holds, for [`PATIENCE`], and print what they saw when it never does. Blur jobs are asynchronous
//! (a budget per frame, a stale picture until the job is done), so a pixel check first waits for the
//! backdrops of `effects-state` to be `current`.
//!
//! The scenarios begin with `gate()?` ([contract A32](../README.md)). EF-16 skips without Xwayland
//! and EF-17 on a headless backend without an HDR output.

use std::time::{Duration, Instant};

use serde_json::{Value, json};
use skarn_e2e::testctl::OutputEffects;
use skarn_e2e::*;

const OUT: &str = "HEADLESS-1";
/// The wallpaper probe's layer namespace (no `wall.*` rule of a scenario may catch it).
const WALLPAPER: &str = "backdrop-probe";
const WIDTH: i32 = 1280;
const HEIGHT: i32 = 720;
/// The x of the wallpaper's edge.
const EDGE: i32 = WIDTH / 2;

/// The wallpaper's left and right halves (grey: one channel says it all, and a mixed pair checks
/// that no channel leaks into another where a scenario wants it).
const LEFT: [u8; 3] = [0x30, 0x30, 0x30];
const RIGHT: [u8; 3] = [0xd0, 0xd0, 0xd0];
/// A coloured wallpaper, for the opacity scenarios (each channel blends on its own).
const LEFT_COLOUR: [u8; 3] = [0x30, 0x80, 0xd0];
const RIGHT_COLOUR: [u8; 3] = [0xd0, 0x40, 0x20];

/// The blur's look reduced to the blur: no brightness, contrast, vibrancy or grain, so a scenario can
/// predict the pixels. `size = 12` with the default passes is the plan the damage numbers assume.
const PURE: &str = "[blur]\nsize = 12.0\nbrightness = 1.0\ncontrast = 1.0\nvibrancy = 0.0\nnoise = 0.0\n";

/// A session on the stage's output with `config` appended to the pure-blur look.
fn session(config: &str) -> Result<Session, Skip> {
    session_with(SessionBuilder::new(), config)
}

fn session_with(builder: SessionBuilder, config: &str) -> Result<Session, Skip> {
    // A scenario's own `[blur]` table keeps the pure look and adds its keys.
    let text = if config.contains("[blur]\n") {
        config.replacen("[blur]\n", PURE, 1)
    } else {
        format!("{PURE}\n{config}")
    };
    builder
        .no_outputs()
        .output(OUT, WIDTH, HEIGHT, 60)
        .config(&text)
        .start()
}

/// Polls `check` until it gives `Ok`, for `PATIENCE`; panics with the last complaint.
fn eventually<T>(what: &str, mut check: impl FnMut() -> Result<T, String>) -> T {
    let deadline = Instant::now() + PATIENCE;
    let mut pause = Duration::from_millis(5);
    loop {
        match check() {
            Ok(value) => return value,
            Err(why) => {
                if Instant::now() >= deadline {
                    panic!("{what}: {why}");
                }
            }
        }
        std::thread::sleep(pause);
        pause = (pause * 2).min(Duration::from_millis(100));
    }
}

/// The colour on screen at one logical point of the output.
fn sample(s: &Session, x: i32, y: i32) -> Rgb {
    s.readback(OUT, Some(LogicalRect::new(x, y, 1, 1))).pixel(0, 0)
}

/// One row of the output: the pixels from `x0` to `x1` (exclusive) at `y`.
fn row(s: &Session, x0: i32, x1: i32, y: i32) -> Vec<Rgb> {
    let image = s.readback(OUT, Some(LogicalRect::new(x0, y, x1 - x0, 1)));
    (0..image.width).map(|x| image.pixel(x, 0)).collect()
}

/// `got` against `expected` (floating channels), within `tolerance` levels.
fn close(got: Rgb, expected: [f64; 3], tolerance: f64) -> Result<(), String> {
    let channels = [got.0, got.1, got.2];
    for (n, (&have, &want)) in channels.iter().zip(&expected).enumerate() {
        if (f64::from(have) - want).abs() > tolerance {
            return Err(format!(
                "channel {n} is {have}, expected {want:.1} (± {tolerance}): got {} expected {:?}",
                got.hex(),
                expected.map(|v| v.round() as i64)
            ));
        }
    }
    Ok(())
}

fn exact(rgb: [u8; 3]) -> [f64; 3] {
    rgb.map(f64::from)
}

/// Waits until `(x, y)` shows `expected` within `tolerance`.
fn wait_pixel(s: &Session, what: &str, x: i32, y: i32, expected: [f64; 3], tolerance: f64) {
    eventually(what, || close(sample(s, x, y), expected, tolerance))
}

/// The display's decode: gamma 2.2 (the default `sdr_transfer`), 0 to 255 to linear 0 to 1.
fn linear(v: f64) -> f64 {
    (v / 255.0).clamp(0.0, 1.0).powf(2.2)
}

/// The display's encode, linear 0 to 1 to 0 to 255.
fn encode(l: f64) -> f64 {
    l.clamp(0.0, 1.0).powf(1.0 / 2.2) * 255.0
}

/// `window` blended over `behind` at alpha `a` (premultiplied window colour: `colour * a`), in the
/// display's encoding, for each channel.
fn blend(colour: [u8; 3], a: f64, behind: [f64; 3]) -> [f64; 3] {
    let mut out = [0.0; 3];
    for n in 0..3 {
        out[n] = f64::from(colour[n]) * a + behind[n] * (1.0 - a);
    }
    out
}

/// The wallpaper: a `--split` background layer (`extra` adds probe options), painted on the output
/// once this returns.
fn wallpaper(s: &Session, left: [u8; 3], right: [u8; 3], extra: &[&str]) -> Client {
    let (l, r) = (
        Rgb(left[0], left[1], left[2]).hex(),
        Rgb(right[0], right[1], right[2]).hex(),
    );
    let mut args = vec![
        "e2e-probe",
        "layer",
        "--output",
        OUT,
        "--background",
        "--fill",
        "--namespace",
        WALLPAPER,
        "--split",
    ];
    args.extend([l.as_str(), r.as_str()]);
    args.extend_from_slice(extra);
    let client = s.spawn(&args);
    client.wait_json(|line| line["event"] == "configured");
    wait_pixel(s, "the wallpaper's left half", 20, 20, exact(left), 1.0);
    wait_pixel(s, "the wallpaper's right half", WIDTH - 20, 20, exact(right), 1.0);
    client
}

/// A window of `app_id` of `size` at `(x, y)` (its client area), mapped and placed; `options` go to
/// the probe.
fn place(
    s: &Session,
    app_id: &str,
    rgb: [u8; 3],
    at: (i32, i32),
    size: (i32, i32),
    options: &[&str],
) -> (Client, Window) {
    let text = format!("{}x{}", size.0, size.1);
    let mut args = vec!["--size", text.as_str()];
    args.extend_from_slice(options);
    let client = s.solid_window_with(app_id, rgb, &args);
    let window = s.wait_window(|w| w.app_id == app_id && w.visible);
    s.ipc()
        .action(json!({ "move-window": { "id": window.id, "x": at.0, "y": at.1 } }))
        .expect("move-window failed");
    let window = s.ipc().wait_window(
        |w| w.id == window.id && (w.geometry.x, w.geometry.y) == at && (w.geometry.width, w.geometry.height) == size,
        PATIENCE,
    );
    (client, window)
}

/// The window now.
fn window_of(s: &Session, app_id: &str) -> Window {
    s.ipc()
        .windows()
        .into_iter()
        .find(|w| w.app_id == app_id)
        .unwrap_or_else(|| panic!("no window {app_id}"))
}

/// The output's effects counters now.
fn state(s: &Session) -> OutputEffects {
    s.ctl().effects_state().of(OUT).clone()
}

/// Waits for every backdrop of the output to hold a finished picture and the output to go quiet
/// (blur jobs are budgeted per frame, and a pending one repaints by itself).
fn settle(s: &Session) -> OutputEffects {
    s.ctl().wait_idle();
    eventually("the backdrops to be current", || {
        let fx = state(s);
        match fx.list.iter().find(|b| b.state != "current") {
            Some(b) => Err(format!("backdrop {} is {} ({:?})", b.owner, b.state, b.reason)),
            None => Ok(fx),
        }
    });
    s.ctl().wait_idle();
    state(s)
}

/// The IPC's view of the window `app_id`.
fn effects_of(s: &Session, app_id: &str) -> skarn_ipc::model::Effects {
    window_of(s, app_id).effects
}

/// Writes `text` over the session's config and reloads it; the reply of `reload-config`.
fn reload(s: &Session, text: &str) -> Result<Value, String> {
    std::fs::write(s.config_path(), text).expect("cannot write the config");
    s.ipc().action(json!("reload-config")).map_err(|err| err.to_string())
}

/// The client area of `window`, `margin` pixels in from every edge, as the rectangle to read.
fn inner(window: &Window, margin: i32) -> LogicalRect {
    let g = window.geometry;
    LogicalRect::new(g.x + margin, g.y + margin, g.width - 2 * margin, g.height - 2 * margin)
}

scenario! {
    /// EF-1: `[[window_rule]] app_id = "solid.a" opacity = 0.5` over a split wallpaper: the window's
    /// pixels are the 50 % blend with what is behind it, in the display's encoding, on both halves
    /// of the wallpaper; a second window with another app id is untouched.
    fn ef1_opacity_rule_blends_half() -> Result<(), Skip> {
        gate()?;
        let s = session("[[window_rule]]\napp_id = \"solid.a\"\nopacity = 0.5\n")?;
        let _wall = wallpaper(&s, LEFT_COLOUR, RIGHT_COLOUR, &[]);
        let a = [0xff, 0x20, 0x80];
        let b = [0x10, 0xe0, 0x50];
        let (_a, wa) = place(&s, "solid.a", a, (140, 100), (1000, 200), &[]);
        let (_b, wb) = place(&s, "solid.b", b, (140, 400), (1000, 200), &[]);
        s.park_pointer();
        s.wait_idle();
        let (ga, gb) = (wa.geometry, wb.geometry);
        let left_x = ga.x + 100;
        let right_x = ga.x + ga.width - 100;
        eventually("window a blends with the left half", || {
            close(sample(&s, left_x, ga.y + 100), blend(a, 0.5, exact(LEFT_COLOUR)), 1.5)
        });
        eventually("window a blends with the right half", || {
            close(sample(&s, right_x, ga.y + 100), blend(a, 0.5, exact(RIGHT_COLOUR)), 1.5)
        });
        // The whole of the window's interior is one of the two blends: nothing else leaks in.
        let interior = s.readback(OUT, Some(inner(&wa, 20)));
        let blends = [blend(a, 0.5, exact(LEFT_COLOUR)), blend(a, 0.5, exact(RIGHT_COLOUR))];
        let bad = interior.fraction(|p| !blends.iter().any(|e| close(p, *e, 2.0).is_ok()));
        assert!(bad < 0.001, "{:.4} of window a's interior is neither blend: {}", bad, interior.describe());
        // The other window is exactly its colour on both halves of the wallpaper.
        let other = s.readback(OUT, Some(inner(&wb, 10)));
        assert!(other.all_near(Rgb(b[0], b[1], b[2]), 0), "window b is not untouched: {}", other.describe());
        // The IPC says so.
        assert_eq!(effects_of(&s, "solid.a").opacity, 0.5);
        assert_eq!(effects_of(&s, "solid.a").rules, vec![1]);
        assert_eq!(effects_of(&s, "solid.b").opacity, 1.0);
        assert!(effects_of(&s, "solid.b").rules.is_empty());
        let _ = gb;
        Ok(())
    }
}

scenario! {
    /// EF-2: `opacity_inactive` and `opacity_fullscreen`: the focused window takes `opacity`, the
    /// other `opacity_inactive` when focus moves, and a fullscreen window `opacity_fullscreen`, which
    /// beats the inactive value (it holds also while another window has the focus).
    fn ef2_opacity_variants_follow_focus_and_fullscreen() -> Result<(), Skip> {
        gate()?;
        let s = session(
            "[[window_rule]]\napp_id = \"solid\\\\..\"\nopacity = 0.9\nopacity_inactive = 0.5\nopacity_fullscreen = 0.7\n",
        )?;
        let _wall = wallpaper(&s, LEFT_COLOUR, LEFT_COLOUR, &[]);
        let a = [0xff, 0x20, 0x80];
        let b = [0x10, 0xe0, 0x50];
        let behind = exact(LEFT_COLOUR);
        let (_a, wa) = place(&s, "solid.a", a, (100, 80), (400, 200), &[]);
        let (_b, wb) = place(&s, "solid.b", b, (100, 400), (400, 200), &[]);
        s.park_pointer();
        let shows = |w: &Window, colour: [u8; 3], opacity: f64, what: &str| {
            let (x, y) = (w.geometry.x + 200, w.geometry.y + 100);
            eventually(what, || close(sample(&s, x, y), blend(colour, opacity, behind), 1.5));
        };
        // B was mapped last: it has the focus.
        eventually("b focused", || {
            if window_of(&s, "solid.b").focused { Ok(()) } else { Err("b is not focused".into()) }
        });
        shows(&wb, b, 0.9, "the focused window is drawn at `opacity`");
        shows(&wa, a, 0.5, "the other one at `opacity_inactive`");
        assert_eq!(effects_of(&s, "solid.b").opacity, 0.9);
        assert_eq!(effects_of(&s, "solid.a").opacity, 0.5);
        // Focus moves: the values swap, and the IPC follows.
        let mark = s.ipc().mark();
        s.ipc().action(json!({ "focus-window": { "id": wa.id } })).expect("focus-window");
        shows(&wa, a, 0.9, "a, focused now, at `opacity`");
        shows(&wb, b, 0.5, "b, inactive now, at `opacity_inactive`");
        s.ipc().wait_for_after(
            mark,
            |e| {
                e["event"] == "window-changed"
                    && e["window"]["id"] == json!(wb.id)
                    && e["changed"].as_array().is_some_and(|c| c.contains(&json!("effects")))
            },
            PATIENCE,
        );
        // Fullscreen beats focus: a, focused and fullscreen, is drawn at `opacity_fullscreen`.
        s.ipc().action(json!({ "fullscreen-window": { "state": "on", "id": wa.id } })).expect("fullscreen-window");
        eventually("a fullscreen", || {
            if window_of(&s, "solid.a").fullscreen { Ok(()) } else { Err("a is not fullscreen".into()) }
        });
        eventually("a at `opacity_fullscreen`", || {
            // Fullscreen: the area is the whole output and nothing is drawn behind it but the clear
            // colour (black), so the blend is with black.
            close(sample(&s, WIDTH - 40, 40), blend(a, 0.7, [0.0; 3]), 1.5)
        });
        assert_eq!(effects_of(&s, "solid.a").opacity, 0.7);
        // Fullscreen beats inactive: b takes the focus (a stays fullscreen), and a keeps 0.7.
        s.ipc().action(json!({ "focus-window": { "id": wb.id } })).expect("focus-window");
        eventually("b focused again", || {
            if window_of(&s, "solid.b").focused { Ok(()) } else { Err("b is not focused".into()) }
        });
        assert!(window_of(&s, "solid.a").fullscreen, "focusing b took a out of fullscreen");
        assert_eq!(effects_of(&s, "solid.a").opacity, 0.7, "fullscreen beats inactive");
        // a no longer covers the output once b has the focus (it is behind b, in the normal
        // scene), so the wallpaper, not the clear colour, is what its translucency shows.
        eventually("a, fullscreen and inactive, at `opacity_fullscreen`", || {
            close(sample(&s, WIDTH - 40, 40), blend(a, 0.7, behind), 1.5)
        });
        Ok(())
    }
}

scenario! {
    /// EF-3: a reload changes the pixels; a rule that does not parse makes `reload-config` answer
    /// `config-error` with its line, and the previous rules stay applied (pixels and IPC).
    fn ef3_reload_applies_and_a_bad_rule_keeps_the_old_rules() -> Result<(), Skip> {
        gate()?;
        let s = session("[[window_rule]]\napp_id = \"solid.a\"\nopacity = 0.5\n")?;
        let _wall = wallpaper(&s, LEFT_COLOUR, LEFT_COLOUR, &[]);
        let a = [0xff, 0x20, 0x80];
        let behind = exact(LEFT_COLOUR);
        let (_a, wa) = place(&s, "solid.a", a, (200, 200), (400, 200), &[]);
        s.park_pointer();
        let (x, y) = (wa.geometry.x + 200, wa.geometry.y + 100);
        wait_pixel(&s, "the first rule", x, y, blend(a, 0.5, behind), 1.5);

        // A new value: the pixels follow.
        let text = std::fs::read_to_string(s.config_path()).unwrap();
        assert!(text.contains("opacity = 0.5"), "the config has no opacity = 0.5:\n{text}");
        reload(&s, &text.replace("opacity = 0.5", "opacity = 0.8")).expect("reload-config failed");
        wait_pixel(&s, "the reloaded rule", x, y, blend(a, 0.8, behind), 1.5);
        assert_eq!(effects_of(&s, "solid.a").opacity, 0.8);

        // A typo in a second rule: refused, with the line, and nothing changes.
        let good = std::fs::read_to_string(s.config_path()).unwrap();
        let bad = format!("{good}\n[[window_rule]]\napp_id = \"solid.a\"\nopacty = 0.2\n");
        let line = bad.lines().position(|l| l.contains("opacty")).unwrap() + 1;
        std::fs::write(s.config_path(), &bad).expect("cannot write the config");
        let err = s.ipc().action(json!("reload-config")).expect_err("a bad rule must not reload");
        let message = err.to_string();
        assert!(message.contains("config-error"), "not a config-error: {message}");
        assert!(message.contains(&format!("line {line}")), "the error names no line {line}: {message}");
        assert!(message.contains("opacty"), "the error does not name the field: {message}");
        // The old rules are still the ones applied: the same pixels (after a quiet moment, so a
        // wrongly applied rule would have shown), the same IPC.
        s.wait_idle();
        wait_pixel(&s, "the previous rules", x, y, blend(a, 0.8, behind), 1.5);
        assert_eq!(effects_of(&s, "solid.a").opacity, 0.8);
        assert_eq!(effects_of(&s, "solid.a").rules, vec![1]);

        // A bad pattern is refused the same way.
        let bad_pattern = format!("{good}\n[[window_rule]]\napp_id = \"(\"\nopacity = 0.2\n");
        std::fs::write(s.config_path(), &bad_pattern).expect("cannot write the config");
        let err = s.ipc().action(json!("reload-config")).expect_err("a bad pattern must not reload");
        assert!(err.to_string().contains("config-error"), "not a config-error: {err}");
        assert_eq!(effects_of(&s, "solid.a").opacity, 0.8);

        // And a corrected file reloads again.
        reload(&s, &good.replace("opacity = 0.8", "opacity = 0.6")).expect("reload-config failed");
        wait_pixel(&s, "the corrected rule", x, y, blend(a, 0.6, behind), 1.5);
        Ok(())
    }
}

scenario! {
    /// EF-4: `[[layer_rule]]` by namespace and layer: `namespace = "wall.*"` gives a top-layer bar
    /// 50 % opacity over the wallpaper; a rule with `layer = ["top"]` does not touch a layer
    /// surface on the background layer (it stays opaque); the IPC lists each layer's rules.
    fn ef4_layer_rules_match_by_namespace_and_layer() -> Result<(), Skip> {
        gate()?;
        let s = session(
            "[[layer_rule]]\nnamespace = \"wall.*\"\nopacity = 0.5\n\n\
             [[layer_rule]]\nnamespace = \"tint.*\"\nlayer = [\"top\"]\nopacity = 0.25\n",
        )?;
        let _base = wallpaper(&s, LEFT_COLOUR, RIGHT_COLOUR, &[]);
        // Two bars on the top layer, one per rule.
        let bar_a = [0xff, 0x20, 0x80];
        let bar_b = [0x20, 0xff, 0x40];
        let a = s.spawn(&["e2e-probe", "layer", "--output", OUT, "--namespace", "wall-top", "--height", "60", "--colour", "ff2080"]);
        a.wait_json(|line| line["event"] == "configured");
        let b = s.spawn(&["e2e-probe", "layer", "--output", OUT, "--namespace", "tint-top", "--height", "60", "--colour", "20ff40"]);
        b.wait_json(|line| line["event"] == "configured");
        let la = s.ipc().wait_for_layer(|l| l.namespace == "wall-top" && l.geometry.height == 60, PATIENCE);
        let lb = s.ipc().wait_for_layer(|l| l.namespace == "tint-top" && l.geometry.height == 60, PATIENCE);
        s.park_pointer();
        let behind_at = |x: i32| if x < EDGE { exact(LEFT_COLOUR) } else { exact(RIGHT_COLOUR) };
        for x in [200, WIDTH - 200] {
            wait_pixel(&s, "wall-top at 50 %", x, la.geometry.y + 30, blend(bar_a, 0.5, behind_at(x)), 1.5);
            wait_pixel(&s, "tint-top at 25 %", x, lb.geometry.y + 30, blend(bar_b, 0.25, behind_at(x)), 1.5);
        }
        let layers = s.ipc().layers();
        let wall_top = layers.iter().find(|l| l.namespace == "wall-top").unwrap();
        assert_eq!((wall_top.effects.opacity, wall_top.effects.rules.clone()), (0.5, vec![1]));
        let tint_top = layers.iter().find(|l| l.namespace == "tint-top").unwrap();
        assert_eq!((tint_top.effects.opacity, tint_top.effects.rules.clone()), (0.25, vec![2]));
        let base = layers.iter().find(|l| l.namespace == WALLPAPER).unwrap();
        assert!(base.effects.rules.is_empty(), "the wallpaper matches no rule: {:?}", base.effects);

        // A layer surface on the background layer under rule 2's namespace: `layer = ["top"]` does
        // not match it, so it stays opaque (an opaque fill over the first wallpaper).
        let _bg = s.spawn(&[
            "e2e-probe", "layer", "--output", OUT, "--background", "--fill", "--namespace", "tint-bg", "--colour", "208040",
        ]);
        let tint_bg = s.ipc().wait_for_layer(|l| l.namespace == "tint-bg", PATIENCE);
        assert_eq!(tint_bg.effects.opacity, 1.0, "{:?}", tint_bg.effects);
        assert!(tint_bg.effects.rules.is_empty(), "rule 2 matched a background layer: {:?}", tint_bg.effects);
        // Whichever of the two backgrounds is on top shows exactly its own colours (neither is
        // translucent): the fill's colour, or the wallpaper's.
        wait_pixel(&s, "an opaque background", 200, 200, exact([0x20, 0x80, 0x40]), 1.0);
        Ok(())
    }
}

/// The alpha of the blurred windows: black at 0.2 (byte 51), so that the window shows 204/255 of what
/// is behind it and the backdrop is what the scenario reads.
const GLASS: f32 = 0.2;
/// What a black `GLASS` window shows of the backdrop.
const GLASS_SHOWS: f64 = 204.0 / 255.0;
const BLACK: [u8; 3] = [0, 0, 0];

/// A blurred black glass window `app_id` of 400x200 whose client area is at `(x, 200)`, asking
/// `ext-background-effect` for `regions` (`window-local`, before its first commit).
fn glass(s: &Session, app_id: &str, x: i32, extra: &[&str]) -> (Client, Window) {
    glass_at(s, app_id, (x, 200), extra)
}

/// [`glass`] at `(x, y)`.
fn glass_at(s: &Session, app_id: &str, at: (i32, i32), extra: &[&str]) -> (Client, Window) {
    let alpha = GLASS.to_string();
    let mut options = vec!["--alpha", alpha.as_str()];
    options.extend_from_slice(extra);
    place(s, app_id, BLACK, at, (400, 200), &options)
}

/// The row of the screen across the wallpaper's edge at the window's middle: `EDGE - SPAN` to
/// `EDGE + SPAN`.
const SPAN: i32 = 160;

fn profile(s: &Session, y: i32) -> Vec<Rgb> {
    row(s, EDGE - SPAN, EDGE + SPAN, y)
}

/// Checks what a blurred split looks like through `GLASS` in a profile of `2 * SPAN` pixels centred on
/// the edge: flat far away, intermediate and monotonic near it, and point-symmetric about the edge in
/// linear light (the blur's closed form), with its width in `width`.
fn check_blurred_split(p: &[Rgb], width: std::ops::RangeInclusive<usize>) -> Result<(), String> {
    check_profile(p, GLASS_SHOWS, width)
}

/// [`check_blurred_split`] for a layer that shows `shows` of what is behind it (1 for none).
fn check_profile(p: &[Rgb], shows: f64, width: std::ops::RangeInclusive<usize>) -> Result<(), String> {
    let behind = |q: Rgb| f64::from(q.0) / shows;
    macro_rules! ensure {
        ($cond:expr, $($why:tt)*) => {
            match $cond {
                true => {}
                false => return Err(format!($($why)*)),
            }
        };
    }
    let (a, b) = (f64::from(LEFT[0]), f64::from(RIGHT[0]));
    let shown = |v: f64| v * shows;
    let far = 2.5;
    ensure!(
        (f64::from(p[0].0) - shown(a)).abs() <= far,
        "left end {} is not the flat {a}",
        p[0].hex()
    );
    ensure!(
        (f64::from(p[p.len() - 1].0) - shown(b)).abs() <= far,
        "right end {} is not the flat {b}",
        p[p.len() - 1].hex()
    );
    let centre = p.len() / 2;
    // Grey stays grey.
    for (i, q) in p.iter().enumerate() {
        ensure!(
            q.0.abs_diff(q.1) <= 1 && q.0.abs_diff(q.2) <= 1,
            "pixel {i} is not grey: {}",
            q.hex()
        );
    }
    // Monotonic, up to a level of quantisation noise.
    for i in 1..p.len() {
        ensure!(
            p[i].0 + 1 >= p[i - 1].0,
            "the profile falls at {i}: {} then {}",
            p[i - 1].hex(),
            p[i].hex()
        );
    }
    // Point-symmetric in linear light: lin(p[c + d]) + lin(p[c - 1 - d]) = lin(a) + lin(b).
    let total = linear(a) + linear(b);
    for d in 0..SPAN as usize {
        let sum = linear(behind(p[centre + d])) + linear(behind(p[centre - 1 - d]));
        ensure!(
            (sum - total).abs() <= 0.035 * total,
            "d = {d}: the linear sum is {sum:.4}, expected {total:.4}: {} and {}",
            p[centre - 1 - d].hex(),
            p[centre + d].hex()
        );
    }
    // The midpoint is the mean in linear light.
    let mid = encode((linear(a) + linear(b)) / 2.0);
    let have = (behind(p[centre - 1]) + behind(p[centre])) / 2.0;
    ensure!(
        (have - mid).abs() <= 4.0,
        "the midpoint is {have:.1}, the linear mean {mid:.1}"
    );
    // A real blur: intermediate pixels near the edge, a transition of a sensible width.
    let (lo, hi) = (
        shown(a) + 0.1 * (shown(b) - shown(a)),
        shown(a) + 0.9 * (shown(b) - shown(a)),
    );
    let inside = p.iter().filter(|q| f64::from(q.0) > lo && f64::from(q.0) < hi).count();
    ensure!(
        width.contains(&inside),
        "{inside} pixels between 10 % and 90 % (expected {width:?})"
    );
    Ok(())
}

scenario! {
    /// EF-5: an `ext-background-effect` client asks blur for part of its surface only. Over the
    /// split wallpaper: with the wallpaper's edge in the unblurred part the edge stays sharp (one pixel
    /// from the first colour to the second) and the backdrop covers exactly the region; with the edge in
    /// the region the profile is the blur's closed form (flat far away, point-symmetric in linear light,
    /// its midpoint the linear mean). A null region, or one set later, removes the blur at the commit.
    fn ef5_client_blur_region_over_the_split() -> Result<(), Skip> {
        gate()?;
        let s = session("")?;
        let _wall = wallpaper(&s, LEFT, RIGHT, &[]);
        // The edge at window-local 100, the region the right half (local 200 to 400): no blur
        // where the edge is.
        let (mut client, window) = glass(&s, "glass", EDGE - 100, &["--bg-effect", "200,0,200,200"]);
        let bg = client.wait_json(|line| line["event"] == "bg-effect");
        assert_eq!(bg["status"], "set", "{bg}");
        s.park_pointer();
        let y = window.geometry.y + 100;
        let fx = settle(&s);
        assert_eq!(fx.backdrops, 1, "{fx:?}");
        let shape = &fx.list[0].shape;
        let covered: i64 = shape.iter().map(|r| i64::from(r.width) * i64::from(r.height)).sum();
        assert_eq!(covered, 200 * 200, "the backdrop is not the region: {shape:?}");
        let (x0, x1) = (shape.iter().map(|r| r.x).min().unwrap(), shape.iter().map(|r| r.x + r.width).max().unwrap());
        assert_eq!((x0, x1), (EDGE - 100 + 200, EDGE - 100 + 400), "{shape:?}");
        assert_eq!(effects_of(&s, "glass").blur, skarn_ipc::model::BlurSource::Client);
        // The edge is sharp: the pixel before it the first colour, the one after the second, as the
        // window shows them.
        let p = profile(&s, y);
        let c = (SPAN) as usize;
        assert!(
            close(p[c - 1], [f64::from(LEFT[0]) * GLASS_SHOWS; 3], 1.5).is_ok()
                && close(p[c], [f64::from(RIGHT[0]) * GLASS_SHOWS; 3], 1.5).is_ok(),
            "the edge is not sharp: {} then {}",
            p[c - 1].hex(),
            p[c].hex()
        );
        // The blurred half is the flat colour away from the edge (and is the backdrop: the window
        // shows 204/255 of it).
        wait_pixel(&s, "the blurred half", EDGE + 250, y, [f64::from(RIGHT[0]) * GLASS_SHOWS; 3], 2.0);

        // The edge inside the region: window at x = EDGE - 200, the region from 100 px left of the edge.
        s.ipc()
            .action(json!({ "move-window": { "id": window.id, "x": EDGE - 200, "y": 200 } }))
            .expect("move-window failed");
        client.send_line("bg-effect 100,0,300,200");
        client.wait_json(|line| line["event"] == "bg-effect" && line["regions"] == json!([[100, 0, 300, 200]]));
        eventually("the blurred edge", || {
            settle(&s);
            let p = profile(&s, y);
            check_blurred_split(&p, 10..=120)
        });
        let fx = state(&s);
        assert_eq!(fx.backdrops, 1);
        let blurred = &fx.list[0];
        assert!(blurred.levels >= 1 && blurred.reach > 0, "{blurred:?}");

        // A null region removes the request at the commit: no backdrop and the edge is sharp again.
        client.send_line("bg-effect null");
        client.wait_json(|line| line["event"] == "bg-effect" && line["status"] == "removed");
        eventually("no backdrop after the null region", || {
            let fx = state(&s);
            if fx.backdrops == 0 { Ok(()) } else { Err(format!("{} backdrops: {:?}", fx.backdrops, fx.list)) }
        });
        let p = profile(&s, y);
        assert!(
            close(p[c - 1], [f64::from(LEFT[0]) * GLASS_SHOWS; 3], 1.5).is_ok()
                && close(p[c], [f64::from(RIGHT[0]) * GLASS_SHOWS; 3], 1.5).is_ok(),
            "the edge is not sharp after the null region: {} then {}",
            p[c - 1].hex(),
            p[c].hex()
        );
        assert_eq!(effects_of(&s, "glass").blur, skarn_ipc::model::BlurSource::Off);
        Ok(())
    }
}

scenario! {
    /// EF-5b: the null region from the start (`--bg-effect-null`) is a surface without a request.
    fn ef5b_a_null_region_asks_for_nothing() -> Result<(), Skip> {
        gate()?;
        let s = session("")?;
        let _wall = wallpaper(&s, LEFT, RIGHT, &[]);
        let (client, window) = glass(&s, "glass-null", EDGE - 200, &["--bg-effect-null"]);
        client.wait_json(|line| line["event"] == "bg-effect");
        s.park_pointer();
        let y = window.geometry.y + 100;
        s.wait_idle();
        eventually("a sharp edge", || {
            close(sample(&s, EDGE - 1, y), [f64::from(LEFT[0]) * GLASS_SHOWS; 3], 1.5)?;
            close(sample(&s, EDGE, y), [f64::from(RIGHT[0]) * GLASS_SHOWS; 3], 1.5)
        });
        assert_eq!(state(&s).backdrops, 0);
        Ok(())
    }
}

/// What the wallpaper's edge looks like through a `GLASS` window that spans it.
#[derive(Debug, PartialEq, Eq)]
enum Edge {
    /// One pixel from the first colour to the second.
    Sharp,
    /// The pixels next to it are in between.
    Blurred,
    Other(String),
}

fn edge_of(s: &Session, y: i32) -> Edge {
    let (a, b) = (f64::from(LEFT[0]) * GLASS_SHOWS, f64::from(RIGHT[0]) * GLASS_SHOWS);
    let (l, r) = (sample(s, EDGE - 1, y), sample(s, EDGE, y));
    if close(l, [a; 3], 1.5).is_ok() && close(r, [b; 3], 1.5).is_ok() {
        Edge::Sharp
    } else if f64::from(l.0) > a + 8.0 && f64::from(r.0) < b - 8.0 {
        Edge::Blurred
    } else {
        Edge::Other(format!("{} then {}", l.hex(), r.hex()))
    }
}

/// Waits until the glass window shows (its left interior is the flat colour behind it at 80 %).
fn wait_glass(s: &Session, window: &Window) {
    let shown = [f64::from(LEFT[0]) * GLASS_SHOWS; 3];
    wait_pixel(
        s,
        "the glass window",
        window.geometry.x + 10,
        window.geometry.y + 100,
        shown,
        2.0,
    );
}

/// One row of EF-6: a session with `config`, the wallpaper, and a glass window `case` over the edge
/// whose probe asks for `region` (`--bg-effect`; "" asks nothing), settled.
fn case(config: &str, region: &str) -> Result<(Session, Client, Window, Client), Skip> {
    let s = session(config)?;
    let wall = wallpaper(&s, LEFT, RIGHT, &[]);
    let extra: Vec<&str> = if region.is_empty() {
        vec![]
    } else {
        vec!["--bg-effect", region]
    };
    let (client, window) = glass(&s, "case", EDGE - 200, &extra);
    s.park_pointer();
    wait_glass(&s, &window);
    s.wait_idle();
    Ok((s, client, window, wall))
}

fn covered(fx: &OutputEffects) -> i64 {
    fx.list[0]
        .shape
        .iter()
        .map(|r| i64::from(r.width) * i64::from(r.height))
        .sum()
}

scenario! {
    /// EF-6: who decides, on one window that asks for blur: the client's request alone is honoured
    /// (`client`); `blur = false` denies it; `blur = true` blurs the whole surface whatever region the
    /// client asked for; `blur = "client"` honours the request although `[blur] client_requests` is
    /// off; `client_requests = false` alone ignores it, and `[blur] enabled = false` blurs nothing and
    /// withdraws the capability.
    fn ef6_precedence_of_client_rule_and_policy() -> Result<(), Skip> {
        gate()?;
        let whole = "0,0,400,200";
        let y = |w: &Window| w.geometry.y + 100;

        // The client asks, no rule: blurred, by the client's request.
        {
            let (s, client, window, _wall) = case("", whole)?;
            let caps = client.wait_json(|line| line["event"] == "bg-effect-capabilities");
            assert_eq!(caps["blur"], true, "{caps}");
            eventually("the client's blur", || {
                settle(&s);
                match edge_of(&s, y(&window)) {
                    Edge::Blurred => Ok(()),
                    other => Err(format!("{other:?}")),
                }
            });
            let fx = state(&s);
            assert_eq!((fx.backdrops, covered(&fx)), (1, 400 * 200), "{fx:?}");
            assert_eq!(effects_of(&s, "case").blur, skarn_ipc::model::BlurSource::Client);
        }

        // The rule denies it.
        {
            let (s, _client, window, _wall) = case("[[window_rule]]\napp_id = \"case\"\nblur = false\n", whole)?;
            assert_eq!(edge_of(&s, y(&window)), Edge::Sharp);
            assert_eq!(state(&s).backdrops, 0);
            assert_eq!(effects_of(&s, "case").blur, skarn_ipc::model::BlurSource::Off);
        }

        // The rule forces blur on the whole surface, whatever the client's region is.
        {
            let (s, _client, window, _wall) = case("[[window_rule]]\napp_id = \"case\"\nblur = true\n", "0,0,50,50")?;
            eventually("the rule's blur", || {
                settle(&s);
                match edge_of(&s, y(&window)) {
                    Edge::Blurred => Ok(()),
                    other => Err(format!("{other:?}")),
                }
            });
            let fx = state(&s);
            assert_eq!((fx.backdrops, covered(&fx)), (1, 400 * 200), "the whole geometry, not the region: {fx:?}");
            assert_eq!(effects_of(&s, "case").blur, skarn_ipc::model::BlurSource::Rule);
        }

        // `client` allows the request although client requests are off.
        {
            let (s, client, window, _wall) = case(
                "[blur]\nclient_requests = false\n\n[[window_rule]]\napp_id = \"case\"\nblur = \"client\"\n",
                "100,0,300,200",
            )?;
            // The capability is withdrawn (nobody is told to ask) but this client asked anyway.
            let caps = client.wait_json(|line| line["event"] == "bg-effect-capabilities");
            assert_eq!(caps["blur"], false, "{caps}");
            eventually("the allowed request", || {
                settle(&s);
                match edge_of(&s, y(&window)) {
                    Edge::Blurred => Ok(()),
                    other => Err(format!("{other:?}")),
                }
            });
            let fx = state(&s);
            assert_eq!((fx.backdrops, covered(&fx)), (1, 300 * 200), "{fx:?}");
            assert_eq!(effects_of(&s, "case").blur, skarn_ipc::model::BlurSource::Client);
        }

        // `client_requests = false` alone: the request is ignored.
        {
            let (s, _client, window, _wall) = case("[blur]\nclient_requests = false\n", whole)?;
            assert_eq!(edge_of(&s, y(&window)), Edge::Sharp);
            assert_eq!(state(&s).backdrops, 0);
            assert_eq!(effects_of(&s, "case").blur, skarn_ipc::model::BlurSource::Off);
        }

        // `enabled = false`: nothing, even with a rule that asks for it, and the capability is 0.
        {
            let (s, client, window, _wall) =
                case("[blur]\nenabled = false\n\n[[window_rule]]\napp_id = \"case\"\nblur = true\n", whole)?;
            let caps = client.wait_json(|line| line["event"] == "bg-effect-capabilities");
            assert_eq!((caps["flags"].clone(), caps["blur"].clone()), (json!(0), json!(false)), "{caps}");
            assert_eq!(edge_of(&s, y(&window)), Edge::Sharp);
            assert_eq!(state(&s).backdrops, 0);
            assert_eq!(effects_of(&s, "case").blur, skarn_ipc::model::BlurSource::Off);
        }
        Ok(())
    }
}

scenario! {
    /// EF-7: KDE's `org_kde_kwin_blur` with a null region (the whole surface) gives the same pixels as
    /// a `blur = true` rule on a window that asks nothing; with an `ext-background-effect` request on
    /// the same surface the ext one wins (its smaller region is what is blurred); `off` removes it.
    fn ef7_kde_blur_equals_the_whole_surface_rule() -> Result<(), Skip> {
        gate()?;
        let s = session("[[window_rule]]\napp_id = \"rule\"\nblur = true\n")?;
        let _wall = wallpaper(&s, LEFT, RIGHT, &[]);
        let (mut kde, wk) = glass_at(&s, "kde", (EDGE - 200, 260), &["--kde-blur"]);
        let line = kde.wait_json(|line| line["event"] == "kde-blur");
        assert_eq!((line["status"].clone(), line["regions"].clone()), (json!("set"), Value::Null), "{line}");
        let (_rule, wr) = glass_at(&s, "rule", (EDGE - 200, 480), &[]);
        // Both asks at once: the ext request is small and must be the one that counts.
        let (_both, wb) = glass_at(&s, "both", (860, 20), &["--bg-effect", "0,0,100,200", "--kde-blur"]);
        s.park_pointer();
        let (yk, yr) = (wk.geometry.y + 100, wr.geometry.y + 100);
        eventually("the same blur from both", || {
            let fx = settle(&s);
            if fx.backdrops != 3 {
                return Err(format!("{} backdrops", fx.backdrops));
            }
            let (pk, pr) = (profile(&s, yk), profile(&s, yr));
            check_blurred_split(&pk, 10..=120)?;
            check_blurred_split(&pr, 10..=120)?;
            for (i, (a, b)) in pk.iter().zip(&pr).enumerate() {
                if a.0.abs_diff(b.0) > 1 {
                    return Err(format!("pixel {i}: kde {} and rule {}", a.hex(), b.hex()));
                }
            }
            Ok(())
        });
        let fx = state(&s);
        let area_of = |x: i32| {
            fx.list
                .iter()
                .find(|b| b.shape.iter().any(|r| r.x >= x))
                .map(|b| b.shape.iter().map(|r| i64::from(r.width) * i64::from(r.height)).sum::<i64>())
        };
        // The ext request (100 x 200) beat KDE's null region (400 x 200).
        assert_eq!(area_of(wb.geometry.x), Some(100 * 200), "{fx:?}");
        assert_eq!(effects_of(&s, "kde").blur, skarn_ipc::model::BlurSource::Client);
        assert_eq!(effects_of(&s, "rule").blur, skarn_ipc::model::BlurSource::Rule);
        // `off` removes KDE's request at the commit.
        kde.send_line("kde-blur off");
        kde.wait_json(|line| line["event"] == "kde-blur" && line["status"] == "unset");
        eventually("kde's blur removed", || {
            let fx = state(&s);
            if fx.backdrops == 2 { Ok(()) } else { Err(format!("{} backdrops", fx.backdrops)) }
        });
        assert_eq!(effects_of(&s, "kde").blur, skarn_ipc::model::BlurSource::Off);
        Ok(())
    }
}

scenario! {
    /// EF-8: a locked session blurs nothing (L6): with a blurred window up, `lock` leaves the output
    /// showing only the lock colour, no pixel of the window, and no backdrop in `effects-state`;
    /// unlocking brings the blur back.
    fn ef8_a_locked_session_blurs_nothing() -> Result<(), Skip> {
        gate()?;
        let s = session("[[window_rule]]\napp_id = \"glass\"\nblur = true\n")?;
        let _wall = wallpaper(&s, LEFT, RIGHT, &[]);
        let (_client, window) = glass(&s, "glass", EDGE - 200, &[]);
        s.park_pointer();
        let y = window.geometry.y + 100;
        eventually("the window's blur", || {
            settle(&s);
            match edge_of(&s, y) {
                Edge::Blurred => Ok(()),
                other => Err(format!("{other:?}")),
            }
        });
        assert_eq!(state(&s).backdrops, 1);

        let mut lock = probes::spawn(&s, &["lock", "--colour", "2040c0"]);
        lock.wait_json(|line| line["event"] == "locked");
        s.wait_idle();
        let lock_colour = Rgb(0x20, 0x40, 0xc0);
        // The pointer, parked at (0, 0), is the only thing drawn over the lock surface.
        let shot = s.readback(OUT, None);
        assert!(shot.fraction(|p| p.near(lock_colour, 0)) > 0.99, "the readback: {}", shot.describe());
        let dir = s.dirs().path().join("ef8-capture.png");
        let captured = probes::capture_output(&s, OUT, &dir);
        assert!(captured.fraction(|p| p.near(lock_colour, 0)) > 0.99, "the capture: {}", captured.describe());
        let fx = state(&s);
        assert_eq!(fx.backdrops, 0, "a backdrop while locked: {:?}", fx.list);
        let jobs = fx.jobs;
        s.wait_idle();
        assert_eq!(state(&s).jobs, jobs, "a blur job ran under the lock");

        lock.send_line("unlock");
        lock.wait_json(|line| line["event"] == "unlocked");
        eventually("the blur after unlocking", || {
            settle(&s);
            match edge_of(&s, y) {
                Edge::Blurred => Ok(()),
                other => Err(format!("{other:?}")),
            }
        });
        Ok(())
    }
}

/// The effects and damage counters of what `act` caused: both are zeroed once the session is quiet, `act`
/// runs, and the counters are read when at least one frame was rendered and the output is quiet again.
fn measure(s: &Session, act: impl FnOnce()) -> (OutputEffects, skarn_e2e::testctl::OutputDamage) {
    settle(s);
    s.ctl().effects_state_reset();
    s.ctl().damage_stats_reset();
    act();
    eventually("a frame to be rendered", || {
        let frames = s.ctl().damage_stats().of(OUT).frames_rendered;
        if frames > 0 { Ok(()) } else { Err("no frame yet".into()) }
    });
    let fx = settle(s);
    (fx, s.ctl().damage_stats().of(OUT).clone())
}

/// The window rule that blurs the `glass` windows of EF-9 and EF-10.
const GLASS_RULE: &str = "[[window_rule]]\napp_id = \"glass\"\nblur = true\n";

scenario! {
    /// EF-9: idle stays idle. A blurred, translucent window over a static wallpaper: three seconds
    /// after the last commit no blur job ran, no frame was rendered and the output's counters did not
    /// move.
    fn ef9_a_blurred_window_is_idle() -> Result<(), Skip> {
        gate()?;
        let s = session(GLASS_RULE)?;
        let _wall = wallpaper(&s, LEFT, RIGHT, &[]);
        let (_client, window) = glass(&s, "glass", EDGE - 200, &[]);
        s.park_pointer();
        let y = window.geometry.y + 100;
        eventually("the blur", || {
            settle(&s);
            match edge_of(&s, y) {
                Edge::Blurred => Ok(()),
                other => Err(format!("{other:?}")),
            }
        });
        let before_fx = settle(&s);
        assert!(before_fx.jobs >= 1, "the window was never blurred: {before_fx:?}");
        s.ctl().effects_state_reset();
        s.ctl().damage_stats_reset();
        let frames = s.ctl().frame_counters(OUT);
        std::thread::sleep(Duration::from_secs(3));
        let fx = state(&s);
        let damage = s.ctl().damage_stats().of(OUT).clone();
        assert_eq!(fx.jobs, 0, "a blur job ran while idle: {fx:?}");
        assert_eq!(fx.job_pixels, 0);
        assert_eq!(damage.renders, 0, "a render while idle: {damage:?}");
        assert_eq!(damage.frames_rendered, 0, "a frame while idle: {damage:?}");
        assert_eq!(damage.damage_px_total, 0);
        assert_eq!(s.ctl().frame_counters(OUT), frames, "the output's frame counters moved");
        Ok(())
    }
}

scenario! {
    /// EF-10: damage. The window repaints (`colour`): no job, damage no larger than the window; a
    /// window beneath it paints a patch: exactly one job (reason `beneath`) over the patch grown by
    /// the reach, and the frame's damage is that rectangle (inside the blurred window); 200 pointer moves
    /// over the window: no job.
    fn ef10_blur_follows_what_is_beneath_and_nothing_else() -> Result<(), Skip> {
        gate()?;
        let s = session(GLASS_RULE)?;
        let _wall = wallpaper(&s, LEFT, RIGHT, &[]);
        // A big opaque window beneath stands in for "the layer under it" (the layer probe cannot
        // repaint a rectangle); the glass window sits inside it.
        let (mut under, wu) = place(&s, "under", [40, 120, 200], (100, 60), (800, 500), &[]);
        let (mut glass_client, wg) = glass_at(&s, "glass", (300, 200), &[]);
        s.park_pointer();
        let y = wg.geometry.y + 100;
        eventually("the blur", || {
            settle(&s);
            if state(&s).backdrops == 1 { Ok(()) } else { Err("no backdrop".into()) }
        });
        let _ = (y, &wu);

        // The glass window repaints: its own pixels, no blur.
        let (fx, damage) = measure(&s, || glass_client.send_line("colour 303030"));
        assert_eq!(fx.jobs, 0, "the window's own repaint re-blurred: {fx:?}");
        assert!(
            damage.damage_px_total <= 400 * 200 + 400,
            "the window's repaint damaged {} px (the window is {}): {:?}",
            damage.damage_px_total,
            400 * 200,
            damage.last_rects
        );

        // A patch in the window beneath, 40 x 40 inside the glass window's area.
        let reach = i64::from(state(&s).list[0].reach);
        let (fx, damage) = measure(&s, || under.send_line("patch 250 180 40x40 ff8000"));
        assert_eq!(fx.jobs, 1, "one patch beneath must be one job: {fx:?}");
        assert_eq!(fx.reasons.last().map(String::as_str), Some("beneath"), "{:?}", fx.reasons);
        let side = 40 + 2 * reach;
        // The job re-blurs the backdrop's picture (the whole region and its reach), which holds the patch.
        assert!(fx.job_pixels >= (side * side) as u64, "the job does not cover the patch grown by the reach: {fx:?}");
        assert_eq!(
            damage.damage_px_total,
            (side * side) as u64,
            "the frame's damage is the patch grown by the reach, inside the window: {:?}",
            damage.last_rects
        );
        let bounds = damage.bounds.expect("bounds");
        assert_eq!(
            (bounds.x, bounds.y, bounds.width, bounds.height),
            (
                (wu.geometry.x + 250 - reach as i32),
                (wu.geometry.y + 180 - reach as i32),
                side as i32,
                side as i32
            ),
            "{bounds:?}"
        );

        // 200 pointer moves over the window: no job.
        let (fx, _damage) = measure(&s, || {
            for n in 0..200 {
                s.ctl().pointer_move(f64::from(wg.geometry.x + 20 + n), f64::from(wg.geometry.y + 20 + n / 2));
            }
        });
        assert_eq!(fx.jobs, 0, "the pointer re-blurred: {fx:?}");
        assert_eq!(fx.budget_deferred, 0);
        Ok(())
    }
}

scenario! {
    /// EF-11: stacked blurs. A blurred window B inside a blurred window A, over the split: B's backdrop
    /// is the blur of what is beneath it including A's already blurred one (so it is wider than A's
    /// alone, and still the closed form: point-symmetric in linear light, scaled by what A's glass lets
    /// through).
    fn ef11_a_blur_over_a_blur() -> Result<(), Skip> {
        gate()?;
        let s = session("[[window_rule]]\napp_id = \"stack.*\"\nblur = true\n")?;
        let _wall = wallpaper(&s, LEFT, RIGHT, &[]);
        let alpha = GLASS.to_string();
        let opts = ["--alpha", alpha.as_str()];
        let (_a, wa) = place(&s, "stack.a", BLACK, (EDGE - 300, 150), (600, 300), &opts);
        let (_b, wb) = place(&s, "stack.b", BLACK, (EDGE - 200, 200), (400, 200), &opts);
        s.park_pointer();
        let (ya, yb) = (wa.geometry.y + 20, wb.geometry.y + 100);
        let (single, double) = eventually("both blurs", || {
            let fx = settle(&s);
            if fx.backdrops != 2 {
                return Err(format!("{} backdrops", fx.backdrops));
            }
            Ok((profile(&s, ya), profile(&s, yb)))
        });
        // A alone: the closed form of one blur.
        let widths = |p: &[Rgb]| {
            let (lo, hi) = (f64::from(p[0].0), f64::from(p[p.len() - 1].0));
            let span = hi - lo;
            p.iter()
                .filter(|q| f64::from(q.0) > lo + 0.1 * span && f64::from(q.0) < lo + 0.9 * span)
                .count()
        };
        eventually("A's single blur", || check_blurred_split(&single, 10..=120));
        // B sees A through A's glass in linear light: 80 % of the doubly blurred split.
        let w1 = widths(&single);
        let w2 = widths(&double);
        assert!(w2 * 10 >= w1 * 13, "B's blur is not wider than A's alone: {w2} px against {w1}");
        let (a, b) = (f64::from(LEFT[0]), f64::from(RIGHT[0]));
        let total = linear(a) + linear(b);
        let centre = double.len() / 2;
        let through = GLASS_SHOWS;
        // Far ends: the flat colours, through A's glass (in the encoded display blend, B's own glass
        // twice over A's: A is blended in linear light inside B's picture, and B's in the display's).
        let lin_far_left = 0.8 * linear(a);
        let have_left = linear(f64::from(double[0].0) / through);
        assert!((have_left - lin_far_left).abs() <= 0.02, "left end: {have_left:.4} against {lin_far_left:.4}");
        for d in 0..SPAN as usize {
            let sum = linear(f64::from(double[centre + d].0) / through)
                + linear(f64::from(double[centre - 1 - d].0) / through);
            assert!(
                (sum - 0.8 * total).abs() <= 0.035 * total,
                "d = {d}: the linear sum is {sum:.4}, expected {:.4}",
                0.8 * total
            );
        }
        Ok(())
    }
}

scenario! {
    /// EF-12: xray. Two xray windows share one blur: a change of what is below all windows (a new
    /// wallpaper) costs one job for both, and a window moving under them costs none.
    fn ef12_xray_windows_share_one_job() -> Result<(), Skip> {
        gate()?;
        let s = session("[[window_rule]]\napp_id = \"x\\\\..*\"\nblur = true\nblur_xray = true\n")?;
        let _wall = wallpaper(&s, LEFT, RIGHT, &[]);
        // An ordinary opaque window beneath the xray ones (mapped first, so they are above it).
        let (mut plain, wp) = place(&s, "plain", [40, 120, 200], (100, 60), (800, 500), &[]);
        let alpha = GLASS.to_string();
        let opts = ["--alpha", alpha.as_str()];
        let (_a, wa) = place(&s, "x.a", BLACK, (200, 100), (400, 200), &opts);
        let (_b, wb) = place(&s, "x.b", BLACK, (500, 350), (400, 200), &opts);
        s.park_pointer();
        let fx = eventually("two xray backdrops", || {
            let fx = settle(&s);
            if fx.backdrops == 2 { Ok(fx) } else { Err(format!("{} backdrops", fx.backdrops)) }
        });
        assert!(fx.list.iter().all(|b| b.xray), "{:?}", fx.list);
        let _ = (&wa, &wb);

        // A new wallpaper over the old: one job for the both.
        let pixel_before = sample(&s, 1200, 40);
        let mut second = None;
        let (fx, _) = measure(&s, || {
            second = Some(s.spawn(&[
                "e2e-probe", "layer", "--output", OUT, "--background", "--fill", "--namespace", "wall-two", "--split",
                "208040", "e0e040",
            ]));
            wait_pixel(&s, "the new wallpaper", 1200, 40, exact([0xe0, 0xe0, 0x40]), 1.0);
        });
        let _second = second;
        assert_ne!(sample(&s, 1200, 40), pixel_before);
        assert_eq!(fx.jobs, 1, "two xray windows must share the job of a wallpaper change: {fx:?}");
        assert_eq!(fx.reasons.last().map(String::as_str), Some("beneath"), "{:?}", fx.reasons);

        // A window moving below them (and above the wallpaper): nothing re-blurs.
        let (fx, _) = measure(&s, || {
            s.ipc()
                .action(json!({ "move-window": { "id": wp.id, "x": 400, "y": 120 } }))
                .expect("move-window failed");
            plain.send_line("colour 4080c0");
        });
        assert_eq!(fx.jobs, 0, "a window moved under xray windows: {fx:?}");
        Ok(())
    }
}

/// Runs the IPC action `action` and waits for the `window-changed` event that names `effects` for
/// `id` (the change an action makes is announced, so a client need not poll).
fn act_and_hear(s: &Session, id: impl serde::Serialize, action: Value) -> Value {
    let id = json!(id);
    let mark = s.ipc().mark();
    s.ipc()
        .action(action.clone())
        .unwrap_or_else(|err| panic!("{action} failed: {err}"));
    s.ipc().wait_for_after(
        mark,
        |e| {
            e["event"] == "window-changed"
                && e["window"]["id"] == id
                && e["changed"].as_array().is_some_and(|c| c.contains(&json!("effects")))
        },
        PATIENCE,
    )
}

scenario! {
    /// EF-13: the IPC. `set-window-opacity` and `set-window-blur` (`off`, `reset`, `on`, `toggle`,
    /// `client`) change what the window shows and what its `effects` object says, each change comes as a
    /// `window-changed` naming `effects`, the rules that matched are listed by index, and a bad opacity
    /// is refused.
    fn ef13_ipc_controls_and_reports_the_effects() -> Result<(), Skip> {
        gate()?;
        let s = session(
            "[[window_rule]]\napp_id = \"nothing\"\nopacity = 0.5\n\n\
             [[window_rule]]\napp_id = \"ipc.a\"\nopacity = 0.8\n\n\
             [[window_rule]]\napp_id = \"ipc.g\"\nblur = \"client\"\n",
        )?;
        s.ipc().require_events()?;
        let _wall = wallpaper(&s, LEFT, RIGHT, &[]);
        let a = [0xff, 0x20, 0x80];
        let behind = exact(LEFT);
        let (_a, wa) = place(&s, "ipc.a", a, (100, 100), (300, 200), &[]);
        let (_g, wg) = glass(&s, "ipc.g", EDGE - 200, &["--bg-effect", "0,0,400,200"]);
        s.park_pointer();
        let (xa, ya) = (wa.geometry.x + 150, wa.geometry.y + 100);
        let yg = wg.geometry.y + 100;

        // What the rules made of them.
        let fa = effects_of(&s, "ipc.a");
        assert_eq!((fa.opacity, fa.blur, fa.rules.clone()), (0.8, skarn_ipc::model::BlurSource::Off, vec![2]));
        let fg = effects_of(&s, "ipc.g");
        assert_eq!(fg.rules, vec![3], "{fg:?}");
        assert_eq!(fg.opacity, 1.0);
        wait_pixel(&s, "the rule's opacity", xa, ya, blend(a, 0.8, behind), 1.5);

        // set-window-opacity: the pixels, the object and the event.
        let event = act_and_hear(&s, &wa.id, json!({ "set-window-opacity": { "opacity": 0.6, "id": wa.id } }));
        assert_eq!(event["window"]["effects"]["opacity"], json!(0.6), "{event}");
        wait_pixel(&s, "the overridden opacity", xa, ya, blend(a, 0.6, behind), 1.5);
        assert_eq!(effects_of(&s, "ipc.a").opacity, 0.6);
        assert_eq!(effects_of(&s, "ipc.a").rules, vec![2], "an override does not hide the rules");
        // It survives a reload (the rules are re-evaluated under it).
        let text = std::fs::read_to_string(s.config_path()).unwrap();
        reload(&s, &text).expect("reload-config failed");
        s.wait_idle();
        assert_eq!(effects_of(&s, "ipc.a").opacity, 0.6, "the override did not survive a reload");
        wait_pixel(&s, "the opacity after a reload", xa, ya, blend(a, 0.6, behind), 1.5);
        // `reset` gives the rule's back.
        act_and_hear(&s, &wa.id, json!({ "set-window-opacity": { "opacity": "reset", "id": wa.id } }));
        wait_pixel(&s, "the rule's opacity again", xa, ya, blend(a, 0.8, behind), 1.5);
        assert_eq!(effects_of(&s, "ipc.a").opacity, 0.8);
        // An opacity out of range is refused.
        let err = s.ipc().action(json!({ "set-window-opacity": { "opacity": 2.0, "id": wa.id } })).expect_err("2.0");
        assert!(err.to_string().contains("invalid-params"), "{err}");
        let err = s.ipc().action(json!({ "set-window-opacity": { "opacity": 0.05, "id": wa.id } })).expect_err("0.05");
        assert!(err.to_string().contains("invalid-params"), "{err}");

        // set-window-blur: the client's request shows first (rule 3 is `client`).
        use skarn_ipc::model::BlurSource::{Client, Off, Rule};
        let _ = Rule;
        let blur = |s: &Session| effects_of(s, "ipc.g").blur;
        let shows = |s: &Session, want: Edge, what: &str| {
            eventually(what, || {
                settle(s);
                let got = edge_of(s, yg);
                if got == want { Ok(()) } else { Err(format!("{got:?}")) }
            })
        };
        shows(&s, Edge::Blurred, "the client's blur");
        assert_eq!(blur(&s), Client);
        let set = |state: &str| {
            act_and_hear(&s, &wg.id, json!({ "set-window-blur": { "state": state, "id": wg.id } }))
        };
        set("off");
        shows(&s, Edge::Sharp, "blur off");
        assert_eq!((blur(&s), state(&s).backdrops), (Off, 0));
        set("reset");
        shows(&s, Edge::Blurred, "blur reset");
        assert_eq!(blur(&s), Client);
        set("on");
        shows(&s, Edge::Blurred, "blur on");
        assert_eq!(blur(&s), skarn_ipc::model::BlurSource::Ipc);
        set("toggle");
        shows(&s, Edge::Sharp, "blur toggled off");
        assert_eq!(blur(&s), Off);
        set("toggle");
        shows(&s, Edge::Blurred, "blur toggled on");
        assert_eq!(blur(&s), skarn_ipc::model::BlurSource::Ipc);
        set("client");
        shows(&s, Edge::Blurred, "blur by the client's request only");
        assert_eq!(blur(&s), Client);
        // `reset` where nothing changes is no change, and no event.
        s.ipc().action(json!({ "set-window-blur": { "state": "reset", "id": wg.id } })).expect("reset");
        assert_eq!(blur(&s), Client);
        // The same through the focused window: the last mapped is the glass window.
        s.ipc().action(json!({ "set-window-blur": "off" })).expect("set-window-blur on the focused window");
        shows(&s, Edge::Sharp, "blur off on the focused window");
        Ok(())
    }
}

/// A screenshot of `target` (the IPC method's `target`) written to a file of the session; the image.
fn screenshot(s: &Session, name: &str, target: Value) -> Image {
    let path = s.dirs().path().join(name);
    s.ipc()
        .request("screenshot", json!({ "target": target, "save": { "file": path } }))
        .unwrap_or_else(|err| panic!("the screenshot {target} failed: {err}"));
    wait_until("a complete PNG", PATIENCE, || Image::load(&path).ok())
}

scenario! {
    /// EF-15 (L5): a screenshot of the output contains the blur (its window area is what the display
    /// shows, a blurred edge); a screenshot of the window is the client's own pixels, with no blur and
    /// no rule applied.
    fn ef15_captures_show_what_the_display_shows() -> Result<(), Skip> {
        gate()?;
        let s = session(GLASS_RULE)?;
        let _wall = wallpaper(&s, LEFT, RIGHT, &[]);
        let (_client, window) = glass(&s, "glass", EDGE - 200, &[]);
        s.park_pointer();
        let y = window.geometry.y + 100;
        eventually("the blur", || {
            settle(&s);
            match edge_of(&s, y) {
                Edge::Blurred => Ok(()),
                other => Err(format!("{other:?}")),
            }
        });

        // The output still: the display's window area, blur included.
        let still = screenshot(&s, "ef15-output.png", json!({ "output": OUT }));
        assert_eq!((still.width, still.height), (WIDTH as u32, HEIGHT as u32), "{}", still.describe());
        let across: Vec<Rgb> = (EDGE - SPAN..EDGE + SPAN).map(|x| still.pixel(x as u32, y as u32)).collect();
        check_blurred_split(&across, 10..=120).unwrap_or_else(|why| panic!("the output screenshot: {why}"));
        let g = window.geometry;
        let area = LogicalRect::new(g.x, g.y, g.width, g.height);
        let shown = s.readback(OUT, Some(area));
        let taken = still.crop(g.x as u32, g.y as u32, g.width as u32, g.height as u32);
        let differing = shown.differences(&taken, 1, |_, _| false);
        assert!(differing.is_empty(), "{} pixels of the screenshot differ from the display: {:?}", differing.len(), &differing[..differing.len().min(5)]);

        // The window's own screenshot: one flat colour (the client's), no blur from behind.
        let own = screenshot(&s, "ef15-window.png", json!({ "window": window.id }));
        assert_eq!((own.width, own.height), (g.width as u32, g.height as u32), "{}", own.describe());
        let first = own.pixel(0, 0);
        assert!(own.all_near(first, 1), "the window's screenshot is not one flat colour: {}", own.describe());
        // And it is not what the display shows there (the display's window area has the edge in it).
        assert_ne!(own.pixel(own.width / 2 - 1, 100), still.pixel((EDGE - 1) as u32, y as u32), "the window screenshot shows the blur");
        Ok(())
    }
}

scenario! {
    /// EF-16: an X11 window matches by `x11_class`: the rule's opacity applies to the one class and not
    /// to another (a private Xwayland; skipped without one).
    fn ef16_x11_class_rule_applies_opacity() -> Result<(), Skip> {
        gate()?;
        let s = session_with(
            SessionBuilder::new().xwayland(),
            "[[window_rule]]\nx11_class = \"fx-x11\"\nopacity = 0.5\n",
        )?;
        let _wall = wallpaper(&s, LEFT_COLOUR, LEFT_COLOUR, &[]);
        let green = [0x00, 0xff, 0x00];
        let x11 = s.spawn(&["e2e-x11-window", "--class", "fx-x11", "--colour", "00ff00", "--size", "300x200"]);
        x11.wait_json(|line| line["event"] == "mapped");
        let w = s.wait_window(|w| w.xwayland && w.app_id == "fx-x11" && w.visible);
        s.ipc().action(json!({ "move-window": { "id": w.id, "x": 100, "y": 100 } })).expect("move-window failed");
        let other = s.spawn(&["e2e-x11-window", "--class", "fx-other", "--colour", "00ff00", "--size", "300x200"]);
        other.wait_json(|line| line["event"] == "mapped");
        let o = s.wait_window(|w| w.xwayland && w.app_id == "fx-other" && w.visible);
        s.ipc().action(json!({ "move-window": { "id": o.id, "x": 600, "y": 100 } })).expect("move-window failed");
        s.park_pointer();
        let at = |id: &str| {
            let g = window_by_id(&s, id).geometry;
            (g.x + g.width / 2, g.y + g.height / 2)
        };
        let (xa, ya) = eventually("the windows placed", || {
            let (ga, go) = (window_by_id(&s, &w.id).geometry, window_by_id(&s, &o.id).geometry);
            if (ga.x, ga.y) == (100, 100) && (go.x, go.y) == (600, 100) { Ok(at(&w.id)) } else { Err(format!("{ga:?} {go:?}")) }
        });
        wait_pixel(&s, "the X11 window at 50 %", xa, ya, blend(green, 0.5, exact(LEFT_COLOUR)), 1.5);
        let (xo, yo) = at(&o.id);
        wait_pixel(&s, "the other class untouched", xo, yo, exact(green), 0.0);
        assert_eq!(window_by_id(&s, &w.id).effects.opacity, 0.5);
        assert_eq!(window_by_id(&s, &w.id).effects.rules, vec![1]);
        assert_eq!(window_by_id(&s, &o.id).effects.opacity, 1.0);
        Ok(())
    }
}

/// The window with `id`.
fn window_by_id(s: &Session, id: &str) -> Window {
    s.ipc()
        .windows()
        .into_iter()
        .find(|w| w.id == id)
        .unwrap_or_else(|| panic!("no window {id}"))
}

scenario! {
    /// EF-17 (L3): on an HDR (PQ) output a 0 / 1000 cd/m² split under a blurred window has the
    /// linear-light mean at its edge: the blur happens in linear light (the midpoint is near 500 cd/m²,
    /// where a blur of the PQ codes would give about 90), and the profile is point-symmetric in linear
    /// light. Skipped when the headless backend does not give an HDR output.
    fn ef17_blur_is_in_linear_light_on_an_hdr_output() -> Result<(), Skip> {
        gate()?;
        let config = format!("{PURE}\n[outputs.{OUT}]\nhdr = \"on\"\n\n{GLASS_RULE}");
        let s = SessionBuilder::new().no_outputs().hdr_output(OUT, WIDTH, HEIGHT, 60).config(&config).start()?;
        let pq = s.spawn(&["e2e-pq-window", "--app-id", "hdrwall", "--size", "1000x500", "--nits", "0", "--highlight", "1000"]);
        let ready = pq.wait_json(|line| line["event"] == "ready" || line.get("error").is_some());
        assert_eq!(ready["event"], "ready", "{ready}");
        let wall = s.wait_window(|w| w.app_id == "hdrwall" && w.visible);
        let (_glass, glass) = {
            let centre = wall.geometry.x + wall.geometry.width / 2;
            glass_at(&s, "glass", (centre - 200, wall.geometry.y + 100), &[])
        };
        s.park_pointer();
        s.wait_idle();
        let edge = wall.geometry.x + wall.geometry.width / 2;
        let y = glass.geometry.y + 100;
        let path = s.dirs().path().join("ef17.png");
        let encoding = s.ctl().readback(OUT, &path, Some(LogicalRect::new(0, 0, 8, 8))).encoding;
        if encoding != "pq16" {
            return Err(skarn_e2e::tools::skip(format!("the headless output is {encoding}, not an HDR (PQ) one")));
        }
        // PQ code to cd/m² of what is behind the window (its 20 % undone).
        let nits = |sample: u16| image::pq_to_nits(f64::from(sample) / 65535.0 / GLASS_SHOWS);
        let take = |s: &Session| {
            s.ctl().readback(OUT, &path, Some(LogicalRect::new(edge - SPAN, y, 2 * SPAN, 1)));
            let image = Image::load(&path).unwrap_or_else(|err| panic!("{err}"));
            assert_eq!(image.depth, 16);
            (0..image.width).map(|x| nits(image.samples(x, 0)[0])).collect::<Vec<f64>>()
        };
        let profile = eventually("the blurred HDR edge", || {
            let fx = settle(&s);
            if fx.backdrops != 1 {
                return Err(format!("{} backdrops: {:?}", fx.backdrops, fx.failures));
            }
            let p = take(&s);
            let c = p.len() / 2;
            // Wait for the blur: the pixels next to the edge are in between.
            if p[c - 1] > 20.0 && p[c] < 980.0 { Ok(p) } else { Err(format!("{:.1} then {:.1} cd/m2", p[c - 1], p[c])) }
        });
        let c = profile.len() / 2;
        assert!(profile[0] < 15.0, "left end {:.1} cd/m2, not black", profile[0]);
        assert!((profile[profile.len() - 1] - 1000.0).abs() <= 30.0, "right end {:.1} cd/m2", profile[profile.len() - 1]);
        let mid = (profile[c - 1] + profile[c]) / 2.0;
        assert!((mid - 500.0).abs() <= 30.0, "the midpoint is {mid:.1} cd/m2: the linear mean is 500 (a blur of the PQ codes gives about 90)");
        for d in 0..SPAN as usize {
            let sum = profile[c + d] + profile[c - 1 - d];
            assert!((sum - 1000.0).abs() <= 45.0, "d = {d}: {:.1} + {:.1} is not 1000 cd/m2", profile[c - 1 - d], profile[c + d]);
        }
        for i in 1..profile.len() {
            assert!(profile[i] + 8.0 >= profile[i - 1], "the profile falls at {i}: {:.1} then {:.1}", profile[i - 1], profile[i]);
        }
        Ok(())
    }
}

/// The panel session of EF-14: a translucent bar over the wallpaper, blurred by `effects`.
/// The session's config with `from` replaced by `to`.
fn on_text(s: &Session, from: &str, to: &str) -> String {
    let text = std::fs::read_to_string(s.config_path()).expect("the session's config");
    assert!(text.contains(from), "the config has no {from:?}:\n{text}");
    text.replace(from, to)
}

const PANEL_GLASS: &str = r##"
[decorations]
panel_background = "#00000033"
panel_border = "#00000000"
panel_card = "#00000000"
panel_popup_background = "#00000033"

[panel.wallpaper]
enable = false
"##;

/// How sharp the step across a row of pixels is: the largest difference of two neighbours over the
/// whole difference between the two ends (1 for an edge, a small fraction for a blurred one).
fn sharpness(p: &[Rgb]) -> f64 {
    let total = (f64::from(p[p.len() - 1].0) - f64::from(p[0].0)).abs();
    let step = p
        .windows(2)
        .map(|w| (f64::from(w[1].0) - f64::from(w[0].0)).abs())
        .fold(0.0, f64::max);
    if total == 0.0 { 0.0 } else { step / total }
}

scenario! {
    /// EF-14: the panel. With `[panel.effects.bar] blur = true` and a translucent `panel_background`
    /// the bar's pixels over the split wallpaper are the closed form of the blur (the bar shares one
    /// xray backdrop); with the rule off the same row is a sharp edge. Opening the launcher with
    /// `[panel.effects.launcher] blur = true` over a window with an edge blurs that window under the
    /// card; with it off the edge shows sharp.
    fn ef14_the_panel_blurs_its_bar_and_launcher() -> Result<(), Skip> {
        gate()?;
        // `mixer` blurs only to lift the popups' colour clamp (an opaque card would hide the window
        // whatever the launcher does: popups are at least 90 % opaque unless a popup table blurs), so that the
        // launcher's own switch is the only difference between the two states.
        let start = format!(
            "{PANEL_GLASS}\n[panel.effects.bar]\nblur = true\n\n[panel.effects.mixer]\nblur = true\n\n\
             [panel.effects.launcher]\nblur = false\n"
        );
        let s = session_with(SessionBuilder::new().panel(), &start)?;
        let _wall = wallpaper(&s, LEFT, RIGHT, &[]);
        s.park_pointer();
        let bar = eventually("the bar", || s.panel_layout(OUT).bar.ok_or_else(|| "no bar".to_owned()));
        let y = bar.y + 10;
        // No widget of the bar is within 80 px of the wallpaper's edge, so the row is the backdrop alone.
        let layout = s.panel_layout(OUT);
        assert!(
            layout.anchors.iter().all(|a| a.rect.x + a.rect.width < EDGE - SPAN || a.rect.x > EDGE + SPAN),
            "a widget in the way of the bar's profile: {:?}",
            layout.anchors
        );
        eventually("the bar's blur", || {
            let fx = settle(&s);
            if fx.backdrops != 1 {
                return Err(format!("{} backdrops", fx.backdrops));
            }
            check_profile(&profile(&s, y), GLASS_SHOWS, 10..=120)
        });
        let fx = state(&s);
        // One backdrop over the bar's rectangle, xray (the bar's default): below every window.
        assert_eq!(fx.list[0].shape, vec![bar], "{:?}", fx.list[0]);
        assert!(fx.list[0].xray, "the bar's backdrop is not xray: {:?}", fx.list[0]);
        // The same at the top and the bottom of the bar.
        for dy in [2, bar.height - 3] {
            let rows = profile(&s, bar.y + dy);
            check_profile(&rows, GLASS_SHOWS, 10..=120).unwrap_or_else(|why| panic!("row {dy} of the bar: {why}"));
        }

        // The launcher over a window that has an edge in it (the launcher's blur is off in the file
        // the session started with: first the sharp rows, then the blur turned on by a reload).
        let (mut under, wu) = place(&s, "under", LEFT, (100, 80), (700, 590), &[]);
        under.send_line("patch 348 0 352x590 d0d0d0");
        let edge = wu.geometry.x + 348;
        s.ctl().tap("Super+space");
        s.anchor(OUT, "launcher:search");
        let popup = eventually("the launcher's card", || {
            s.panel_layout(OUT).popup("launcher").map(|p| p.rect).ok_or_else(|| "no launcher popup".to_owned())
        });
        // The rows of the card where the window's edge shows through (the rest is the card's text and
        // controls): every fourth row of the card's part over the window.
        let (y0, y1) = (popup.y.max(wu.geometry.y + 4), (popup.y + popup.height).min(wu.geometry.y + 586));
        let strip = LogicalRect::new(edge - 60, y0, 120, y1 - y0);
        let sharp_rows = eventually("the window's edge through the card", || {
            s.wait_idle();
            let image = s.readback(OUT, Some(strip));
            let rows: Vec<i32> = (0..image.height as i32)
                .step_by(4)
                .filter(|&y| {
                    let p: Vec<Rgb> = (0..image.width).map(|x| image.pixel(x, y as u32)).collect();
                    let (first, last) = (f64::from(p[0].0), f64::from(p[p.len() - 1].0));
                    // A clean step: flat on both sides (no text of the card in the row) and big.
                    let flat = |part: &[Rgb], level: f64| part.iter().all(|q| (f64::from(q.0) - level).abs() <= 2.0);
                    let quarter = p.len() / 4;
                    sharpness(&p) >= 0.6
                        && (last - first).abs() >= 30.0
                        && flat(&p[..quarter], first)
                        && flat(&p[p.len() - quarter..], last)
                })
                .collect();
            if rows.len() >= 5 { Ok(rows) } else { Err(format!("only {} rows show a sharp edge", rows.len())) }
        });
        assert_eq!(state(&s).backdrops, 1, "the launcher is not blurred yet: only the bar's backdrop");

        // The launcher's blur on: the same rows are soft, and a second backdrop covers the card.
        let blurred = on_text(&s, "[panel.effects.launcher]\nblur = false", "[panel.effects.launcher]\nblur = true");
        reload(&s, &blurred).expect("reload-config failed");
        if s.panel_layout(OUT).popup("launcher").is_none() {
            s.ctl().tap("Super+space");
        }
        eventually("the launcher over the window, blurred", || {
            let fx = settle(&s);
            if fx.backdrops != 2 {
                return Err(format!("{} backdrops", fx.backdrops));
            }
            let image = s.readback(OUT, Some(strip));
            let mut worst = 0.0f64;
            for &y in &sharp_rows {
                let p: Vec<Rgb> = (0..image.width).map(|x| image.pixel(x, y as u32)).collect();
                worst = worst.max(sharpness(&p));
            }
            if worst <= 0.25 { Ok(()) } else { Err(format!("the edge under the card is still sharp ({worst:.2})")) }
        });
        let fx = state(&s);
        let card = fx.list.iter().find(|b| b.shape != vec![bar]).expect("the launcher's backdrop");
        let (x0, y0) = (card.shape.iter().map(|r| r.x).min().unwrap(), card.shape.iter().map(|r| r.y).min().unwrap());
        assert_eq!((x0, y0), (popup.x, popup.y), "the backdrop is not the launcher's card: {card:?}");
        assert!(!card.xray, "a popup's backdrop sees the windows: {card:?}");

        // The launcher closed (its shadow would darken the bar), the bar's rule off: the bar's edge is
        // sharp and no backdrop is left.
        s.ctl().tap("Escape");
        eventually("the launcher closed", || {
            if s.panel_layout(OUT).popup("launcher").is_none() { Ok(()) } else { Err("still open".to_owned()) }
        });
        let bar_off = on_text(&s, "[panel.effects.bar]\nblur = true", "[panel.effects.bar]\nblur = false");
        reload(&s, &bar_off).expect("reload-config failed");
        eventually("the bar without blur", || {
            let fx = settle(&s);
            if fx.backdrops != 0 {
                return Err(format!("{} backdrops", fx.backdrops));
            }
            close(sample(&s, EDGE - 1, y), [f64::from(LEFT[0]) * GLASS_SHOWS; 3], 1.5)?;
            close(sample(&s, EDGE, y), [f64::from(RIGHT[0]) * GLASS_SHOWS; 3], 1.5)
        });
        Ok(())
    }
}
