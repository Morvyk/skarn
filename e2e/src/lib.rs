//! Skarn's headless end-to-end harness (04 §4.5): each test starts the real `skarn --headless`
//! in private directories with a private D-Bus, drives it through the test control socket (the
//! keyboard, the mouse, readbacks) and the IPC, runs real clients on it and checks what they and
//! the screen show.
//!
//! ```no_run
//! use skarn_e2e::*;
//!
//! // In e2e/tests/<area>.rs:
//! scenario! {
//!     /// What the scenario shows.
//!     fn a_window_shows_its_colour() -> Result<(), Skip> {
//!         gate()?;
//!         let s = SessionBuilder::new().start()?;
//!         let _red = s.solid_window("red", [255, 0, 0]);
//!         let window = s.wait_window(|w| w.app_id == "red");
//!         s.park_pointer();
//!         s.wait_idle();
//!         let (x, y) = (window.geometry.x + 10, window.geometry.y + 10);
//!         let image = s.readback("HEADLESS-1", Some(LogicalRect::new(x, y, 20, 20)));
//!         assert!(image.all_near(Rgb(255, 0, 0), 1), "{}", image.describe());
//!         Ok(())
//!     }
//! }
//! # fn main() {}
//! ```
//!
//! **Scenarios are written with [`scenario!`]**, not as `#[test] fn … -> Result<(), Skip>`: a
//! test that returns `Err` fails, whatever the error, so a skip (`gate()?`, a missing tool in
//! `start()?`) would fail every test it touched. The macro makes a `#[test]` of the function
//! and turns its `Err(Skip)` into a pass, keeping `?` for skips inside it.
//!
//! **The gate (contract A32).** The suite runs only when asked: every scenario begins with
//! [`gate`], which skips unless `SKARN_E2E=1`, so `cargo test --workspace` compiles the harness
//! and runs its unit tests but starts nothing. `make e2e` builds Skarn and the portal first and
//! sets the variable.
//!
//! **Isolation (04 TD9).** Nothing a session starts can reach the session the tests run from:
//! every process gets a cleared environment with an allowlist ([`dirs`]), private XDG
//! directories, a private `dbus-daemon` without service directories ([`bus`]) and a system bus
//! address that leads nowhere. `DISPLAY`, `WAYLAND_DISPLAY`, the compositors' sockets and the
//! user's bus are never passed on.
//!
//! **Skips (04 TD10).** A missing tool makes a test print `SKIP: <tool> not installed` and pass;
//! `SKARN_E2E_STRICT=1` turns every skip into a failure ([`tools`]).
//!
//! **Panel sessions (S2).** [`SessionBuilder::panel`] adds Skarn's panel with both helpers, a
//! private system bus with the fakes of logind and polkit, and the helpers' test seams
//! ([`session`]'s docs); the private buses, PipeWire and fakes are `skarn-testkit`'s (S2 contract
//! A12). Panel scenarios live in `e2e/tests/panel.rs` and find the panel's places by their
//! anchors (`panel-layout`), never by pixel positions.
//!
//! The environment variables: `SKARN_E2E` (the gate), `SKARN_E2E_SKARN`, `SKARN_E2E_PORTAL`,
//! `SKARN_E2E_PANEL_HELPER`, `SKARN_E2E_AUTH` (binaries; the last one built with its test
//! seams), `SKARN_E2E_QS_CONFIG` (the port under test, default
//! `~/.config/quickshell/skarn`), `SKARN_E2E_RENDER_NODE`, `SKARN_E2E_STRICT`, `SKARN_E2E_KEEP`
//! (keep every session's directory), `SKARN_E2E_QT_SOFTWARE` (Qt's software renderer for `qs`)
//! and `SKARN_E2E_VALIDATION` (Skarn under the Vulkan validation layer, 00 §1.7).

pub mod bus;
pub mod dirs;
pub mod image;
pub mod ipc;
pub mod probes;
pub mod quickshell;
pub mod services;
pub mod session;
pub mod testctl;
pub mod tools;
pub mod wl;

use std::fmt;
use std::time::Duration;

pub use image::{Image, Rgb};
pub use ipc::Ipc;
pub use serde_json::Value;
pub use session::{Client, HelperKind, Session, SessionBuilder};
pub use skarn_ipc::model::{Layer, Output, Window};
pub use testctl::{LogicalRect, TestCtl, WallClockSet};

/// How long a test waits for anything before it fails.
pub const PATIENCE: Duration = Duration::from_secs(10);

/// Why a scenario did not run: the gate is closed or something it needs is missing. A scenario
/// returns it with `?` and passes ([`scenario!`]); under `SKARN_E2E_STRICT=1` a missing tool
/// panics instead ([`tools::skip`]), so the skip never gets this far.
#[derive(Debug)]
pub struct Skip(pub String);

impl fmt::Display for Skip {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Declares scenarios: each `fn name() -> Result<(), Skip> { … }` (with its doc comments and
/// attributes) becomes a `#[test]` that passes when the body returns `Err(Skip)`, after the skip
/// said why (`gated: …`, `SKIP: …`). See the crate's docs.
#[macro_export]
macro_rules! scenario {
    ($(#[$meta:meta])* fn $name:ident() -> $ret:ty $body:block $($rest:tt)*) => {
        $(#[$meta])*
        #[test]
        fn $name() {
            fn scenario() -> $ret $body
            $crate::finish(scenario());
        }
        $crate::scenario! { $($rest)* }
    };
    () => {};
}

/// The end of a scenario: a skip passes (it printed its reason already), anything else was
/// asserted by the body.
pub fn finish(result: Result<(), Skip>) {
    if let Err(Skip(reason)) = result {
        // `gate` and `tools::skip` printed it; this line names the test's outcome.
        println!("skipped: {reason}");
    }
}

/// The variable that opens the gate.
pub const GATE: &str = "SKARN_E2E";

/// The gate of contract A32: `Ok` when `SKARN_E2E=1`, else a quiet skip (the scenario passes).
/// Every scenario of `e2e/tests/` begins with `gate()?`.
pub fn gate() -> Result<(), Skip> {
    if gate_open(std::env::var_os(GATE).as_deref()) {
        Ok(())
    } else {
        println!("gated: {GATE}=1 runs it");
        Err(Skip("gated".into()))
    }
}

/// Whether the gate's variable has the value that opens it.
pub(crate) fn gate_open(value: Option<&std::ffi::OsStr>) -> bool {
    value.is_some_and(|value| value == "1")
}

/// Waits until `check` gives something, polling every few milliseconds, or panics after
/// `timeout` with `what`. For state the harness can only poll (files, `/proc`); IPC events and
/// the test socket's `wait-idle` are better when they exist.
pub fn wait_until<T>(what: &str, timeout: Duration, mut check: impl FnMut() -> Option<T>) -> T {
    let deadline = std::time::Instant::now() + timeout;
    let mut pause = Duration::from_millis(2);
    loop {
        if let Some(value) = check() {
            return value;
        }
        if std::time::Instant::now() >= deadline {
            panic!("timed out after {timeout:?} waiting for {what}");
        }
        std::thread::sleep(pause);
        pause = (pause * 2).min(Duration::from_millis(50));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsStr;

    #[test]
    fn only_one_opens_the_gate() {
        assert!(gate_open(Some(OsStr::new("1"))));
        for closed in [
            None,
            Some(OsStr::new("")),
            Some(OsStr::new("0")),
            Some(OsStr::new("yes")),
        ] {
            assert!(!gate_open(closed), "{closed:?}");
        }
    }

    crate::scenario! {
        /// A skip passes.
        fn a_skipped_scenario_passes() -> Result<(), Skip> {
            Err(Skip("nothing to do".into()))?;
            unreachable!()
        }

        fn a_scenario_that_runs_passes() -> Result<(), Skip> {
            Ok(())
        }
    }

    crate::scenario! {
        #[should_panic(expected = "real failure")]
        fn a_failing_scenario_fails() -> Result<(), Skip> {
            panic!("real failure");
        }
    }

    #[test]
    fn wait_until_returns_what_the_check_found() {
        let mut calls = 0;
        let found = wait_until("the third call", PATIENCE, || {
            calls += 1;
            (calls == 3).then_some(calls)
        });
        assert_eq!(found, 3);
    }

    #[test]
    #[should_panic(expected = "timed out")]
    fn wait_until_gives_up() {
        wait_until::<()>("nothing", Duration::from_millis(20), || None);
    }
}
