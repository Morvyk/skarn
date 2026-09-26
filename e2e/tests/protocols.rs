//! The window-management protocols end to end (04 §4.7, "Protocols"): PR-1 and PR-3 are
//! S1.QS.6's, PR-2, PR-6, PR-7 and PR-9 S1.TEST.8's, PR-4 S1.WM.13's, PR-5 S1.WM.15's, PR-8
//! S1.WM.9's (contract A32). Each owner appends its scenarios here.
//!
//! Scenarios are written with `skarn_e2e::scenario!` and begin with `gate()?` (contract A32).
//! The protocol clients are `e2e-probe`'s subcommands (`skarn_e2e::probes`): `wlr-toplevels`,
//! `ext-workspaces`, `lock`, `idle`, `export-frame`; `e2e-solid-window --inhibit-idle` is the
//! video player holding an idle inhibitor.

use std::time::Duration;

use serde_json::json;
use skarn_e2e::*;

/// One hyprland-toplevel-export frame of the window with `app_id`, through `e2e-probe
/// export-frame` (a first copy, with `ignore_damage` set as Quickshell's first is), saved among
/// the session's files as `export-<name>.png`.
fn export_frame(s: &Session, app_id: &str, name: &str) -> Image {
    let path = s.dirs().path().join(format!("export-{name}.png"));
    let text = path.to_string_lossy().into_owned();
    probes::run(s, &["export-frame", "--app-id", app_id, "--out", &text], PATIENCE);
    Image::load(&path).unwrap_or_else(|err| panic!("{err}"))
}

/// Asserts that an export frame shows the red window: all of it red but a thin border, where
/// a fractional scale may blend the edge.
fn assert_red(image: &Image, what: &str) {
    let inner = image.crop(4, 4, image.width - 8, image.height - 8);
    assert!(inner.all_near(Rgb(255, 0, 0), 1), "{what}: {}", inner.describe());
}

scenario! {
    /// PR-8: hyprland-toplevel-export. A frame of a red window is red; a minimized window and one
    /// on a hidden workspace still give frames; previews never show the sharing indicator
    /// (`[capture] indicator_previews` is false by default).
    fn pr8_toplevel_export() -> Result<(), Skip> {
        gate()?;
        let s = SessionBuilder::new().start()?;
        let _red = s.solid_window("red", [255, 0, 0]);
        let window = s.wait_window(|w| w.app_id == "red" && w.visible);
        s.park_pointer();
        s.wait_idle();
        let outputs = s.ipc().outputs();
        let output = outputs.iter().find(|o| o.name == "HEADLESS-1").expect("HEADLESS-1");
        // Where the sharing pill would be: the top-right corner.
        let corner = LogicalRect::new(output.logical.width - 320, 0, 320, 80);
        let before = s.readback("HEADLESS-1", Some(corner));

        let shown = export_frame(&s, "red", "shown");
        let scale = output.scale;
        let expected = (
            (f64::from(window.geometry.width) * scale).round() as u32,
            (f64::from(window.geometry.height) * scale).round() as u32,
        );
        assert_eq!((shown.width, shown.height), expected, "the client area at the output's scale");
        assert_red(&shown, "a shown window");

        s.ipc()
            .action(json!({ "minimize-window": { "id": window.id, "state": "on" } }))
            .expect("minimize-window failed");
        s.wait_window(|w| w.app_id == "red" && w.minimized);
        assert_red(&export_frame(&s, "red", "minimized"), "a minimized window");

        s.ipc()
            .action(json!({ "restore-window": { "id": window.id } }))
            .expect("restore-window failed");
        s.wait_window(|w| w.app_id == "red" && !w.minimized);
        s.ipc()
            .action(json!({ "move-window-to-workspace": { "workspace": 2, "id": window.id, "follow": false } }))
            .expect("move-window-to-workspace failed");
        s.wait_window(|w| w.app_id == "red" && !w.visible && !w.minimized);
        assert_red(&export_frame(&s, "red", "hidden"), "a window on a hidden workspace");

        // No preview was screen sharing: the corner is as it was, and nothing is listed.
        s.wait_idle();
        let after = s.readback("HEADLESS-1", Some(corner));
        let changed = after.differences(&before, 1, |_, _| false);
        assert!(changed.is_empty(), "the corner changed at {:?}", &changed[..changed.len().min(8)]);
        let sessions = s.ipc().request("capture-sessions", json!({})).expect("capture-sessions failed");
        assert_eq!(sessions["sessions"], json!([]), "{sessions}");
        Ok(())
    }
}

/// Whether the IPC says the session is locked.
fn session_locked(s: &Session) -> bool {
    let reply = s
        .ipc()
        .request("session", json!({}))
        .expect("the session request failed");
    reply["session"]["locked"]
        .as_bool()
        .expect("session.locked is a boolean")
}

scenario! {
    /// PR-4 (S1.WM.13): `e2e-probe lock` locks the session: `locked` arrives only after both
    /// outputs presented a locked frame, the outputs read back only the lock surfaces (the window
    /// behind them never), and a probe killed while it holds the lock leaves the session locked,
    /// on `[lock] color` (black).
    fn pr4_session_lock() -> Result<(), Skip> {
        gate()?;
        let s = SessionBuilder::new().output("HEADLESS-2", 1280, 720, 60).start()?;
        s.require_ipc()?;
        let _window = s.solid_window("behind", [255, 0, 0]);
        s.wait_window(|w| w.app_id == "behind" && w.visible);
        s.park_pointer();
        s.wait_idle();
        assert!(!session_locked(&s));
        let outputs = ["HEADLESS-1", "HEADLESS-2"];
        let before: Vec<_> = outputs.iter().map(|output| s.ctl().frame_counters(output)).collect();

        let mut lock = probes::spawn(&s, &["lock", "--colour", "2040c0"]);
        lock.wait_json(|line| line["event"] == "locked");
        assert!(session_locked(&s));
        for (output, before) in outputs.iter().zip(&before) {
            let after = s.ctl().frame_counters(output);
            assert!(
                after.presented > before.presented,
                "{output}: `locked` before a locked frame was on screen ({before:?} → {after:?})"
            );
        }
        s.wait_idle();
        let lock_colour = Rgb(0x20, 0x40, 0xc0);
        for output in outputs {
            let pixels = s.readback(output, None);
            // The pointer, parked at (0, 0), is the only thing drawn over the lock surface.
            assert!(pixels.fraction(|p| p.near(lock_colour, 0)) > 0.99, "{output}: {}", pixels.describe());
            assert_eq!(pixels.fraction(|p| p.near(Rgb(255, 0, 0), 0)), 0.0, "{output} shows the window");
        }

        // A crashed locker (SIGKILL): still locked, on black.
        lock.kill();
        for output in outputs {
            wait_until(&format!("{output} to show [lock] color"), PATIENCE, || {
                s.wait_idle();
                let pixels = s.readback(output, None);
                (pixels.fraction(|p| p.near(Rgb(0, 0, 0), 0)) > 0.99).then_some(())
            });
        }
        assert!(session_locked(&s), "a dead locker does not unlock the session");
        let pixels = s.readback("HEADLESS-1", None);
        assert_eq!(pixels.fraction(|p| p.near(Rgb(255, 0, 0), 0)), 0.0, "the window shows");
        Ok(())
    }
}

/// The IPC's `SessionState`.
fn session_state(s: &Session) -> Value {
    s.ipc()
        .request("session", json!({}))
        .expect("the session request failed")["session"]
        .clone()
}

/// How many lines `event` a probe printed.
fn count(client: &Client, event: &str) -> usize {
    client.json_lines().iter().filter(|line| line["event"] == event).count()
}

/// Waits for the `n`th line `event` of a probe.
fn wait_count(client: &Client, event: &str, n: usize) {
    wait_until(&format!("{event} #{n}"), PATIENCE, || {
        (count(client, event) >= n).then_some(())
    });
}

scenario! {
    /// PR-5 (S1.WM.15): ext-idle-notify goes `idled` after its timeout; a test-socket key (a
    /// person, on a headless seat) resumes it and moves `SessionState.last_activity_ms`, an IPC
    /// `key` does neither (A8, A36); a visible window's idle inhibitor holds idle off, and stops
    /// when its workspace is hidden; an `inhibit-idle` connection holds it off until it closes
    /// (A20).
    fn pr5_idle_notify_and_inhibit() -> Result<(), Skip> {
        gate()?;
        let s = SessionBuilder::new().start()?;
        s.require_ipc()?;
        const TIMEOUT_MS: u64 = 400;
        let timeout = TIMEOUT_MS.to_string();

        // Idled after the timeout.
        let idle = probes::spawn(&s, &["idle", "--timeout-ms", &timeout]);
        idle.wait_json(|line| line["event"] == "armed");
        let armed = std::time::Instant::now();
        wait_count(&idle, "idled", 1);
        assert!(armed.elapsed() >= Duration::from_millis(TIMEOUT_MS - 20), "idled early");

        // The IPC's input is not a person: nothing resumes, the activity clock stays.
        let before = session_state(&s)["last_activity_ms"].clone();
        s.ipc()
            .action(json!({ "key": { "key": "a" } }))
            .expect("key failed");
        std::thread::sleep(Duration::from_millis(300));
        assert_eq!(count(&idle, "resumed"), 0, "an IPC key resumed idle");
        assert_eq!(session_state(&s)["last_activity_ms"], before, "an IPC key moved the clock");

        // The test socket's is.
        s.ctl().tap("a");
        wait_count(&idle, "resumed", 1);
        let after = session_state(&s)["last_activity_ms"].clone();
        assert!(after.as_u64().is_some() && after != before, "{before} → {after}");
        wait_count(&idle, "idled", 2);

        // A shown window's inhibitor holds idle off.
        let _player = s.solid_window_with("player", [0, 0, 255], &["--inhibit-idle"]);
        let window = s.wait_window(|w| w.app_id == "player" && w.visible && w.idle_inhibiting);
        assert_eq!(session_state(&s)["idle_inhibited"], true);
        let held = probes::spawn(&s, &["idle", "--timeout-ms", &timeout]);
        held.wait_json(|line| line["event"] == "armed");
        std::thread::sleep(Duration::from_millis(3 * TIMEOUT_MS));
        assert_eq!(count(&held, "idled"), 0, "idled under a visible inhibitor");

        // Its workspace hidden, it holds nothing.
        s.ipc()
            .action(json!({ "move-window-to-workspace": { "workspace": 2, "id": window.id, "follow": false } }))
            .expect("move-window-to-workspace failed");
        s.wait_window(|w| w.app_id == "player" && !w.visible && !w.idle_inhibiting);
        wait_count(&held, "idled", 1);
        assert_eq!(session_state(&s)["idle_inhibited"], false);

        // An `inhibit-idle` connection holds it off until it closes.
        let holder = Ipc::connect(s.ipc().path()).expect("a second IPC connection");
        holder
            .action(json!({ "inhibit-idle": { "state": "on", "reason": "pr5" } }))
            .expect("inhibit-idle failed");
        assert_eq!(session_state(&s)["idle_inhibited"], true);
        let waiting = probes::spawn(&s, &["idle", "--timeout-ms", &timeout]);
        waiting.wait_json(|line| line["event"] == "armed");
        std::thread::sleep(Duration::from_millis(3 * TIMEOUT_MS));
        assert_eq!(count(&waiting, "idled"), 0, "idled under an IPC holder");
        drop(holder);
        wait_count(&waiting, "idled", 1);
        assert_eq!(session_state(&s)["idle_inhibited"], false);
        Ok(())
    }
}

/// The IPC's view of one output.
fn output(s: &Session, name: &str) -> Output {
    s.ipc()
        .outputs()
        .into_iter()
        .find(|o| o.name == name)
        .unwrap_or_else(|| panic!("no output {name}"))
}

/// Runs a command of the session to completion: its exit status's success and what it printed
/// (stdout and stderr).
fn run(s: &Session, argv: &[&str]) -> (bool, String) {
    let mut client = s.spawn(argv);
    let status = client
        .wait_exit(PATIENCE)
        .unwrap_or_else(|| panic!("{} did not finish:\n{}", argv.join(" "), client.log()));
    (status.success(), client.log())
}

scenario! {
    /// PR-2: a window's popup (a context menu) opened near the bottom edge, above a bar with an
    /// exclusive zone, is flipped above its anchor instead of opening under the bar (01 §8.4, L4).
    fn pr2_window_popup_stays_out_from_under_the_bar() -> Result<(), Skip> {
        gate()?;
        let s = SessionBuilder::new().start()?;
        const BAR: i32 = 40;
        let bar_colour = Rgb(0x20, 0x40, 0x80);
        let _bar = probes::spawn(
            &s,
            &["layer", "--output", "HEADLESS-1", "--namespace", "pr2-bar", "--height", "40", "--colour", "204080"],
        );
        s.ipc().wait_for_layer(|l| l.namespace == "pr2-bar", PATIENCE);
        let out = wait_until("the bar's exclusive zone", PATIENCE, || {
            let out = output(&s, "HEADLESS-1");
            (out.work_area.height == out.logical.height - BAR).then_some(out)
        });
        let work_bottom = out.work_area.y + out.work_area.height;

        let mut window = s.solid_window_with("menu-owner", [255, 0, 0], &["--size", "600x300"]);
        let placed = s.wait_window(|w| w.app_id == "menu-owner" && w.visible);
        // Its bottom 20 px above the bar.
        let y = work_bottom - placed.geometry.height - 20;
        s.ipc()
            .action(json!({ "move-window": { "id": placed.id, "x": 200, "y": y } }))
            .expect("move-window failed");
        let window_now =
            s.wait_window(|w| w.app_id == "menu-owner" && w.geometry.y + w.geometry.height == work_bottom - 20);

        // A 300x50 menu anchored 10 px above the window's bottom edge: unconstrained, it would
        // reach 40 px below the window, 20 px into the bar but still inside the output, where
        // the output's bounds alone (the old constraint) would have left it.
        let anchor_y = window_now.geometry.height - 10;
        window.send_line(&format!("popup 20 {anchor_y} 300x50 00ff00"));
        let configured = window.wait_json(|line| line["event"] == "popup-configure");
        let popup_top = window_now.geometry.y + configured["y"].as_i64().unwrap() as i32;
        let popup_left = window_now.geometry.x + configured["x"].as_i64().unwrap() as i32;
        let popup_bottom = popup_top + configured["height"].as_i64().unwrap() as i32;
        assert!(
            popup_bottom <= work_bottom,
            "the popup reaches under the bar: {configured} (window {:?}, work area bottom {work_bottom})",
            window_now.geometry
        );
        // Flipped above its anchor (sliding up would also keep it out, but flipping comes first).
        assert!(configured["y"].as_i64().unwrap() as i32 + 50 <= anchor_y, "not flipped: {configured}");

        s.park_pointer();
        s.wait_idle();
        // The bar shows only itself; the menu is on screen above it.
        let bar = s.readback("HEADLESS-1", Some(LogicalRect::new(0, work_bottom + 2, out.logical.width, BAR - 4)));
        assert!(bar.all_near(bar_colour, 1), "something covers the bar: {}", bar.describe());
        let menu = s.readback("HEADLESS-1", Some(LogicalRect::new(popup_left + 10, popup_top + 10, 280, 30)));
        assert!(menu.all_near(Rgb(0, 255, 0), 1), "the menu is not shown: {}", menu.describe());
        Ok(())
    }
}

scenario! {
    /// PR-6: the clipboard works with no window at all (data-control): `wl-copy` then `wl-paste`,
    /// a `wl-paste --watch cliphist store` history, and `wl-clip-persist` keeping a selection
    /// after its source quits.
    fn pr6_clipboard_without_a_focused_client() -> Result<(), Skip> {
        gate()?;
        tools::require_tools(&["wl-copy", "wl-paste", "cliphist", "wl-clip-persist"])?;
        let s = SessionBuilder::new().start()?;
        assert!(s.ipc().windows().is_empty());
        let paste = || {
            let (ok, text) = run(&s, &["wl-paste", "--no-newline"]);
            ok.then_some(text)
        };

        let _history = s.spawn(&["wl-paste", "--watch", "cliphist", "store"]);
        // A watcher that binds data-control after the copy is sent the selection at once, so
        // neither needs to be ready before it.
        let _persist = s.spawn(&["wl-clip-persist", "--clipboard", "regular"]);

        let mut copy = s.spawn(&["wl-copy", "--foreground", "skarn-e2e-x"]);
        wait_until("wl-paste to give what wl-copy offers", PATIENCE, || {
            (paste().as_deref() == Some("skarn-e2e-x")).then_some(())
        });
        wait_until("cliphist to record it", PATIENCE, || {
            let (ok, list) = run(&s, &["cliphist", "list"]);
            (ok && list.contains("skarn-e2e-x")).then_some(())
        });

        // wl-copy quits; wl-clip-persist took a copy, so the clipboard still holds it. It reads
        // the offer when it is made, which has no event of its own to wait for: the history's
        // read above took at least as long, and a short pause covers the rest.
        std::thread::sleep(Duration::from_millis(200));
        copy.kill();
        wait_until("the persisted selection", PATIENCE, || {
            (paste().as_deref() == Some("skarn-e2e-x")).then_some(())
        });
        Ok(())
    }
}

scenario! {
    /// PR-7: wlr-foreign-toplevel lists the windows in the IPC's `created_seq` order with their
    /// states, and `activate` of a minimized window restores and focuses it.
    fn pr7_wlr_foreign_toplevel() -> Result<(), Skip> {
        gate()?;
        let s = SessionBuilder::new().start()?;
        let _a = s.solid_window("ftm-a", [255, 0, 0]);
        s.wait_window(|w| w.app_id == "ftm-a" && w.visible);
        let _b = s.solid_window_with("ftm-b", [0, 255, 0], &["--maximized"]);
        s.wait_window(|w| w.app_id == "ftm-b" && w.visible && w.maximized);
        let _c = s.solid_window("ftm-c", [0, 0, 255]);
        let c = s.wait_window(|w| w.app_id == "ftm-c" && w.visible && w.focused);
        s.ipc()
            .action(json!({ "minimize-window": { "id": c.id } }))
            .expect("minimize-window failed");
        s.wait_window(|w| w.app_id == "ftm-c" && w.minimized);
        let focused = s.wait_window(|w| w.focused);

        let mut windows = s.ipc().windows();
        windows.sort_by_key(|w| w.created_seq);
        let handles: Vec<Value> = probes::run(&s, &["wlr-toplevels"], PATIENCE)
            .into_iter()
            .filter_map(|line| line.get("toplevel").cloned())
            .collect();
        let order: Vec<&str> = handles.iter().map(|t| t["app_id"].as_str().unwrap()).collect();
        let expected: Vec<&str> = windows.iter().map(|w| w.app_id.as_str()).collect();
        assert_eq!(order, expected, "the handles are not in created_seq order");
        for (handle, window) in handles.iter().zip(&windows) {
            let states = handle["states"].as_array().unwrap();
            let has = |state: &str| states.contains(&json!(state));
            assert_eq!(has("maximized"), window.maximized, "{handle} vs {window:?}");
            assert_eq!(has("minimized"), window.minimized, "{handle} vs {window:?}");
            assert_eq!(has("activated"), window.focused, "{handle} vs {window:?}");
            assert_eq!(has("fullscreen"), window.fullscreen, "{handle} vs {window:?}");
            assert_eq!(handle["title"], json!(window.title));
            if !window.minimized {
                assert_eq!(handle["outputs"], json!(["HEADLESS-1"]), "{handle}");
            }
        }
        assert!(handles.iter().any(|t| t["app_id"] == "ftm-c" && t["states"] == json!(["minimized"])));
        assert_ne!(focused.app_id, "ftm-c");

        // activate restores the minimized window and focuses it.
        let lines = probes::run(&s, &["wlr-toplevels", "--activate", "ftm-c"], PATIENCE);
        assert!(lines.iter().any(|l| l["activated"] == "ftm-c"), "{lines:?}");
        let restored = s.wait_window(|w| w.app_id == "ftm-c" && !w.minimized && w.visible && w.focused);
        assert_eq!(restored.id, c.id);
        let handles = probes::run(&s, &["wlr-toplevels"], PATIENCE);
        let c_handle = handles
            .iter()
            .filter_map(|line| line.get("toplevel"))
            .find(|t| t["app_id"] == "ftm-c")
            .expect("ftm-c has no handle");
        assert_eq!(c_handle["states"], json!(["activated"]), "{c_handle}");
        Ok(())
    }
}

scenario! {
    /// PR-9: a window asking xdg-activation to activate it without a token that grants it (one it
    /// asked for itself, with no input event behind it) is marked urgent instead, and so is its
    /// workspace (IPC and ext-workspace).
    fn pr9_activation_without_a_granted_token_is_urgency() -> Result<(), Skip> {
        gate()?;
        let s = SessionBuilder::new().start()?;
        s.ipc().require_events()?;
        let asker = s.solid_window_with("asker", [255, 255, 0], &["--request-activation-after", "1500"]);
        let window = s.wait_window(|w| w.app_id == "asker" && w.visible);
        // On workspace 2, which is not shown, before it asks.
        s.ipc()
            .action(json!({ "move-window-to-workspace": { "workspace": 2, "id": window.id, "follow": false } }))
            .expect("move-window-to-workspace failed");
        let parked = s.wait_window(|w| w.app_id == "asker" && w.workspace.as_deref() == Some("2") && !w.visible);
        assert!(!parked.urgent, "urgent before it asked: {parked:?}");
        let mark = s.ipc().mark();

        asker.wait_json(|line| line["event"] == "activation-requested");
        s.ipc().wait_for_after(
            mark,
            |e| e["event"] == "window-changed" && e["window"]["app_id"] == "asker" && e["window"]["urgent"] == true,
            PATIENCE,
        );
        s.ipc().wait_for_after(
            mark,
            |e| e["event"] == "workspace-changed" && e["workspace"]["id"] == "2" && e["workspace"]["urgent"] == true,
            PATIENCE,
        );
        let urgent = s.wait_window(|w| w.app_id == "asker" && w.urgent);
        assert!(!urgent.focused && !urgent.visible, "a bogus token activated it: {urgent:?}");
        assert_eq!(output(&s, "HEADLESS-1").active_workspace.as_deref(), Some("1"));

        let report = probes::run(&s, &["ext-workspaces"], PATIENCE).remove(0);
        let two = report["workspaces"]
            .as_array()
            .unwrap()
            .iter()
            .find(|w| w["id"] == "2")
            .unwrap_or_else(|| panic!("no workspace 2: {report}"));
        assert!(two["state"].as_array().unwrap().contains(&json!("urgent")), "{two}");
        let one = report["workspaces"].as_array().unwrap().iter().find(|w| w["id"] == "1").unwrap();
        assert!(!one["state"].as_array().unwrap().contains(&json!("urgent")), "{one}");
        Ok(())
    }
}

/*
 * PR-1 and PR-3: layer-shell with the port (S1.QS.6)
 */

/// The port's bar on `output`.
fn port_bar(s: &Session, output: &str) -> Layer {
    s.ipc().wait_for_layer(
        |layer| layer.namespace == "quickshell-bar" && layer.output.as_deref() == Some(output),
        PATIENCE,
    )
}

/// Waits until the port's open bar popup (`Popups.active`) is `name` ("" for none).
fn port_popup(s: &Session, name: &str) {
    wait_until(&format!("the popup {name:?}"), PATIENCE, || {
        (s.qs_state()["popup"] == name).then_some(())
    });
}

scenario! {
    /// PR-1: a bar popup is an xdg_popup of the layer surface with a grab (01 §8): the clock's
    /// calendar opens above the bar, centred on the clock; Esc closes it; a click on the
    /// desktop's wallpaper closes it; a click on another button of the bar switches to that
    /// button's popup.
    fn pr1_layer_popup_grab() -> Result<(), Skip> {
        gate()?;
        let s = SessionBuilder::new().quickshell().start()?;
        s.require_ipc()?;
        // A white wallpaper, so the popups' dark panels show against it.
        let white = Rgb(255, 255, 255);
        let png = s.dirs().path().join("white.png");
        Image::from_rgb8(8, 8, &[255; 8 * 8 * 3]).save(&png).unwrap();
        s.qs_call("wallpaper", "set", &[&png.to_string_lossy()]);
        wait_until("the white wallpaper", PATIENCE, || {
            s.wait_idle();
            s.readback("HEADLESS-1", Some(LogicalRect::new(20, 20, 40, 40))).all_near(white, 2).then_some(())
        });
        let bar = port_bar(&s, "HEADLESS-1");
        let dark = |p: Rgb| p.0 < 100 && p.1 < 100 && p.2 < 100;
        // The buttons wherever the bar puts them (the port's debug state), and just above the
        // bar a patch centred on each, which its popup covers: it is centred on its button and
        // only slides along the bar to stay on the output.
        let clock_button = quickshell::bar_button(&s, "HEADLESS-1", "clock");
        let mixer_button = quickshell::bar_button(&s, "HEADLESS-1", "mixer");
        let (clock, mixer) = (quickshell::centre(clock_button), quickshell::centre(mixer_button));
        let above = |button: LogicalRect, width: i32| {
            LogicalRect::new(button.x + button.width / 2 - width / 2, bar.geometry.y - 40, width, 25)
        };
        let over_clock = above(clock_button, 80);
        let over_mixer = above(mixer_button, 40);
        let shows = |rect: LogicalRect, panel: bool| {
            wait_until("the popup's panel", PATIENCE, || {
                s.park_pointer();
                s.wait_idle();
                let patch = s.readback("HEADLESS-1", Some(rect));
                let ok = if panel { patch.fraction(dark) > 0.95 } else { patch.all_near(white, 2) };
                ok.then_some(())
            })
        };

        s.ctl().click(clock.0, clock.1);
        port_popup(&s, "calendar");
        shows(over_clock, true);
        s.ctl().tap("Escape");
        port_popup(&s, "");
        shows(over_clock, false);

        s.ctl().click(clock.0, clock.1);
        port_popup(&s, "calendar");
        shows(over_clock, true);
        s.ctl().click(300.0, 300.0);
        port_popup(&s, "");
        shows(over_clock, false);

        s.ctl().click(clock.0, clock.1);
        port_popup(&s, "calendar");
        shows(over_clock, true);
        s.ctl().click(mixer.0, mixer.1);
        port_popup(&s, "mixer");
        shows(over_mixer, true);
        shows(over_clock, false);
        s.ctl().tap("Escape");
        port_popup(&s, "");
        Ok(())
    }
}

scenario! {
    /// PR-3: a maximized window ends above the port's bar; when `qs` is killed the bar's
    /// exclusive zone goes with it and the window grows back to the output's full height.
    fn pr3_maximized_window_grows_back_when_the_bar_dies() -> Result<(), Skip> {
        gate()?;
        let s = SessionBuilder::new().quickshell().start()?;
        s.require_ipc()?;
        let bar = port_bar(&s, "HEADLESS-1");
        let _tall = s.solid_window_with("tall", [255, 0, 0], &["--maximized"]);
        let tall = s.wait_window(|w| w.app_id == "tall" && w.maximized && w.frame.y + w.frame.height == bar.geometry.y);
        assert_eq!(tall.frame.y, 0, "{tall:?}");

        let run = s.dirs().run.clone().into_os_string();
        let qs: Vec<u32> = std::fs::read_dir("/proc")
            .unwrap()
            .filter_map(|entry| entry.ok()?.file_name().to_str()?.parse::<u32>().ok())
            .filter(|&pid| {
                let cmdline = std::fs::read(format!("/proc/{pid}/cmdline")).unwrap_or_default();
                cmdline.split(|&b| b == 0).next().is_some_and(|program| program.ends_with(b"qs"))
                    && session::environ(pid)
                        .is_some_and(|env| env.get(std::ffi::OsStr::new("XDG_RUNTIME_DIR")) == Some(&run))
            })
            .collect();
        assert_eq!(qs.len(), 1, "the session's qs: {qs:?}");
        let pid = rustix::process::Pid::from_raw(qs[0] as i32).unwrap();
        rustix::process::kill_process(pid, rustix::process::Signal::KILL).unwrap();

        let grown = s.wait_window(|w| w.id == tall.id && w.frame.y + w.frame.height == 1440);
        assert!(grown.maximized && grown.frame.y == 0, "{grown:?}");
        assert!(!s.ipc().layers().iter().any(|l| l.namespace == "quickshell-bar"));
        s.park_pointer();
        s.wait_idle();
        let bottom = s.readback("HEADLESS-1", Some(LogicalRect::new(1500, 1440 - 20, 200, 6)));
        assert!(bottom.all_near(Rgb(255, 0, 0), 1), "the window's bottom: {}", bottom.describe());
        Ok(())
    }
}
