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
