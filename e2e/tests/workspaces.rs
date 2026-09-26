//! Workspaces end to end (04 §4.7, "Workspaces"): WS-1…WS-3 are S1.TEST.8's, WS-4 and WS-5
//! S1.QS.6's, WS-6…WS-8 S1.WM.19's (contract A32). Each owner appends its scenarios here.
//!
//! Scenarios are written with `skarn_e2e::scenario!` and begin with `gate()?` (contract A32).
//! Keys go through the test socket (`s.ctl().tap("Super+2")`), which is physical input
//! (contract A9).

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

/// The `focus` query.
fn focus(s: &Session) -> Value {
    s.ipc().request("focus", Value::Null).expect("the focus query failed")["focus"].clone()
}

scenario! {
    /// WS-1: `Super+2` shows workspace 2 and `Super+Shift+3` takes the focused window to
    /// workspace 3, the focus following it; the window keeps its position through both trips.
    fn ws1_workspace_binds_switch_and_move() -> Result<(), Skip> {
        gate()?;
        let s = SessionBuilder::new().start()?;
        s.ipc().require_events()?;
        let _window = s.solid_window_with("mover", [255, 0, 0], &["--size", "500x400"]);
        let start = s.wait_window(|w| w.app_id == "mover" && w.visible && w.focused);
        assert_eq!(start.workspace.as_deref(), Some("1"), "{start:?}");
        let home = start.geometry;

        // Super+2: workspace 2 becomes the focused output's active workspace; the window hides.
        let mark = s.ipc().mark();
        s.ctl().tap("Super+2");
        s.ipc().wait_for_after(
            mark,
            |e| {
                (e["event"] == "workspace-created" || e["event"] == "workspace-changed")
                    && e["workspace"]["id"] == "2"
                    && e["workspace"]["active"] == true
                    && e["workspace"]["focused"] == true
            },
            PATIENCE,
        );
        s.ipc().wait_for_after(
            mark,
            |e| e["event"] == "focus-changed" && e["focus"]["workspace"] == "2",
            PATIENCE,
        );
        assert_eq!(output(&s, "HEADLESS-1").active_workspace.as_deref(), Some("2"));
        let hidden = s.wait_window(|w| w.app_id == "mover" && !w.visible);
        assert_eq!(hidden.workspace.as_deref(), Some("1"));
        assert_eq!(hidden.geometry, home, "a hidden window reports where it returns to");

        // Back on 1 it is where it was.
        s.ctl().tap("Super+1");
        let back = s.wait_window(|w| w.app_id == "mover" && w.visible);
        assert_eq!(back.geometry, home);
        s.wait_window(|w| w.app_id == "mover" && w.focused);

        // Super+Shift+3: the window goes to 3 and the focus follows it.
        let mark = s.ipc().mark();
        s.ctl().tap("Super+Shift+3");
        let moved = s.ipc().wait_for_after(
            mark,
            |e| e["event"] == "window-changed" && e["window"]["app_id"] == "mover" && e["window"]["workspace"] == "3",
            PATIENCE,
        );
        assert!(
            moved["changed"].as_array().unwrap().contains(&json!("workspace")),
            "{moved}"
        );
        s.ipc().wait_for_after(
            mark,
            |e| {
                (e["event"] == "workspace-created" || e["event"] == "workspace-changed")
                    && e["workspace"]["id"] == "3"
                    && e["workspace"]["focused"] == true
            },
            PATIENCE,
        );
        let followed = s.wait_window(|w| w.app_id == "mover" && w.workspace.as_deref() == Some("3") && w.visible);
        assert!(followed.focused, "the focus did not follow the window: {followed:?}");
        let now = focus(&s);
        assert_eq!(now["workspace"], "3", "{now}");
        assert_eq!(now["window"], json!(followed.id), "{now}");
        assert_eq!(output(&s, "HEADLESS-1").active_workspace.as_deref(), Some("3"));
        assert_eq!(followed.geometry, home, "the window moved within the output");

        // And back to 1 the same way: still where it started.
        s.ctl().tap("Super+Shift+1");
        let home_again = s.wait_window(|w| w.app_id == "mover" && w.workspace.as_deref() == Some("1") && w.visible);
        assert_eq!(home_again.geometry, home);
        assert!(home_again.focused);
        Ok(())
    }
}

scenario! {
    /// WS-2: with workspace 2 shown on output B and the focus on output A, `Super+2` brings
    /// workspace 2 to A and B shows what A showed (`on_other_output = "swap"`, U4); `focus-window`
    /// of a window on a hidden workspace shows that workspace on the focused output (A6).
    fn ws2_swap_and_focus_window_on_a_hidden_workspace() -> Result<(), Skip> {
        gate()?;
        let s = SessionBuilder::new().output("HEADLESS-2", 1920, 1080, 60).start()?;
        let ipc = s.ipc();

        // Workspace 2 on B with a window of its own; workspace 1 on A with another.
        ipc.action(json!({ "focus-output": { "output": "HEADLESS-2" } })).expect("focus-output B");
        ipc.action(json!({ "focus-workspace": { "workspace": 2, "output": "HEADLESS-2" } }))
            .expect("focus-workspace 2 on B");
        let _b = s.solid_window("on-two", [0, 0, 255]);
        let on_two = s.wait_window(|w| w.app_id == "on-two" && w.visible);
        assert_eq!(on_two.workspace.as_deref(), Some("2"), "{on_two:?}");
        assert_eq!(on_two.output.as_deref(), Some("HEADLESS-2"));

        ipc.action(json!({ "focus-output": { "output": "HEADLESS-1" } })).expect("focus-output A");
        ipc.action(json!({ "focus-workspace": { "workspace": 1 } })).expect("focus-workspace 1");
        let _a = s.solid_window("on-one", [255, 0, 0]);
        let on_one = s.wait_window(|w| w.app_id == "on-one" && w.visible && w.focused);
        assert_eq!(on_one.workspace.as_deref(), Some("1"));
        assert_eq!(on_one.output.as_deref(), Some("HEADLESS-1"));
        assert_eq!(output(&s, "HEADLESS-1").active_workspace.as_deref(), Some("1"));
        assert_eq!(output(&s, "HEADLESS-2").active_workspace.as_deref(), Some("2"));
        assert_eq!(focus(&s)["output"], "HEADLESS-1");

        // Super+2 on A: the swap.
        s.ctl().tap("Super+2");
        wait_until("workspace 2 on HEADLESS-1", PATIENCE, || {
            (output(&s, "HEADLESS-1").active_workspace.as_deref() == Some("2")).then_some(())
        });
        assert_eq!(
            output(&s, "HEADLESS-2").active_workspace.as_deref(),
            Some("1"),
            "B does not show what A showed"
        );
        let two = s.wait_window(|w| w.app_id == "on-two" && w.visible);
        assert_eq!(two.output.as_deref(), Some("HEADLESS-1"), "{two:?}");
        let one = s.wait_window(|w| w.app_id == "on-one" && w.visible);
        assert_eq!(one.output.as_deref(), Some("HEADLESS-2"), "{one:?}");
        assert_eq!(focus(&s)["output"], "HEADLESS-1", "the focused output changed");

        // A window on a hidden workspace: focus-window shows its workspace on the focused output.
        let _c = s.solid_window("on-three", [0, 255, 0]);
        let three = s.wait_window(|w| w.app_id == "on-three" && w.visible);
        ipc.action(json!({ "move-window-to-workspace": { "workspace": 3, "id": three.id, "follow": false } }))
            .expect("move-window-to-workspace 3");
        let parked = s.wait_window(|w| w.app_id == "on-three" && w.workspace.as_deref() == Some("3") && !w.visible);
        assert!(!parked.focused);
        // The focus on A, B showing workspace 1.
        ipc.action(json!({ "focus-output": { "output": "HEADLESS-1" } })).expect("focus-output A");
        assert_eq!(output(&s, "HEADLESS-1").active_workspace.as_deref(), Some("2"));

        ipc.action(json!({ "focus-window": { "id": three.id } })).expect("focus-window");
        let shown = s.wait_window(|w| w.app_id == "on-three" && w.visible && w.focused);
        assert_eq!(shown.output.as_deref(), Some("HEADLESS-1"), "not on the focused output: {shown:?}");
        assert_eq!(output(&s, "HEADLESS-1").active_workspace.as_deref(), Some("3"));
        assert_eq!(focus(&s)["workspace"], "3");
        Ok(())
    }
}

/// The workspaces of one `e2e-probe ext-workspaces` report, by name.
fn ext_workspace<'a>(report: &'a Value, name: &str) -> &'a Value {
    report["workspaces"]
        .as_array()
        .unwrap()
        .iter()
        .find(|w| w["name"] == name)
        .unwrap_or_else(|| panic!("no workspace named {name}: {report}"))
}

/// Whether an ext-workspace workspace has `state`.
fn has_state(workspace: &Value, state: &str) -> bool {
    workspace["state"].as_array().unwrap().contains(&json!(state))
}

scenario! {
    /// WS-3: ext-workspace shows one group per output with the workspaces on it (names,
    /// coordinates, states; a special workspace hidden), and `activate` + `commit` switches.
    fn ws3_ext_workspace() -> Result<(), Skip> {
        gate()?;
        let s = SessionBuilder::new()
            .output("HEADLESS-2", 1920, 1080, 60)
            .config("[workspaces.rules]\n\"4\" = { name = \"mail\" }\n")
            .start()?;
        let ipc = s.ipc();
        // Workspace 4 ("mail") on A beside 1, a special workspace with a window, hidden.
        let _w = s.solid_window("special-one", [0, 0, 255]);
        let window = s.wait_window(|w| w.app_id == "special-one" && w.visible);
        let special = json!({ "workspace": "special:magic", "id": window.id, "follow": false });
        ipc.action(json!({ "move-window-to-workspace": special }))
            .expect("move to the special workspace");
        let _mail = s.solid_window("mail", [255, 0, 0]);
        let mail = s.wait_window(|w| w.app_id == "mail" && w.visible);
        ipc.action(json!({ "move-window-to-workspace": { "workspace": 4, "id": mail.id, "follow": false } }))
            .expect("move to 4");
        s.wait_window(|w| w.app_id == "mail" && w.workspace.as_deref() == Some("4"));
        let ipc_workspaces = ipc.request("workspaces", Value::Null).expect("workspaces")["workspaces"].clone();

        let report = probes::run(&s, &["ext-workspaces"], PATIENCE).remove(0);
        let groups = report["groups"].as_array().unwrap();
        assert_eq!(groups.len(), 2, "one group per output: {report}");
        for name in ["HEADLESS-1", "HEADLESS-2"] {
            let group = groups
                .iter()
                .find(|g| g["outputs"] == json!([name]))
                .unwrap_or_else(|| panic!("no group of {name}: {report}"));
            // Each workspace the IPC puts on that output is in its group, and only those.
            let mut expected: Vec<String> = ipc_workspaces
                .as_array()
                .unwrap()
                .iter()
                .filter(|w| w["output"] == name)
                // ext-workspace names a special workspace without its `special:` prefix.
                .map(|w| match w["id"].as_str().unwrap().strip_prefix("special:") {
                    Some(special) => special.to_owned(),
                    None => w["label"].as_str().unwrap().to_owned(),
                })
                .collect();
            let mut listed: Vec<String> = group["workspaces"]
                .as_array()
                .unwrap()
                .iter()
                .map(|w| w["name"].as_str().unwrap().to_owned())
                .collect();
            expected.sort();
            listed.sort();
            assert_eq!(listed, expected, "the group of {name}: {report}\nIPC: {ipc_workspaces}");
        }

        let one = ext_workspace(&report, "1");
        assert_eq!(one["coordinates"], json!([1]), "{one}");
        assert!(has_state(one, "active"), "{one}");
        let mail = ext_workspace(&report, "mail");
        assert_eq!(mail["coordinates"], json!([4]), "{mail}");
        assert!(!has_state(mail, "active") && !has_state(mail, "hidden"), "{mail}");
        let magic = ext_workspace(&report, "magic");
        assert_eq!(magic["coordinates"], json!([]), "{magic}");
        assert!(has_state(magic, "hidden"), "a special workspace is hidden: {magic}");
        assert!(!has_state(magic, "active"), "{magic}");

        // activate + commit shows "mail" on its own output.
        let reports = probes::run(&s, &["ext-workspaces", "--activate", "mail"], PATIENCE);
        let after = reports.last().unwrap();
        assert!(has_state(ext_workspace(after, "mail"), "active"), "{after}");
        assert!(!has_state(ext_workspace(after, "1"), "active"), "{after}");
        s.wait_window(|w| w.app_id == "mail" && w.visible);
        assert_eq!(output(&s, "HEADLESS-1").active_workspace.as_deref(), Some("4"));
        Ok(())
    }
}
