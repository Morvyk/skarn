//! The Network and Bluetooth buttons end to end (`docs/design/panel/05-network-bluetooth.md`,
//! package NB.0): the real Skarn with the real panel helper. NET.3 adds NB-1 ... NB-9 (the Wi-Fi and Ethernet
//! scenarios, against a `FakeNetworkManager` on the session's private system bus); BT.3 appends
//! NB-10 ... NB-16 below.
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
    /// NB-0a: with no NetworkManager on the bus, the Network button shows (unavailable) once the
    /// helper has reported, the Bluetooth button stays hidden under `auto` (no hardware is known), both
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
            Some("NetworkManager is not installed"),
            "the session's private bus has no NetworkManager"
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

// ---- NET.3: the Wi-Fi and Ethernet scenarios (NB-1 ... NB-9) ------------------------------------
//
// Skarn, the real panel helper and a `FakeNetworkManager` on the session's private system bus. A
// scenario starts the fake after the session, as a daemon that starts late: the helper follows the
// bus name. Passwords are typed on the test keyboard, as a person types them.

mod network {
    use std::time::Duration;

    use skarn_testkit::TEST_PASSWORD;
    use skarn_testkit::networkmanager::{ApSpec, FakeNetworkManager, ProfileSpec, WIFI_CAPS, active_state};

    use super::*;

    /// A wired and a Wi-Fi device with HomeNet (saved, secured), Cafe (open) and Neighbour
    /// (secured, unknown) in the air.
    pub fn lab(s: &Session) -> FakeNetworkManager {
        let nm = FakeNetworkManager::start(s.system_bus_address().expect("a panel session has a system bus"));
        nm.add_ethernet("eno1");
        let wifi = nm.add_wifi("wlan0", WIFI_CAPS);
        nm.add_ap(ApSpec::new(wifi, "HomeNet", 80).wpa2_psk());
        nm.add_ap(ApSpec::new(wifi, "Cafe", 55));
        nm.add_ap(ApSpec::new(wifi, "Neighbour", 35).wpa2_psk());
        nm.add_profile(
            ProfileSpec::wifi("HomeNet")
                .psk(TEST_PASSWORD)
                .autoconnect(false)
                .timestamp(1_700_000_000),
        );
        nm.set_expected_psk("HomeNet", TEST_PASSWORD);
        nm.set_expected_psk("Neighbour", TEST_PASSWORD);
        nm
    }

    pub fn open(s: &Session, out: &str) {
        s.ipc()
            .action(json!({ "panel-toggle": { "popup": "network", "output": out } }))
            .expect("panel-toggle network failed");
        s.anchor(out, "network:popup");
    }

    pub fn label_of(s: &Session, out: &str, key: &str) -> Option<String> {
        s.panel_layout(out).anchor(key).and_then(|anchor| anchor.label.clone())
    }

    /// The anchor key of the row called `name`, once the popup lists it.
    pub fn row(s: &Session, out: &str, name: &str) -> String {
        let prefix = format!("{name} ·");
        wait_until(&format!("the row {name}"), PATIENCE, || {
            s.panel_layout(out)
                .anchors
                .iter()
                .find(|anchor| {
                    anchor.key.starts_with("network:row:")
                        && anchor.key.matches(':').count() == 2
                        && anchor.label.as_deref().is_some_and(|label| label.starts_with(&prefix))
                })
                .map(|anchor| anchor.key.clone())
        })
    }

    /// Waits until the row's label (its name, a dot and its subtitle) contains `text`.
    pub fn wait_row(s: &Session, out: &str, key: &str, text: &str) {
        wait_until(&format!("{key} to say {text:?}"), PATIENCE, || {
            label_of(s, out, key).filter(|label| label.contains(text)).map(|_| ())
        });
    }

    /// The popup's rows, top to bottom, by their anchors' order.
    pub fn order(s: &Session, out: &str) -> Vec<String> {
        s.panel_layout(out)
            .anchors
            .iter()
            .filter(|anchor| anchor.key.starts_with("network:row:") && anchor.key.matches(':').count() == 2)
            .filter_map(|anchor| anchor.label.clone())
            .map(|label| label.split(" ·").next().unwrap_or_default().to_owned())
            .collect()
    }

    /// What the session logged that holds `secret`, apart from the test socket's own echo of what
    /// the test typed.
    pub fn leaks(s: &Session, secret: &str) -> Vec<String> {
        let mut lines = s.logs_contain(secret);
        lines.retain(|line| !line.contains("test socket: request"));
        lines
    }

    pub fn typed(s: &Session, text: &str) {
        s.ctl().type_text(text);
        s.ctl().tap("Return");
    }

    pub fn secrets_are_nowhere(s: &Session, nm: &FakeNetworkManager, out: &str, secrets: &[&str]) {
        for secret in secrets {
            let found = leaks(s, secret);
            assert!(found.is_empty(), "{secret:?} is in the session's logs: {found:?}");
            assert!(
                nm.calls().iter().all(|call| !call.contains(secret)),
                "{secret:?} is in what the fake NetworkManager recorded"
            );
            let layout = format!("{:?}", s.panel_layout(out));
            assert!(!layout.contains(secret), "{secret:?} is in the layout: {layout}");
        }
    }

    scenario! {
        /// NB-1: `panel-toggle network` opens the popup, the rows are the fake's networks (saved,
        /// open and secured, with the cable), and the button shows the link.
        fn nb_1_the_popup_lists_what_networkmanager_knows() -> Result<(), Skip> {
            gate()?;
            let s = SessionBuilder::new().panel().start()?;
            let out = output(&s);
            let _nm = lab(&s);
            wait_until("the network button", PATIENCE, || {
                s.panel_layout(&out).anchor("network").filter(|a| a.label.as_deref() != Some("unavailable")).cloned()
            });
            open(&s, &out);
            let home = row(&s, &out, "HomeNet");
            let cafe = row(&s, &out, "Cafe");
            let neighbour = row(&s, &out, "Neighbour");
            row(&s, &out, "eno1");
            assert!(label_of(&s, &out, &home).unwrap().contains("Saved · Last used"));
            assert!(label_of(&s, &out, &cafe).unwrap().ends_with("Open"));
            assert!(label_of(&s, &out, &neighbour).unwrap().ends_with("WPA2"));
            assert!(s.panel_layout(&out).anchor("network:switch").is_some());
            Ok(())
        }
    }

    scenario! {
        /// NB-2: connecting to a known network activates its profile against its access point;
        /// the row turns Connected and moves to the top.
        fn nb_2_a_known_network_connects_and_moves_up() -> Result<(), Skip> {
            gate()?;
            let s = SessionBuilder::new().panel().start()?;
            let out = output(&s);
            let nm = lab(&s);
            // Cafe was used more recently than HomeNet: it is first among the known ones.
            nm.add_profile(ProfileSpec::wifi("Cafe").timestamp(1_800_000_000));
            open(&s, &out);
            let home = row(&s, &out, "HomeNet");
            wait_until("Cafe first", PATIENCE, || (order(&s, &out).first().map(String::as_str) == Some("Cafe")).then_some(()));
            s.click_anchor(&out, &format!("{home}:action"));
            let call = nm.wait_call("ActivateConnection HomeNet wlan0 ap");
            assert!(call.starts_with("ActivateConnection HomeNet wlan0 ap"), "{call}");
            wait_row(&s, &out, &home, "Connected");
            assert_eq!(order(&s, &out)[0], "HomeNet", "the connected network is on top");
            assert_eq!(label_of(&s, &out, &format!("{home}:action")).as_deref(), Some("Disconnect"));
            wait_until("the bar button", PATIENCE, || {
                (label_of(&s, &out, "network").as_deref() == Some("wifi")).then_some(())
            });
            Ok(())
        }
    }

    scenario! {
        /// NB-3: a secured network that is not known asks for a password in the popup; typed as
        /// physical input, it makes a system-wide profile that autoconnects, and the password is in
        /// no log of the session.
        fn nb_3_a_typed_password_connects_a_new_network() -> Result<(), Skip> {
            gate()?;
            let s = SessionBuilder::new().panel().start()?;
            let out = output(&s);
            let nm = lab(&s);
            open(&s, &out);
            let neighbour = row(&s, &out, "Neighbour");
            s.click_anchor(&out, &format!("{neighbour}:action"));
            s.anchor(&out, "network:prompt:field");
            assert!(s.panel_layout(&out).anchor("network:prompt:connect").unwrap().is("disabled"));
            s.ctl().type_text(TEST_PASSWORD);
            wait_until("the dots", PATIENCE, || {
                (label_of(&s, &out, "network:prompt:field").map(|label| label.chars().count()) == Some(TEST_PASSWORD.len()))
                    .then_some(())
            });
            assert!(
                label_of(&s, &out, "network:prompt:field").unwrap().chars().all(|c| c == '•'),
                "the field shows dots, never the text"
            );
            s.ctl().tap("Return");
            let call = nm.wait_call("AddAndActivateConnection ssid=Neighbour");
            assert!(
                call.contains("key-mgmt=wpa-psk") && call.contains("secret=set") && call.contains("autoconnect=true")
                    && call.contains("permissions=none"),
                "{call}"
            );
            wait_row(&s, &out, &neighbour, "Connected");
            assert!(nm.profile_secret_is("Neighbour", TEST_PASSWORD), "NetworkManager holds it");
            assert_eq!(nm.profile_autoconnect("Neighbour"), Some(true));
            wait_until("the card to close", PATIENCE, || {
                s.panel_layout(&out).anchor("network:prompt").is_none().then_some(())
            });
            secrets_are_nowhere(&s, &nm, &out, &[TEST_PASSWORD]);
            Ok(())
        }
    }

    scenario! {
        /// NB-4: a wrong password asks again in the popup ("Wrong password, try again") and the
        /// right one connects; cancelling the prompt fails the attempt and leaves no half-made
        /// profile. No password is in a log.
        fn nb_4_a_wrong_password_asks_again_and_a_cancel_leaves_nothing() -> Result<(), Skip> {
            gate()?;
            const WRONG: &str = "not-the-password";
            let s = SessionBuilder::new().panel().start()?;
            let out = output(&s);
            let nm = lab(&s);
            nm.add_ap(ApSpec::new(skarn_testkit::networkmanager::DeviceId(2), "Guest2", 45).wpa2_psk());
            nm.set_expected_psk("Guest2", TEST_PASSWORD);
            open(&s, &out);
            let neighbour = row(&s, &out, "Neighbour");
            s.click_anchor(&out, &format!("{neighbour}:action"));
            s.anchor(&out, "network:prompt:field");
            typed(&s, WRONG);
            wait_until("the retry", PATIENCE, || {
                label_of(&s, &out, "network:prompt")
                    .filter(|label| label.ends_with("Wrong password, try again"))
                    .map(|_| ())
            });
            typed(&s, TEST_PASSWORD);
            wait_row(&s, &out, &neighbour, "Connected");
            assert!(nm.profile_secret_is("Neighbour", TEST_PASSWORD));

            // The other network: a wrong password, then cancel. (An open row freezes the list, so
            // the row that was opened closes first and the new network can show.)
            s.click_anchor(&out, &neighbour);
            let guest = row(&s, &out, "Guest2");
            s.click_anchor(&out, &format!("{guest}:action"));
            s.anchor(&out, "network:prompt:field");
            typed(&s, WRONG);
            wait_until("the retry", PATIENCE, || {
                label_of(&s, &out, "network:prompt")
                    .filter(|label| label.ends_with("Wrong password, try again"))
                    .map(|_| ())
            });
            s.click_anchor(&out, "network:prompt:cancel");
            wait_until("the profile to be forgotten", PATIENCE, || nm.profile("Guest2").is_none().then_some(()));
            wait_until("the card to go", PATIENCE, || {
                s.panel_layout(&out).anchor("network:prompt").is_none().then_some(())
            });
            wait_row(&s, &out, &row(&s, &out, "Guest2"), "No password was given");
            secrets_are_nowhere(&s, &nm, &out, &[TEST_PASSWORD, WRONG]);
            Ok(())
        }
    }

    scenario! {
        /// NB-5: a saved network's "Connect automatically" switch rewrites the profile without
        /// losing its password, and Forget (with its confirmation) deletes it.
        fn nb_5_autoconnect_and_forget() -> Result<(), Skip> {
            gate()?;
            let s = SessionBuilder::new().panel().start()?;
            let out = output(&s);
            let nm = lab(&s);
            open(&s, &out);
            let home = row(&s, &out, "HomeNet");
            s.click_anchor(&out, &home);
            assert!(!s.panel_layout(&out).anchor(&format!("{home}:auto")).unwrap().is("selected"));
            s.click_anchor(&out, &format!("{home}:auto"));
            wait_until("autoconnect", PATIENCE, || (nm.profile_autoconnect("HomeNet") == Some(true)).then_some(()));
            assert!(nm.profile_secret_is("HomeNet", TEST_PASSWORD), "the stored password survived the update");
            wait_until("the switch to follow", PATIENCE, || {
                s.panel_layout(&out).anchor(&format!("{home}:auto")).filter(|a| a.is("selected")).map(|_| ())
            });

            s.click_anchor(&out, &format!("{home}:forget"));
            assert!(nm.profile("HomeNet").is_some(), "one click asks, it does not forget");
            s.anchor(&out, &format!("{home}:keep"));
            s.click_anchor(&out, &format!("{home}:forget"));
            wait_until("the profile to go", PATIENCE, || nm.profile("HomeNet").is_none().then_some(()));
            // The network is still in the air: an unknown row now.
            wait_row(&s, &out, &row(&s, &out, "HomeNet"), "WPA2");
            Ok(())
        }
    }

    scenario! {
        /// NB-6: "Connect to hidden network" asks for a name, a security and a password, and the
        /// profile is made hidden.
        fn nb_6_a_hidden_network() -> Result<(), Skip> {
            gate()?;
            let s = SessionBuilder::new().panel().start()?;
            let out = output(&s);
            let nm = lab(&s);
            nm.set_expected_psk("Ghost", TEST_PASSWORD);
            open(&s, &out);
            row(&s, &out, "HomeNet");
            s.click_anchor(&out, "network:hidden");
            s.anchor(&out, "network:hidden:ssid");
            s.ctl().type_text("Ghost");
            wait_until("the name", PATIENCE, || {
                (label_of(&s, &out, "network:hidden:ssid").as_deref() == Some("Ghost")).then_some(())
            });
            s.click_anchor(&out, "network:hidden:field");
            s.ctl().type_text(TEST_PASSWORD);
            wait_until("connect to enable", PATIENCE, || {
                s.panel_layout(&out).anchor("network:hidden:connect").filter(|a| !a.is("disabled")).map(|_| ())
            });
            s.click_anchor(&out, "network:hidden:connect");
            let call = nm.wait_call("AddAndActivateConnection ssid=Ghost");
            assert!(call.contains("hidden=true") && call.contains("key-mgmt=wpa-psk") && call.ends_with("ap=/"), "{call}");
            wait_until("the hidden profile", PATIENCE, || {
                (nm.profile_bool("Ghost", "802-11-wireless", "hidden") == Some(true)).then_some(())
            });
            wait_row(&s, &out, &row(&s, &out, "Ghost"), "Connected");
            secrets_are_nowhere(&s, &nm, &out, &[TEST_PASSWORD]);
            Ok(())
        }
    }

    scenario! {
        /// NB-7: the Wi-Fi switch turns the radio off and on, and a cable that is unplugged says
        /// so and comes back.
        fn nb_7_the_wifi_switch_and_the_cable() -> Result<(), Skip> {
            gate()?;
            let s = SessionBuilder::new().panel().start()?;
            let out = output(&s);
            let nm = lab(&s);
            nm.add_profile(ProfileSpec::wired("Wired connection 1"));
            nm.autoconnect_now();
            nm.wait_active("Wired connection 1", active_state::ACTIVATED);
            open(&s, &out);
            let wired = row(&s, &out, "Wired connection 1");
            wait_row(&s, &out, &wired, "Connected");

            s.click_anchor(&out, "network:switch");
            wait_until("the radio to go off", PATIENCE, || (!nm.wifi_enabled()).then_some(()));
            wait_until("the message", PATIENCE, || {
                (label_of(&s, &out, "network:message").as_deref() == Some("Wi-Fi is off")).then_some(())
            });
            s.click_anchor(&out, "network:action");
            wait_until("the radio to come back", PATIENCE, || nm.wifi_enabled().then_some(()));
            row(&s, &out, "Cafe");

            nm.set_carrier(skarn_testkit::networkmanager::DeviceId(1), false);
            wait_until("the cable", PATIENCE, || {
                s.panel_layout(&out)
                    .anchors
                    .iter()
                    .any(|a| a.label.as_deref().is_some_and(|l| l.ends_with("Cable unplugged")))
                    .then_some(())
            });
            nm.set_carrier(skarn_testkit::networkmanager::DeviceId(1), true);
            wait_row(&s, &out, &row(&s, &out, "Wired connection 1"), "Connected");
            Ok(())
        }
    }

    scenario! {
        /// NB-8: NetworkManager stopping while the popup is open shows its state and the rows are
        /// back when it starts again.
        fn nb_8_networkmanager_stops_and_starts() -> Result<(), Skip> {
            gate()?;
            let s = SessionBuilder::new().panel().start()?;
            let out = output(&s);
            let nm = lab(&s);
            open(&s, &out);
            row(&s, &out, "HomeNet");
            nm.stop();
            wait_until("the state", PATIENCE, || {
                label_of(&s, &out, "network:message").filter(|l| l.starts_with("NetworkManager is not")).map(|_| ())
            });
            assert!(s.panel_layout(&out).anchor("network:row:1").is_none());
            nm.start_again();
            row(&s, &out, "HomeNet");
            row(&s, &out, "Cafe");
            Ok(())
        }
    }

    scenario! {
        /// NB-9: while the popup is open the Wi-Fi is scanned about every ten seconds; once it
        /// closes, never again.
        fn nb_9_scans_run_only_while_the_popup_is_open() -> Result<(), Skip> {
            gate()?;
            let s = SessionBuilder::new().panel().start()?;
            let out = output(&s);
            let nm = lab(&s);
            wait_until("the button", PATIENCE, || s.panel_layout(&out).anchor("network").cloned());
            std::thread::sleep(Duration::from_millis(800));
            assert_eq!(nm.count_calls("RequestScan"), 0, "nothing scans while the popup is closed");
            open(&s, &out);
            wait_until("the first scan", PATIENCE, || (nm.count_calls("RequestScan") == 1).then_some(()));
            wait_until("the second scan", Duration::from_secs(15), || {
                (nm.count_calls("RequestScan") == 2).then_some(())
            });
            s.ipc()
                .action(json!({ "panel-toggle": { "popup": "network", "output": out } }))
                .expect("panel-toggle network failed");
            wait_until("the popup to close", PATIENCE, || {
                s.panel_layout(&out).anchor("network:popup").is_none().then_some(())
            });
            std::thread::sleep(Duration::from_secs(13));
            assert_eq!(nm.count_calls("RequestScan"), 2, "no scan after the close");
            Ok(())
        }
    }
}
