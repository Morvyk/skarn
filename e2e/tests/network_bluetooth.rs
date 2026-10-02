//! The Network and Bluetooth buttons end to end (`docs/design/panel/05-network-bluetooth.md`,
//! package NB.0): the real Skarn with the real panel helper, whose two services are stubs until
//! NET.1 and BT.1. NET.3 and BT.3 append NB-1 ... NB-16 below.
//!
//! Every scenario begins with `gate()?`, finds the panel's places by their anchors and waits on
//! state, never on sleeps. The helper's rfkill and sysfs seams point at files of the session.

use serde_json::json;
use skarn_e2e::*;

fn output(s: &Session) -> String {
    s.outputs()[0].clone()
}

fn state_of(s: &Session, service: &str) -> Option<String> {
    s.panel_stats().helpers.panel.services.get(service).cloned()
}

scenario! {
    /// NB-0a: with the stub services, the Network button shows (unavailable) once the helper has
    /// reported, the Bluetooth button stays hidden under `auto` (no hardware is known), both
    /// popups open with `panel-toggle` and close with it, and the button opens its popup.
    fn nb_0a_the_buttons_and_popups_exist() -> Result<(), Skip> {
        gate()?;
        let s = SessionBuilder::new().panel().start()?;
        let out = output(&s);
        let network = wait_until("the network button", PATIENCE, || s.panel_layout(&out).anchor("network").cloned());
        assert_eq!(network.label.as_deref(), Some("unavailable"));
        assert!(s.panel_layout(&out).anchor("bluetooth").is_none(), "no Bluetooth hardware is known");

        s.click_anchor(&out, "network");
        let message = s.anchor(&out, "network:message");
        assert!(message.width > 0);
        let layout = s.panel_layout(&out);
        assert_eq!(
            layout.anchor("network:message").and_then(|a| a.label.clone()).as_deref(),
            Some("Network is unavailable")
        );
        s.click_anchor(&out, "network");
        wait_until("the popup to close", PATIENCE, || {
            s.panel_layout(&out).anchor("network:popup").is_none().then_some(())
        });

        // A hidden button's popup still opens by its action.
        s.ipc()
            .action(json!({ "panel-toggle": { "popup": "bluetooth", "output": out } }))
            .expect("panel-toggle bluetooth failed");
        s.anchor(&out, "bluetooth:popup");
        Ok(())
    }
}

scenario! {
    /// NB-0b: `enable = false` removes everything: no button and a `Disabled` state for both
    /// services (so no D-Bus name, no agent and no call); `show_in_bar = "always"` shows the
    /// Bluetooth button without any hardware.
    fn nb_0b_enable_false_removes_everything() -> Result<(), Skip> {
        gate()?;
        {
            let s = SessionBuilder::new()
                .panel()
                .config("[panel.network]\nenable = false\n[panel.bluetooth]\nenable = false\n")
                .start()?;
            let out = output(&s);
            wait_until("both services off", PATIENCE, || {
                (state_of(&s, "network-manager").as_deref() == Some("off")
                    && state_of(&s, "bluez").as_deref() == Some("off"))
                .then_some(())
            });
            let layout = s.panel_layout(&out);
            assert!(layout.anchor("network").is_none() && layout.anchor("bluetooth").is_none());
        }
        let s = SessionBuilder::new()
            .panel()
            .config("[panel.bluetooth]\nshow_in_bar = \"always\"\n")
            .start()?;
        let out = output(&s);
        let button = wait_until("the bluetooth button", PATIENCE, || {
            s.panel_layout(&out).anchor("bluetooth").cloned()
        });
        assert_eq!(button.label.as_deref(), Some("unavailable"));
        Ok(())
    }
}
