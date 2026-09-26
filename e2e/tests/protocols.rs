//! The window-management protocols end to end (04 §4.7, "Protocols"): PR-1 and PR-3 are
//! S1.QS.6's, PR-2, PR-6, PR-7 and PR-9 S1.TEST.8's, PR-4 S1.WM.13's, PR-5 S1.WM.15's, PR-8
//! S1.WM.9's (contract A32). Each owner appends its scenarios here.
//!
//! Scenarios are written with `skarn_e2e::scenario!` and begin with `gate()?` (contract A32).
//! The protocol clients are `e2e-probe`'s subcommands (`skarn_e2e::probes`): `wlr-toplevels`,
//! `ext-workspaces`, `lock`, `idle`, `export-frame`.

use std::time::Duration;

use serde_json::json;
use skarn_e2e::*;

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
