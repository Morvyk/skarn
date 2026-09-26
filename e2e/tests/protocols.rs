//! The window-management protocols end to end (04 §4.7, "Protocols"): PR-1 and PR-3 are
//! S1.QS.6's, PR-2, PR-6, PR-7 and PR-9 S1.TEST.8's, PR-4 S1.WM.13's, PR-5 S1.WM.15's, PR-8
//! S1.WM.9's (contract A32). Each owner appends its scenarios here.
//!
//! Scenarios are written with `skarn_e2e::scenario!` and begin with `gate()?` (contract A32).
//! The protocol clients are `e2e-probe`'s subcommands (`skarn_e2e::probes`): `wlr-toplevels`,
//! `ext-workspaces`, `lock`, `idle`, `export-frame`.

use serde_json::json;
use skarn_e2e::*;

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
