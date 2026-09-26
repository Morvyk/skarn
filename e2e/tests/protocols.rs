//! The window-management protocols end to end (04 §4.7, "Protocols"): PR-1 and PR-3 are
//! S1.QS.6's, PR-2, PR-6, PR-7 and PR-9 S1.TEST.8's, PR-4 S1.WM.13's, PR-5 S1.WM.15's, PR-8
//! S1.WM.9's (contract A32). Each owner appends its scenarios here.
//!
//! Scenarios are written with `skarn_e2e::scenario!` and begin with `gate()?` (contract A32).
//! The protocol clients are `e2e-probe`'s subcommands (`skarn_e2e::probes`): `wlr-toplevels`,
//! `ext-workspaces`, `lock`, `idle`, `export-frame`.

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
