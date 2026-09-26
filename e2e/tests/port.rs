//! The Quickshell port end to end (04 §4.7, "The port"): QS-1…QS-15 and QS-19 are S1.QS.6's,
//! QS-16 and QS-17 S1.QS.7's, QS-18 S1.QS.8's (contract A32). Each owner appends its scenarios
//! here.
//!
//! Scenarios are written with `skarn_e2e::scenario!`, begin with `gate()?` (contract A32) and
//! start their session with `SessionBuilder::new().quickshell()`, which copies the port from
//! `$SKARN_E2E_QS_CONFIG` (`make e2e`: the port's `main`, contract A30) and skips without `qs`
//! (`SKARN_E2E_STRICT=1` fails instead). The copy's lock screen accepts
//! `skarn_e2e::quickshell::TEST_PASSWORD`.

use serde_json::json;
use skarn_e2e::*;

/*
 * Regressions found by running the port on headless Skarn (S1.fix-qs)
 */

/// Fails when Skarn disconnected a client for a protocol error, or `qs` stopped answering.
fn assert_shell_alive(s: &Session) {
    let log = s.log();
    let killed: Vec<&str> = log
        .lines()
        .filter(|line| line.contains("killed by a protocol error"))
        .collect();
    assert!(killed.is_empty(), "{killed:#?}\n{}", s.qs_log());
    let state = s.qs_state();
    assert!(state.is_object(), "{state}");
}

/// Waits until the port's open bar popup (`Popups.active`) is `name` ("" for none).
fn wait_popup(s: &Session, name: &str) {
    wait_until(&format!("the popup {name:?}"), PATIENCE, || {
        (s.qs_state()["popup"] == name).then_some(())
    });
}

/// Whether Skarn says the session is locked.
fn skarn_locked(s: &Session) -> Option<bool> {
    s.ipc().request("session", json!({})).ok()?["session"]["locked"].as_bool()
}

/// The output that has the focus, as Skarn says.
fn focused_output(s: &Session) -> Value {
    s.ipc().request("focus", Value::Null).expect("the focus query failed")["focus"]["output"].clone()
}

/// Types the test password on the lock screen and presses Return until Skarn is unlocked: keys
/// that come before the lock screen's password field has the focus in Qt are lost, and nothing
/// tells the test when it has. A wrong (partial) password empties the field again.
fn unlock_with_password(s: &Session) {
    for _ in 0..5 {
        s.ctl().type_text(quickshell::TEST_PASSWORD);
        s.ctl().tap("Return");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while std::time::Instant::now() < deadline {
            if skarn_locked(s) == Some(false) {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
    }
    panic!("the lock screen did not unlock\n{}", s.qs_log());
}

/// Waits until no layer surface of `namespace` is left.
fn wait_layer_gone(s: &Session, namespace: &str) {
    wait_until(&format!("{namespace} to close"), PATIENCE, || {
        (!s.ipc().layers().iter().any(|layer| layer.namespace == namespace)).then_some(())
    });
}

scenario! {
    /// Closing an overlay (the launcher, the wallpaper picker, the clipboard picker) destroys its
    /// layer surface and then commits the bare `wl_surface` with a null buffer; Smithay's layer
    /// size check, left on the surface, disconnected `qs` for that commit.
    fn qs_closing_an_overlay_keeps_the_shell() -> Result<(), Skip> {
        gate()?;
        let s = SessionBuilder::new().quickshell().start()?;
        s.require_ipc()?;
        for (target, namespace) in [
            ("launcher", "quickshell-launcher"),
            ("wallpaper", "quickshell-wallpicker"),
            ("clipboard", "quickshell-clipboard"),
        ] {
            s.qs_call(target, "toggle", &[]);
            s.ipc().wait_for_layer(|layer| layer.namespace == namespace, PATIENCE);
            s.wait_idle();
            s.qs_call(target, "toggle", &[]);
            wait_layer_gone(&s, namespace);
            s.wait_idle();
            assert_shell_alive(&s);
        }
        Ok(())
    }
}

scenario! {
    /// At the unlock Qt destroys each lock surface and commits its bare `wl_surface` with a null
    /// buffer; Smithay's lock surface check, left on the surface, disconnected `qs` for that
    /// commit. Twice, so that the second lock reuses nothing the first left behind.
    fn qs_unlocking_keeps_the_shell() -> Result<(), Skip> {
        gate()?;
        let s = SessionBuilder::new().quickshell().start()?;
        s.require_ipc()?;
        for _ in 0..2 {
            s.qs_call("lock", "lock", &[]);
            wait_until("the lock", PATIENCE, || (skarn_locked(&s) == Some(true)).then_some(()));
            s.wait_idle();
            unlock_with_password(&s);
            s.wait_idle();
            assert_shell_alive(&s);
            assert_eq!(s.qs_state()["locked"], false);
        }
        Ok(())
    }
}

scenario! {
    /// The clipboard picker opens at the pointer, here on the output that is not the focused one
    /// (`focus_follows_pointer = false`), and takes the keyboard: the focused output moves there
    /// from inside Smithay's report of the focus change, where Skarn asked the keyboard for its
    /// focus under the keyboard's own lock and froze.
    fn qs_the_clipboard_picker_on_the_other_output_takes_the_keyboard() -> Result<(), Skip> {
        gate()?;
        let s = SessionBuilder::new()
            .output("HEADLESS-2", 1920, 1080, 60)
            .config("[workspaces]\nfocus_follows_pointer = false\n")
            .quickshell()
            .start()?;
        s.require_ipc()?;
        let outputs = s.ipc().outputs();
        let second = outputs.iter().find(|o| o.name == "HEADLESS-2").expect("HEADLESS-2");
        s.ctl()
            .pointer_move(f64::from(second.logical.x + 400), f64::from(second.logical.y + 300));
        s.wait_idle();
        assert_eq!(focused_output(&s), "HEADLESS-1");

        s.qs_call("clipboard", "toggle", &[]);
        let picker = s.ipc().wait_for_layer(
            |layer| layer.namespace == "quickshell-clipboard" && layer.focused,
            PATIENCE,
        );
        assert_eq!(picker.output.as_deref(), Some("HEADLESS-2"), "{picker:?}");
        assert_eq!(focused_output(&s), "HEADLESS-2");
        s.wait_idle();
        s.ctl().tap("Escape");
        wait_layer_gone(&s, "quickshell-clipboard");
        s.wait_idle();
        assert_shell_alive(&s);
        Ok(())
    }
}

scenario! {
    /// The clock's calendar is a `PopupWindow` with `grabFocus` on the bar. Qt asks for the
    /// `xdg_popup` grab before `get_popup` names the bar as the popup's parent, and Skarn refused
    /// a grab without a parent: neither Esc nor a click elsewhere closed the calendar. Now Esc
    /// closes it, a click on a window closes it, and one opened by `qs ipc call` after a click on
    /// the bar grabs too.
    fn qs_a_bar_popup_grabs_the_keyboard_and_the_pointer() -> Result<(), Skip> {
        gate()?;
        let s = SessionBuilder::new().quickshell().start()?;
        s.require_ipc()?;
        let _under = s.solid_window("under", [0, 0, 255]);
        let window = s.wait_window(|w| w.app_id == "under" && w.visible && w.focused);
        let bar = s.ipc().wait_for_layer(|layer| layer.namespace == "quickshell-bar", PATIENCE);
        let clock = (
            f64::from(bar.geometry.x + bar.geometry.width / 2),
            f64::from(bar.geometry.y + bar.geometry.height / 2),
        );
        s.wait_idle();

        // Esc closes it: the calendar has the keyboard.
        s.ctl().click(clock.0, clock.1);
        wait_popup(&s, "calendar");
        s.wait_idle();
        s.ctl().tap("Escape");
        wait_popup(&s, "");

        // A click on the window closes it, and the window has the keyboard again.
        s.ctl().click(clock.0, clock.1);
        wait_popup(&s, "calendar");
        s.wait_idle();
        let inside = (window.geometry.x + 20, window.geometry.y + 20);
        s.ctl().click(f64::from(inside.0), f64::from(inside.1));
        wait_popup(&s, "");
        s.wait_window(|w| w.app_id == "under" && w.focused);

        // Opened by the IPC after a click on the bar (away from the clock): it grabs too.
        s.ctl().click(clock.0 + 300.0, clock.1);
        s.wait_idle();
        s.qs_call("popup", "toggle", &["calendar"]);
        wait_popup(&s, "calendar");
        s.wait_idle();
        s.ctl().tap("Escape");
        wait_popup(&s, "");
        let grabs = s.log().lines().filter(|line| line.contains("popup grab started")).count();
        assert_eq!(grabs, 3, "every calendar grabbed");
        assert_shell_alive(&s);
        Ok(())
    }
}

/*
 * The control centre and its power menu (S1.QS.7): QS-16, QS-17
 */

/// Restarts `qs` with test seams in its environment (04 §2.21: `QS_SKARN_WEATHER_URL`,
/// `QS_SKARN_GPU_STATS`, `QS_SKARN_POWER_DRYRUN`), after `edit` has changed the installed
/// port. The returned client is the new `qs` (its log is [`Client::log`], not
/// [`Session::qs_log`]); dropping it stops `qs`.
fn restart_qs(s: &Session, env: &[(&str, &str)], edit: impl FnOnce(&std::path::Path)) -> Client {
    s.stop_qs();
    edit(s.qs_config().expect("the session runs qs"));
    let qs = s.spawn_with(&["qs", "-c", "skarn"], env);
    let env: skarn_e2e::dirs::Env = s.env().into_iter().collect();
    quickshell::wait_ready(&env).unwrap_or_else(|err| panic!("qs did not start again: {err}\n{}", qs.log()));
    qs
}

/// The port's `controlCentre` debug field.
fn control_centre(s: &Session) -> Value {
    s.qs_state()["controlCentre"].clone()
}

/// A point of the open control centre, `[x, y]` in its own coordinates, as a JSON pair.
fn point(value: &Value) -> Option<(f64, f64)> {
    Some((value.get(0)?.as_f64()?, value.get(1)?.as_f64()?))
}

/// Opens the control centre with the IPC and finds it on screen: Wayland tells no client where
/// its popup is, so the pointer goes to a spot the popup covers (just above the bar's right
/// end) and the port reports where that is in the popup. Returns what to add to a point of the
/// popup (`controlCentre.geometry`) to get a global one.
fn open_control_centre(s: &Session, qs: &Client) -> (f64, f64) {
    // Qt makes a grabbing popup only for a window that had input (as a user's shell has had), so
    // a click on an empty stretch of the bar comes first.
    let bar = s
        .ipc()
        .wait_for_layer(|layer| layer.namespace == "quickshell-bar", PATIENCE);
    s.ctl().click(
        f64::from(bar.geometry.x) + f64::from(bar.geometry.width) * 0.7,
        f64::from(bar.geometry.y + bar.geometry.height / 2),
    );
    s.wait_idle();
    s.qs_call("controlcentre", "toggle", &[]);
    wait_popup(s, "controlcentre");
    // No wait for idle outputs while it is open: its clock ring moves all the time.
    let spot = (
        f64::from(bar.geometry.x + bar.geometry.width - 150),
        f64::from(bar.geometry.y - 60),
    );
    s.ctl().pointer_move(spot.0, spot.1);
    let inside = wait_until("the pointer over the control centre", PATIENCE, || {
        point(&control_centre(s)["geometry"]["pointer"])
    });
    let offset = (spot.0 - inside.0, spot.1 - inside.1);
    // It opened above the bar.
    let size = point(&control_centre(s)["geometry"]["size"]).expect("no size in the debug state");
    assert!(
        offset.1 + size.1 <= f64::from(bar.geometry.y) + 0.5,
        "the control centre ({offset:?}, {size:?}) is not above the bar {:?}\n{}",
        bar.geometry,
        qs.log()
    );
    offset
}

/// Clicks the control centre's `target` (`power`, `playPause`).
fn click_in_control_centre(s: &Session, offset: (f64, f64), target: &str) {
    let at = point(&control_centre(s)["geometry"][target]).unwrap_or_else(|| panic!("no {target} button shown"));
    s.ctl().click(offset.0 + at.0, offset.1 + at.1);
}

/// Today as the port's clock card writes it: `(HH:mm, dd/MM/yyyy, "26th September 2026")`,
/// from `date` in the C locale (the card writes English whatever the locale).
fn today() -> (String, String, String) {
    let out = std::process::Command::new("date")
        .arg("+%H:%M|%d/%m/%Y|%-d|%B|%Y")
        .env("LC_ALL", "C")
        .output()
        .expect("cannot run date");
    let text = String::from_utf8(out.stdout).unwrap();
    let fields: Vec<&str> = text.trim().split('|').collect();
    let day: u32 = fields[2].parse().unwrap();
    let suffix = match (day % 100, day % 10) {
        (11..=13, _) => "th",
        (_, 1) => "st",
        (_, 2) => "nd",
        (_, 3) => "rd",
        _ => "th",
    };
    (
        fields[0].to_owned(),
        fields[1].to_owned(),
        format!("{day}{suffix} {} {}", fields[3], fields[4]),
    )
}

scenario! {
    /// QS-16: the control centre opens above the bar with the IPC; the weather card shows the
    /// fixture's forecast for the place in settings.json, over the fixture condition's
    /// background; the clock card shows today; the player shows two tabs with the playing player
    /// first and selected, and its play/pause button reaches that player; the GPU dials read the
    /// test command's numbers.
    fn qs_16_control_centre() -> Result<(), Skip> {
        gate()?;
        let s = SessionBuilder::new().quickshell().start()?;
        s.require_ipc()?;
        let first = services::FakeService::mpris(s.bus_address(), "first", "Paused Song", false);
        let second = services::FakeService::mpris(s.bus_address(), "second", "Playing Song", true);
        let fixture = format!("file://{}/fixtures/open-meteo.json", env!("CARGO_MANIFEST_DIR"));
        let qs = restart_qs(
            &s,
            &[
                ("QS_SKARN_WEATHER_URL", &fixture),
                ("QS_SKARN_GPU_STATS", "printf '42,1024,32768\\n'; exec sleep 60"),
            ],
            |port| {
                let path = port.join("settings.json");
                let mut settings: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
                settings["weather"] = json!({
                    "place": "Fixture Town",
                    "latitude": 59.33,
                    "longitude": 18.07,
                    "units": "celsius"
                });
                std::fs::write(&path, settings.to_string()).unwrap();
            },
        );

        let offset = open_control_centre(&s, &qs);
        let cc = control_centre(&s);
        assert_eq!(cc["open"], true, "{cc}");

        // The weather: the fixture's numbers, rounded as the card shows them.
        let weather = wait_until("the fixture's weather", PATIENCE, || {
            let weather = control_centre(&s)["weather"].clone();
            (weather["temperature"] == 12).then_some(weather)
        });
        assert_eq!(weather["place"], "Fixture Town", "{weather}");
        assert_eq!(weather["high"], 15, "{weather}");
        assert_eq!(weather["low"], 9, "{weather}");
        assert_eq!(weather["humidity"], 81, "{weather}");
        assert_eq!(weather["background"], "rain", "{weather}");
        let hours = weather["hours"].as_array().expect("no hours");
        assert_eq!(hours.len(), 24, "{weather}");
        // From the current hour (14:00, 14.8°) on: 00:00 the next day is the tenth.
        assert_eq!(hours[0], 15, "{weather}");
        assert_eq!(hours[10], 9, "{weather}");

        // The clock: today, and the date written out (around a minute's turn, either side).
        let before = today();
        let clock = control_centre(&s)["clock"].clone();
        let after = today();
        let now = |t: &(String, String, String)| json!({ "time": t.0, "date": t.1, "long": t.2 });
        assert!(clock == now(&before) || clock == now(&after), "{clock} is not {before:?}");

        // The player: two tabs, the playing one first and selected; play/pause reaches it.
        let media = wait_until("both players", PATIENCE, || {
            let media = control_centre(&s)["media"].clone();
            (media["players"].as_array().map(Vec::len) == Some(2)).then_some(media)
        });
        assert_eq!(media["players"], json!(["second", "first"]), "{media}");
        assert_eq!(media["selected"], "second", "{media}");
        click_in_control_centre(&s, offset, "playPause");
        // Quickshell sends Pause to a playing player (it has no PlayPause of its own).
        wait_until("play/pause on the playing player", PATIENCE, || {
            second.calls().into_iter().find(|call| call == "Pause" || call == "PlayPause")
        });
        let toggles = ["Play", "Pause", "PlayPause"];
        assert!(
            !first.calls().iter().any(|call| toggles.contains(&call.as_str())),
            "{:?}",
            first.calls()
        );

        // The system monitor: the test command's GPU line (1024 of 32768 MiB is 3 %).
        let stats = wait_until("the GPU dials", PATIENCE, || {
            let stats = control_centre(&s)["stats"].clone();
            (stats["gpu"] == 42).then_some(stats)
        });
        assert_eq!(stats["vram"], 3, "{stats}");
        assert!(stats["cpu"].is_number() || stats["cpu"].is_null(), "{stats}");
        assert!(stats["ram"].as_f64().is_some_and(|ram| ram > 0.0 && ram <= 100.0), "{stats}");

        s.qs_call("controlcentre", "close", &[]);
        wait_popup(&s, "");
        assert_eq!(control_centre(&s)["open"], false);
        let log = qs.log();
        let problems = quickshell::log_problems(&log);
        assert!(problems.is_empty(), "{problems:#?}");
        Ok(())
    }
}

/// Opens the power menu from the control centre's power button; waits until it has the keyboard
/// with Lock chosen.
fn open_power_menu(s: &Session, qs: &Client) -> Layer {
    let offset = open_control_centre(s, qs);
    click_in_control_centre(s, offset, "power");
    let layer = s
        .ipc()
        .wait_for_layer(|layer| layer.namespace == "quickshell-power" && layer.focused, PATIENCE);
    wait_until("the power menu", PATIENCE, || {
        let cc = control_centre(s);
        (cc["power"] == true && cc["powerSelected"] == "lock").then_some(())
    });
    assert_eq!(s.qs_state()["popup"], "power", "the control centre closes for it");
    s.wait_idle();
    layer
}

/// Moves the power menu's choice right to `verb`, one key at a time, checking each move (a key
/// Qt lost is pressed again).
fn choose(s: &Session, verb: &str) {
    for _ in 0..10 {
        let current = control_centre(s)["powerSelected"].clone();
        if current == verb {
            return;
        }
        s.ctl().tap("Right");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while std::time::Instant::now() < deadline && control_centre(s)["powerSelected"] == current {
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
    }
    panic!("the power menu never chose {verb}");
}

/// The dry-run file's lines.
fn dry_run(path: &std::path::Path) -> String {
    std::fs::read_to_string(path).unwrap_or_default()
}

scenario! {
    /// QS-17: the power button opens a layer covering the focused output, which Esc closes;
    /// with `QS_SKARN_POWER_DRYRUN`, Suspend writes `suspend` at once, Reboot writes `reboot`
    /// only at the second press, and Log out pressed twice ends Skarn cleanly.
    fn qs_17_power_menu() -> Result<(), Skip> {
        gate()?;
        let s = SessionBuilder::new().quickshell().start()?;
        s.require_ipc()?;
        let file = s.dirs().path().join("power-dryrun");
        let qs = restart_qs(&s, &[("QS_SKARN_POWER_DRYRUN", file.to_str().unwrap())], |_| {});

        // It covers the focused output and Esc closes it.
        let layer = open_power_menu(&s, &qs);
        let output = s
            .ipc()
            .outputs()
            .into_iter()
            .find(|o| Some(&o.name) == layer.output.as_ref())
            .expect("the power menu is on no output");
        assert_eq!(focused_output(&s), output.name.as_str());
        assert_eq!(layer.geometry, output.logical, "{layer:?}");
        assert_eq!(layer.layer, "overlay", "{layer:?}");
        s.ctl().tap("Escape");
        wait_layer_gone(&s, "quickshell-power");
        assert_eq!(control_centre(&s)["power"], false);

        // Suspend acts at the first press.
        open_power_menu(&s, &qs);
        choose(&s, "suspend");
        s.ctl().tap("Return");
        wait_until("suspend in the dry-run file", PATIENCE, || (dry_run(&file) == "suspend\n").then_some(()));
        wait_layer_gone(&s, "quickshell-power");

        // Reboot asks for a second press.
        open_power_menu(&s, &qs);
        choose(&s, "reboot");
        s.ctl().tap("Return");
        wait_until("reboot armed", PATIENCE, || (control_centre(&s)["powerArmed"] == "reboot").then_some(()));
        assert_eq!(dry_run(&file), "suspend\n", "one press wrote something");
        s.ctl().tap("Return");
        wait_until("reboot in the dry-run file", PATIENCE, || {
            (dry_run(&file) == "suspend\nreboot\n").then_some(())
        });
        wait_layer_gone(&s, "quickshell-power");

        // Log out twice: Skarn's IPC exit, and Skarn ends with success.
        open_power_menu(&s, &qs);
        choose(&s, "logout");
        s.ctl().tap("Return");
        wait_until("log out armed", PATIENCE, || (control_centre(&s)["powerArmed"] == "logout").then_some(()));
        assert!(s.wait_skarn_exit(std::time::Duration::from_millis(500)).is_none(), "one press logged out");
        s.ctl().tap("Return");
        let status = s.wait_skarn_exit(PATIENCE).expect("Skarn did not exit");
        assert!(status.success(), "Skarn exited with {status}");
        assert_eq!(dry_run(&file), "suspend\nreboot\n");
        Ok(())
    }
}
