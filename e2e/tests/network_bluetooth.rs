//! The Network and Bluetooth buttons end to end (`docs/design/panel/05-network-bluetooth.md`,
//! package NB.0): the real Skarn with the real panel helper, whose two services are stubs until
//! NET.1 and BT.1. NET.3 and BT.3 append NB-1 ... NB-16 below.
//!
//! Every scenario begins with `gate()?`, finds the panel's places by their anchors and waits on
//! state, never on sleeps. The helper's rfkill and sysfs seams point at files of the session.

use std::time::Duration;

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

// ---- Bluetooth (package BT.3): NB-10 ... NB-16 ----------------------------------------------
//
// A private system bus carries `FakeBluez` (`org.bluez`); the helper's rfkill seam is the file the
// fake keeps in step with its `Powered`. Nothing here reaches the machine's Bluetooth stack.

use skarn_testkit::{AdapterSpec, DeviceSpec, FakeBluez, PairScript};

const HCI: &str = "hci0";
const SPEAKER: &str = "AA:BB:CC:00:00:01";
const PHONE: &str = "AA:BB:CC:00:00:03";
const ANON: &str = "AA:BB:CC:00:00:04";

/// A bluetoothd on the session's private system bus with an adapter, a paired speaker, a named
/// phone and an unnamed device in reach (RSSI set: BlueZ would report it while scanning).
fn bluez(s: &Session) -> FakeBluez {
    let bluez = FakeBluez::start(s.system_bus_address().expect("a panel session has a system bus"));
    bluez.use_rfkill(s.dirs().run.join(skarn_e2e::session::RFKILL_SEAM));
    bluez.add_adapter(AdapterSpec::new(HCI));
    bluez.add_device(DeviceSpec::new(HCI, SPEAKER).name("Speaker").paired());
    bluez.add_device(DeviceSpec::new(HCI, PHONE).name("Phone").rssi(-70));
    bluez.add_device(DeviceSpec::new(HCI, ANON).rssi(-40));
    bluez
}

fn path(address: &str) -> String {
    skarn_testkit::bluez::device_path(HCI, address)
}

/// The rows of the open popup, top to bottom: (key, label).
fn rows(s: &Session, out: &str) -> Vec<(String, String)> {
    let mut rows: Vec<_> = s
        .panel_layout(out)
        .anchors
        .iter()
        .filter(|a| a.key.starts_with("bluetooth:row:") && a.key.matches(':').count() == 2)
        .map(|a| (a.rect.y, a.key.clone(), a.label.clone().unwrap_or_default()))
        .collect();
    rows.sort();
    rows.into_iter().map(|(_, key, label)| (key, label)).collect()
}

/// The key of the row whose label starts with `name`, once it shows.
fn row_of(s: &Session, out: &str, name: &str) -> String {
    wait_until(&format!("the row of {name}"), PATIENCE, || {
        rows(s, out)
            .into_iter()
            .find(|(_, label)| label.starts_with(name))
            .map(|(key, _)| key)
    })
}

fn open_bluetooth(s: &Session, out: &str) {
    wait_until("the bluetooth button", PATIENCE, || s.panel_layout(out).anchor("bluetooth").cloned());
    s.click_anchor(out, "bluetooth");
    s.anchor(out, "bluetooth:popup");
}

scenario! {
    /// NB-10: the popup lists the adapter's devices, the paired one first and, among the nearby
    /// ones, the named device above the address-only one even though the latter is stronger.
    fn nb_10_named_devices_are_above_unnamed_ones() -> Result<(), Skip> {
        gate()?;
        let s = SessionBuilder::new().panel().start()?;
        let out = output(&s);
        let _bluez = bluez(&s);
        open_bluetooth(&s, &out);
        let speaker = row_of(&s, &out, "Speaker");
        let phone = row_of(&s, &out, "Phone");
        let anon = row_of(&s, &out, "AA-BB-CC-00-00-04");
        let order: Vec<String> = rows(&s, &out).into_iter().map(|(key, _)| key).collect();
        let at = |key: &str| order.iter().position(|k| k == key).unwrap();
        assert!(at(&speaker) < at(&phone) && at(&phone) < at(&anon), "{order:?}");
        Ok(())
    }
}

scenario! {
    /// NB-11: discovery starts when the popup opens, once, and nobody holds a session two
    /// seconds after it closes.
    fn nb_11_discovery_follows_the_popup() -> Result<(), Skip> {
        gate()?;
        let s = SessionBuilder::new().panel().start()?;
        let out = output(&s);
        let bluez = bluez(&s);
        assert!(bluez.sessions(HCI).is_empty(), "no scan before the popup opens");
        open_bluetooth(&s, &out);
        wait_until("a discovery session", PATIENCE, || (!bluez.sessions(HCI).is_empty()).then_some(()));
        assert_eq!(bluez.calls().iter().filter(|call| call.starts_with("StartDiscovery")).count(), 1);
        s.click_anchor(&out, "bluetooth");
        wait_until("the popup to close", PATIENCE, || {
            s.panel_layout(&out).anchor("bluetooth:popup").is_none().then_some(())
        });
        wait_until("no session two seconds after", Duration::from_secs(4), || {
            bluez.sessions(HCI).is_empty().then_some(())
        });
        Ok(())
    }
}

scenario! {
    /// NB-12: pairing from the popup with numeric comparison: the six digits show, "Pair" answers
    /// yes, and the device ends up paired, trusted and connected.
    fn nb_12_pair_with_numeric_comparison() -> Result<(), Skip> {
        gate()?;
        let s = SessionBuilder::new().panel().start()?;
        let out = output(&s);
        let bluez = bluez(&s);
        bluez.set_pair_script(&path(PHONE), PairScript::NumericComparison { passkey: 424_242 });
        open_bluetooth(&s, &out);
        let phone = row_of(&s, &out, "Phone");
        s.click_anchor(&out, &format!("{phone}:action"));
        let code = wait_until("the code", PATIENCE, || s.panel_layout(&out).anchor("bluetooth:prompt:code").cloned());
        assert_eq!(code.label.as_deref(), Some("424 242"));
        s.click_anchor(&out, "bluetooth:prompt:accept");
        wait_until("paired, trusted and connected", PATIENCE, || {
            bluez.device(&path(PHONE)).filter(|d| d.paired && d.trusted && d.connected).map(|_| ())
        });
        wait_until("the card to go", PATIENCE, || {
            s.panel_layout(&out).anchor("bluetooth:prompt").is_none().then_some(())
        });
        Ok(())
    }
}

scenario! {
    /// NB-13: a pairing a nearby device starts, with the popup closed, opens the popup by itself
    /// without taking the keyboard (Return does not answer it), and a click accepts.
    fn nb_13_a_remote_pairing_opens_the_popup_without_the_keyboard() -> Result<(), Skip> {
        gate()?;
        let s = SessionBuilder::new().panel().start()?;
        let out = output(&s);
        let bluez = bluez(&s);
        wait_until("the bluetooth button", PATIENCE, || s.panel_layout(&out).anchor("bluetooth").cloned());
        assert!(s.panel_layout(&out).anchor("bluetooth:popup").is_none());
        bluez.remote_pairing(&path(PHONE), PairScript::Authorization);
        let title = wait_until("the popup to open by itself", PATIENCE, || {
            s.panel_layout(&out).anchor("bluetooth:prompt").cloned()
        });
        assert_eq!(title.label.as_deref(), Some("Phone wants to connect"));
        // The keyboard stayed where it was: these keys answer nothing.
        s.ctl().tap("Return");
        s.ctl().tap("space");
        s.wait_idle();
        assert!(s.panel_layout(&out).anchor("bluetooth:prompt").is_some(), "keys must not answer a remote prompt");
        s.click_anchor(&out, "bluetooth:prompt:accept");
        assert_eq!(bluez.wait_remote_result(&path(PHONE)), Ok(()));
        Ok(())
    }
}

scenario! {
    /// NB-14: bluetoothd gone shows the message, back brings the list.
    fn nb_14_bluetoothd_stopped_and_started() -> Result<(), Skip> {
        gate()?;
        let s = SessionBuilder::new().panel().start()?;
        let out = output(&s);
        let bluez = bluez(&s);
        open_bluetooth(&s, &out);
        row_of(&s, &out, "Speaker");
        bluez.stop();
        let message = wait_until("the message", PATIENCE, || s.panel_layout(&out).anchor("bluetooth:message").cloned());
        assert!(message.label.unwrap_or_default().contains("Bluetooth"));
        bluez.start_again();
        row_of(&s, &out, "Speaker");
        Ok(())
    }
}

scenario! {
    /// NB-15: turning Bluetooth on from a soft rfkill block writes the unblock to the rfkill file
    /// and powers the adapter. (Airplane mode, which blocks Wi-Fi too, is the network service's.)
    fn nb_15_the_switch_clears_a_soft_block_through_rfkill() -> Result<(), Skip> {
        gate()?;
        let s = SessionBuilder::new().panel().start()?;
        let out = output(&s);
        let bluez = bluez(&s);
        let file = s.dirs().run.join(skarn_e2e::session::RFKILL_SEAM);
        open_bluetooth(&s, &out);
        row_of(&s, &out, "Speaker");
        bluez.set_rfkill(true, false);
        wait_until("the off card", PATIENCE, || s.panel_layout(&out).anchor("bluetooth:turn-on").cloned());
        let before = std::fs::metadata(&file).unwrap().len();
        s.click_anchor(&out, "bluetooth:turn-on");
        wait_until("the adapter powered", PATIENCE, || bluez.powered(HCI).then_some(()));
        assert!(std::fs::metadata(&file).unwrap().len() > before, "an unblock event was written");
        row_of(&s, &out, "Speaker");
        Ok(())
    }
}

scenario! {
    /// NB-16: a PIN typed into the popup reaches bluetoothd and is in no log, in `panel-stats` or
    /// in the fake's record of calls.
    fn nb_16_no_secret_in_logs() -> Result<(), Skip> {
        gate()?;
        let s = SessionBuilder::new().panel().start()?;
        let out = output(&s);
        let bluez = bluez(&s);
        const PIN: &str = "xK9qWm";
        bluez.set_pair_script(&path(PHONE), PairScript::PinCode { expect: PIN.into() });
        open_bluetooth(&s, &out);
        let phone = row_of(&s, &out, "Phone");
        s.click_anchor(&out, &format!("{phone}:action"));
        let field = wait_until("the PIN field", PATIENCE, || s.panel_layout(&out).anchor("bluetooth:prompt:field").cloned());
        assert_eq!(field.label.as_deref(), Some(""));
        s.click_anchor(&out, "bluetooth:prompt:field");
        s.ctl().type_text(PIN);
        wait_until("the dots", PATIENCE, || {
            let layout = s.panel_layout(&out);
            let label = layout.anchor("bluetooth:prompt:field")?.label.clone()?;
            (label.chars().count() == PIN.len()).then_some(())
        });
        s.ctl().tap("Return");
        wait_until("paired", PATIENCE, || bluez.device(&path(PHONE)).filter(|d| d.paired).map(|_| ()));
        // The test socket logs the keys the harness itself injects; that is the harness's own
        // input, not the product's handling of the PIN.
        let leaks: Vec<String> = s.logs_contain(PIN).into_iter().filter(|line| !line.contains("testctl")).collect();
        assert!(leaks.is_empty(), "the PIN is in a log: {leaks:?}");
        assert!(!format!("{:?}", s.panel_stats()).contains(PIN));
        assert!(bluez.calls().iter().all(|call| !call.contains(PIN)));
        Ok(())
    }
}
