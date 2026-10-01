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
use skarn_e2e::testctl::{OutputEffects, Press};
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
    let text = if config.contains("[blur]") { config.to_owned() } else { format!("{PURE}\n{config}") };
    builder.no_outputs().output(OUT, WIDTH as i32, HEIGHT as i32, 60).config(&text).start()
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

/// The alpha an `--alpha A` buffer really has: the byte over 255.
fn byte_alpha(a: f32) -> f64 {
    f64::from((a * 255.0).round()) / 255.0
}

/// The premultiplied colour byte of an `--alpha` window (`round(c * a / 255)`) over 255.
fn premultiplied(colour: [u8; 3], a: f32) -> [f64; 3] {
    let byte = f64::from((a * 255.0).round());
    colour.map(|c| (f64::from(c) * byte / 255.0).round())
}

/// A translucent window over `behind`: the exact blend of a premultiplied `--alpha` window.
fn translucent(colour: [u8; 3], a: f32, behind: [f64; 3]) -> [f64; 3] {
    let pm = premultiplied(colour, a);
    let alpha = byte_alpha(a);
    [0, 1, 2].map(|n| pm[n] + behind[n] * (1.0 - alpha))
}

/// The wallpaper: a `--split` background layer (`extra` adds probe options), painted on the output
/// once this returns.
fn wallpaper(s: &Session, left: [u8; 3], right: [u8; 3], extra: &[&str]) -> Client {
    let (l, r) = (Rgb(left[0], left[1], left[2]).hex(), Rgb(right[0], right[1], right[2]).hex());
    let mut args =
        vec!["e2e-probe", "layer", "--output", OUT, "--background", "--fill", "--namespace", WALLPAPER, "--split"];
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
fn place(s: &Session, app_id: &str, rgb: [u8; 3], at: (i32, i32), size: (i32, i32), options: &[&str]) -> (Client, Window) {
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
            Some(b) => Err(format!("backdrop {} is {} ({:?}); planned jobs {}", b.owner, b.state, b.reason, fx.planned_jobs)),
            None if fx.planned_jobs > 0 => Err(format!("{} planned jobs", fx.planned_jobs)),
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

/// The session's own config text (what the harness generated) with `extra` appended.
fn config_with(s: &Session, extra: &str) -> String {
    let mut text = std::fs::read_to_string(s.config_path()).expect("the session's config");
    text.push('\n');
    text.push_str(extra);
    text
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
        eventually("a, fullscreen and inactive, at `opacity_fullscreen`", || {
            close(sample(&s, WIDTH - 40, 40), blend(a, 0.7, [0.0; 3]), 1.5)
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
