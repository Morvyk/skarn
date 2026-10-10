//! Workspaces end to end (04 §4.7, "Workspaces"): WS-1…WS-3 are S1.TEST.8's, WS-4 and WS-5
//! S1.QS.6's, WS-6…WS-8 S1.WM.19's (contract A32). Each owner appends its scenarios here.
//!
//! Scenarios are written with `skarn_e2e::scenario!` and begin with `gate()?` (contract A32).
//! Keys go through the test socket (`s.ctl().tap("Super+2")`), which is physical input
//! (contract A9).

use serde_json::json;
use skarn_e2e::testctl::{BTN_LEFT, BTN_RIGHT, Press};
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

/// The Linux input code of the left Super key, as the test socket's `key` takes it.
const KEY_LEFTMETA: u32 = 125;

/// The window `app_id` as the IPC sees it now.
fn window_now(s: &Session, app_id: &str) -> Window {
    s.ipc()
        .windows()
        .into_iter()
        .find(|w| w.app_id == app_id)
        .unwrap_or_else(|| panic!("no window {app_id}"))
}

/// The `button` lines a test client printed.
fn button_lines(client: &Client) -> Vec<Value> {
    client
        .json_lines()
        .into_iter()
        .filter(|line| line["event"] == "button")
        .collect()
}

/// A `Super` + `button` drag from `from` by `by`, all on the test socket's seat.
fn super_drag(s: &Session, button: u32, from: (f64, f64), by: (f64, f64)) {
    let ctl = s.ctl();
    ctl.pointer_move(from.0, from.1);
    ctl.key(KEY_LEFTMETA, Press::Pressed);
    ctl.pointer_button(button, Press::Pressed);
    ctl.pointer_move(from.0 + by.0 / 2.0, from.1 + by.1 / 2.0);
    ctl.pointer_move(from.0 + by.0, from.1 + by.1);
    ctl.pointer_button(button, Press::Released);
    ctl.key(KEY_LEFTMETA, Press::Released);
}

scenario! {
    /// WS-6 (A34): `Super` + left drag moves a window and `Super` + right drag near its
    /// bottom-right corner grows it from that corner, and the client sees no button event of
    /// either; an IPC `pointer-button` with `Super` held is a plain click, and while `e2e-probe
    /// lock` holds the session nothing moves.
    fn ws6_pointer_binds_move_and_resize() -> Result<(), Skip> {
        gate()?;
        let s = SessionBuilder::new()
            .bind("Super+MouseLeft", r#""move-window-interactive""#)
            .bind("Super+MouseRight", r#""resize-window-interactive""#)
            .start()?;
        let ipc = s.require_ipc()?;
        let client = s.solid_window_with("dragged", [255, 0, 0], &["--size", "400x300"]);
        let start = s.wait_window(|w| w.app_id == "dragged" && w.visible && w.focused);
        ipc.action(json!({ "move-window": { "id": start.id, "x": 200, "y": 200 } }))
            .expect("move-window failed");
        let start = s.wait_window(|w| w.app_id == "dragged" && w.geometry.x == 200 && w.geometry.y == 200);
        let g = start.geometry;

        // Super + left drag from the middle, by (150, 100).
        let middle = (f64::from(g.x + g.width / 2), f64::from(g.y + g.height / 2));
        super_drag(&s, BTN_LEFT, middle, (150.0, 100.0));
        let moved = s.wait_window(|w| w.app_id == "dragged" && w.geometry.x == g.x + 150 && w.geometry.y == g.y + 100);
        assert_eq!((moved.geometry.width, moved.geometry.height), (g.width, g.height));

        // Super + right drag from near the bottom-right corner, by (60, 40).
        let m = moved.geometry;
        let corner = (f64::from(m.x + m.width - 10), f64::from(m.y + m.height - 10));
        super_drag(&s, BTN_RIGHT, corner, (60.0, 40.0));
        let grown = s.wait_window(|w| {
            w.app_id == "dragged" && w.geometry.width == m.width + 60 && w.geometry.height == m.height + 40
        });
        assert_eq!((grown.geometry.x, grown.geometry.y), (m.x, m.y), "the top-left corner moved");

        // The client saw the Super key come up after all that, and no button.
        wait_until("the client to see Super released", PATIENCE, || {
            client
                .json_lines()
                .iter()
                .filter(|line| line["event"] == "key" && line["key"] == KEY_LEFTMETA && line["state"] == "released")
                .nth(1)
                .map(|_| ())
        });
        assert!(button_lines(&client).is_empty(), "the client saw: {:?}", button_lines(&client));

        // An IPC press with Super held (on the test socket's keyboard): a click, which moves
        // nothing and reaches the client.
        let g = grown.geometry;
        let middle = (f64::from(g.x + g.width / 2), f64::from(g.y + g.height / 2));
        s.ctl().pointer_move(middle.0, middle.1);
        s.ctl().key(KEY_LEFTMETA, Press::Pressed);
        ipc.action(json!({ "pointer-button": { "button": "left", "state": "press" } }))
            .expect("pointer-button failed");
        s.ctl().pointer_move(middle.0 + 120.0, middle.1 + 80.0);
        ipc.action(json!({ "pointer-button": { "button": "left", "state": "release" } }))
            .expect("pointer-button failed");
        s.ctl().key(KEY_LEFTMETA, Press::Released);
        let clicked = client.wait_json(|line| line["event"] == "button" && line["state"] == "released");
        assert_eq!(clicked["button"], BTN_LEFT, "{clicked}");
        ipc.request("sync", Value::Null).expect("sync failed");
        assert_eq!(window_now(&s, "dragged").geometry, g, "an IPC press moved the window");

        // Locked: nothing moves.
        let lock = probes::spawn(&s, &["lock", "--colour", "2040c0"]);
        lock.wait_json(|line| line["event"] == "locked");
        super_drag(&s, BTN_LEFT, middle, (150.0, 100.0));
        ipc.request("sync", Value::Null).expect("sync failed");
        assert_eq!(window_now(&s, "dragged").geometry, g, "a window moved while locked");
        Ok(())
    }
}

/// Two windows of 400×300, `lower` at (100, 100) and `upper` over its bottom-right part at
/// (300, 250), `upper` focused.
fn overlapping(s: &Session) -> (Client, Client, Window, Window) {
    let ipc = s.ipc();
    let lower_client = s.solid_window_with("lower", [255, 0, 0], &["--size", "400x300"]);
    let lower = s.wait_window(|w| w.app_id == "lower" && w.visible);
    ipc.action(json!({ "move-window": { "id": lower.id, "x": 100, "y": 100 } }))
        .expect("move-window failed");
    let upper_client = s.solid_window_with("upper", [0, 0, 255], &["--size", "400x300"]);
    let upper = s.wait_window(|w| w.app_id == "upper" && w.visible && w.focused);
    ipc.action(json!({ "move-window": { "id": upper.id, "x": 300, "y": 250 } }))
        .expect("move-window failed");
    let upper = s.wait_window(|w| w.app_id == "upper" && w.geometry.x == 300 && w.geometry.y == 250 && w.focused);
    let lower = s.wait_window(|w| w.app_id == "lower" && w.geometry.x == 100 && w.geometry.y == 100);
    assert!(lower.stack < upper.stack, "{lower:?} {upper:?}");
    (lower_client, upper_client, lower, upper)
}

scenario! {
    /// WS-7 (A34): with `focus_follows_mouse = true`, motion onto the lower of two overlapping
    /// windows focuses it without raising it, and onto the background leaves the focus alone;
    /// with the default (false) motion changes nothing.
    fn ws7_focus_follows_mouse() -> Result<(), Skip> {
        gate()?;
        let s = SessionBuilder::new().config("[input]\nfocus_follows_mouse = true\n").start()?;
        s.ipc().require_events()?;
        s.park_pointer();
        let (_lower_client, _upper_client, lower, _) = overlapping(&s);

        let mark = s.ipc().mark();
        s.ctl().pointer_move(150.0, 150.0);
        s.ipc().wait_for_after(
            mark,
            |e| e["event"] == "focus-changed" && e["focus"]["window"] == json!(lower.id),
            PATIENCE,
        );
        let (lower_now, upper_now) = (window_now(&s, "lower"), window_now(&s, "upper"));
        assert!(lower_now.focused, "{lower_now:?}");
        assert!(lower_now.stack < upper_now.stack, "the lower window was raised");

        // The background: the focus stays.
        s.ctl().pointer_move(1800.0, 1000.0);
        s.ipc().request("sync", Value::Null).expect("sync failed");
        assert_eq!(focus(&s)["window"], json!(lower.id));

        // The default: click to focus.
        let s = SessionBuilder::new().start()?;
        s.park_pointer();
        let (_lower_client, _upper_client, _, upper) = overlapping(&s);
        s.ctl().pointer_move(150.0, 150.0);
        s.ctl().pointer_move(160.0, 160.0);
        s.ipc().request("sync", Value::Null).expect("sync failed");
        assert_eq!(focus(&s)["window"], json!(upper.id), "motion moved the focus");
        assert!(window_now(&s, "lower").stack < window_now(&s, "upper").stack);
        Ok(())
    }
}

scenario! {
    /// WS-8 (A33): with no binds of its own (the harness adds only its per-output still binds,
    /// and `Alt+F4`: no default closes a window), Skarn's defaults work: `Super+3` shows
    /// workspace 3, `Super+Shift+2` moves the focused window to 2 and follows it, and
    /// `Super+Shift+E` exits Skarn.
    fn ws8_default_binds() -> Result<(), Skip> {
        gate()?;
        let s = SessionBuilder::new().bind("Alt+F4", r#""close-window""#).start()?;
        s.require_ipc()?;
        let _window = s.solid_window("defaults", [0, 255, 0]);
        s.wait_window(|w| w.app_id == "defaults" && w.visible && w.focused);

        s.ctl().tap("Super+3");
        wait_until("workspace 3 on HEADLESS-1", PATIENCE, || {
            (output(&s, "HEADLESS-1").active_workspace.as_deref() == Some("3")).then_some(())
        });
        s.wait_window(|w| w.app_id == "defaults" && !w.visible);

        s.ctl().tap("Super+1");
        s.wait_window(|w| w.app_id == "defaults" && w.visible && w.focused);
        s.ctl().tap("Super+Shift+2");
        let moved =
            s.wait_window(|w| w.app_id == "defaults" && w.workspace.as_deref() == Some("2") && w.visible && w.focused);
        assert_eq!(output(&s, "HEADLESS-1").active_workspace.as_deref(), Some("2"));
        assert_eq!(focus(&s)["window"], json!(moved.id));

        s.ctl().tap("Alt+F4");
        s.ipc().wait_no_window(|w| w.app_id == "defaults", PATIENCE);

        s.ctl().tap("Super+Shift+E");
        assert!(s.wait_skarn_exit(PATIENCE).is_some(), "Skarn did not exit");
        Ok(())
    }
}

/*
 * WS-4 and WS-5: the port with workspaces (S1.QS.6)
 */

/// The bar over the port's plain background: `Theme.bar` (#202326 at 0.94) over #1b1e20.
const PORT_BAR_COLOUR: Rgb = Rgb(32, 35, 38);

/// The app ids of the windows the port's taskbar lists (`qs_state().apps`).
fn port_apps(s: &Session) -> Vec<String> {
    let state = s.qs_state();
    state["apps"]
        .as_array()
        .map(|apps| {
            apps.iter()
                .flat_map(|a| a["windows"].as_array().cloned().unwrap_or_default())
                .filter_map(|w| s.ipc().windows().into_iter().find(|win| json!(win.id) == w["id"]))
                .map(|w| w.app_id)
                .collect()
        })
        .unwrap_or_default()
}

scenario! {
    /// WS-4: `Super+S` (bound to `toggle-special-workspace`, as the user's config does, here
    /// for the scratchpad `magic`) shows the special workspace over the output and hides it
    /// again; the windows on it are never in the port's taskbar, while the others are.
    fn ws4_special_workspace_toggle_with_the_port() -> Result<(), Skip> {
        gate()?;
        let s = SessionBuilder::new()
            .bind("Super+S", r#"{ toggle-special-workspace = "magic" }"#)
            .quickshell()
            .start()?;
        s.require_ipc()?;
        let _regular = s.solid_window_with("regular", [0, 0, 255], &["--size", "400x300"]);
        s.wait_window(|w| w.app_id == "regular" && w.visible);
        let _scratch = s.solid_window_with("scratch", [255, 0, 0], &["--size", "400x300"]);
        let scratch = s.wait_window(|w| w.app_id == "scratch" && w.visible);
        s.ipc()
            .action(json!({ "move-window-to-workspace": { "workspace": "special:magic", "id": scratch.id, "follow": false } }))
            .expect("move-window-to-workspace");
        s.wait_window(|w| w.app_id == "scratch" && w.workspace.as_deref() == Some("special:magic") && !w.visible);
        wait_until("the taskbar without the scratchpad", PATIENCE, || {
            (port_apps(&s) == ["regular"]).then_some(())
        });

        s.ctl().tap("Super+S");
        s.wait_window(|w| w.app_id == "scratch" && w.visible);
        assert_eq!(output(&s, "HEADLESS-1").special_workspace.as_deref(), Some("special:magic"));
        s.wait_idle();
        assert_eq!(port_apps(&s), ["regular"], "a special workspace's window is in the taskbar");

        s.ctl().tap("Super+S");
        s.wait_window(|w| w.app_id == "scratch" && !w.visible);
        assert_eq!(output(&s, "HEADLESS-1").special_workspace, None);
        assert_eq!(port_apps(&s), ["regular"]);
        Ok(())
    }
}

scenario! {
    /// WS-5: a fullscreen window covers the bar on its workspace, but once another workspace is
    /// shown the bar is back (readback): the hidden fullscreen window does not keep it away.
    fn ws5_fullscreen_on_a_hidden_workspace_leaves_the_bar() -> Result<(), Skip> {
        gate()?;
        let s = SessionBuilder::new().quickshell().start()?;
        s.require_ipc()?;
        let bar = s.ipc().wait_for_layer(|l| l.namespace == "quickshell-bar", PATIENCE);
        let strip = LogicalRect::new(1500, bar.geometry.y + 14, 200, 6);
        let _anchor = s.solid_window_with("on-one", [0, 0, 255], &["--size", "400x300"]);
        s.wait_window(|w| w.app_id == "on-one" && w.visible);

        s.ctl().tap("Super+2");
        let _full = s.solid_window_with("full", [255, 0, 0], &["--fullscreen"]);
        s.wait_window(|w| w.app_id == "full" && w.fullscreen && w.visible && w.workspace.as_deref() == Some("2"));
        s.park_pointer();
        s.wait_idle();
        let covered = s.readback("HEADLESS-1", Some(strip));
        assert!(covered.all_near(Rgb(255, 0, 0), 1), "the fullscreen window: {}", covered.describe());

        s.ctl().tap("Super+1");
        s.wait_window(|w| w.app_id == "full" && !w.visible);
        s.park_pointer();
        s.wait_idle();
        let shown = s.readback("HEADLESS-1", Some(strip));
        assert!(shown.fraction(|p| p.near(PORT_BAR_COLOUR, 4)) > 0.9, "the bar: {}", shown.describe());
        Ok(())
    }
}
