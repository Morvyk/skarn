//! Skarn's out-of-process test kit (S2 contract A12): the private buses, the private PipeWire and
//! the fake desktop services that the panel helpers' crate tests and the headless end-to-end
//! harness share.
//!
//! * [`PrivateBus::session`] and [`PrivateBus::system`]: `dbus-daemon`s of the test's own, with no
//!   service directories unless the test gives one. A test that needs the system bus gets a
//!   second private daemon pointed at by `DBUS_SYSTEM_BUS_ADDRESS`, so no test can ever reach the
//!   real logind or polkitd.
//! * [`PrivatePipeWire`] and [`TestStream`]: a `pipewire` daemon without a session manager, with
//!   two null sinks, a virtual source and the `default` metadata, and a client that plays silence
//!   into a sink.
//! * The fakes: [`FakeLogind`] and [`FakePolkit`] (system bus), [`FakeAgentHelper`] (polkit's
//!   agent-helper socket), [`FakeSniItem`] (a tray item with its menu), [`FakeMpris`] (a media
//!   player) and [`NotifyClient`] (an application sending notifications), and [`FakeBluez`] (`org.bluez`,
//!   package BT.1; [`networkmanager`] is the place of NetworkManager's fake, package NET.1).
//!
//! Every fake runs its own zbus connection on a tokio runtime of its own, records what it
//! receives in order (as text that never contains a secret), and goes away with its bus names
//! when dropped. Their methods are blocking and may be called from any thread, a test's own
//! tokio runtime included.
//!
//! **Skips.** A missing `dbus-daemon` or `pipewire` makes the constructor print `SKIP: <tool> not
//! installed` and return [`Skip`]; `SKARN_E2E_STRICT=1` turns that into a failure, as in the
//! end-to-end suite.
//!
//! **Never the real system bus.** The system-bus fakes refuse to start on an address that leads
//! to `/run/dbus/system_bus_socket` ([`bus::refuse_real_system_bus`]), including the address an
//! unset `DBUS_SYSTEM_BUS_ADDRESS` would mean.

pub mod agent_helper;
pub mod bluez;
pub mod bus;
pub mod logind;
pub mod mpris;
pub mod networkmanager;
pub mod notify;
pub mod pipewire;
pub mod polkit;
mod service;
pub mod sni;
pub mod upower;

use std::fmt;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub use agent_helper::{FakeAgentHelper, HelperSession, HelperVerdict};
pub use bluez::{AdapterSpec, DeviceSpec, DeviceView, FakeBluez, PairScript};
pub use bus::{BusKind, BusOptions, PrivateBus, RealSystemBus, refuse_real_system_bus};
pub use logind::{FakeLogind, Inhibitor};
pub use mpris::{FakeMpris, MprisOptions};
pub use notify::NotifyClient;
pub use pipewire::{PrivatePipeWire, TestStream};
pub use polkit::{AgentRegistration, BeginHandle, FakePolkit, Identity, Outcome};
pub use sni::{FakeSniItem, SniIcon, SniOptions, SniRegistration};
pub use upower::{FakeUPower, UPowerDevice};

/// How long anything waits before the test fails.
pub const PATIENCE: Duration = Duration::from_secs(10);

/// The password the fakes accept (the agent helper's), never a real one.
pub const TEST_PASSWORD: &str = "skarn-test-password";

/// Why a test did not run: a tool it needs is missing. It was printed as `SKIP: …` already.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Skip(pub String);

impl fmt::Display for Skip {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// The variable that turns skips into failures (the end-to-end suite's).
pub const STRICT: &str = "SKARN_E2E_STRICT";

/// Skips with `reason`, printed as `SKIP: <reason>`, or fails under `SKARN_E2E_STRICT=1`.
pub fn skip(reason: impl Into<String>) -> Skip {
    let reason = reason.into();
    if std::env::var_os(STRICT).is_some_and(|value| value == "1") {
        panic!("SKIP: {reason} ({STRICT}=1 makes skips fail)");
    }
    println!("SKIP: {reason}");
    Skip(reason)
}

/// Waits until `check` gives something, polling with a growing pause, or panics after `timeout`
/// with `what`.
pub fn wait_until<T>(what: &str, timeout: Duration, mut check: impl FnMut() -> Option<T>) -> T {
    let deadline = Instant::now() + timeout;
    let mut pause = Duration::from_millis(2);
    loop {
        if let Some(value) = check() {
            return value;
        }
        if Instant::now() >= deadline {
            panic!("timed out after {timeout:?} waiting for {what}");
        }
        std::thread::sleep(pause);
        pause = (pause * 2).min(Duration::from_millis(50));
    }
}

/// What a fake received, in order, as text: a method's name and its arguments (`Suspend false`,
/// `Activate 10 20`), never a secret.
#[derive(Clone, Default, Debug)]
pub struct Calls(Arc<Mutex<Vec<String>>>);

impl Calls {
    /// Appends one record.
    pub fn push(&self, call: impl Into<String>) {
        self.0.lock().unwrap().push(call.into());
    }

    /// Everything so far.
    pub fn all(&self) -> Vec<String> {
        self.0.lock().unwrap().clone()
    }

    /// Waits for a record that starts with `prefix` and returns it.
    pub fn wait(&self, prefix: &str, timeout: Duration) -> String {
        let deadline = Instant::now() + timeout;
        loop {
            let all = self.all();
            if let Some(call) = all.iter().find(|call| call.starts_with(prefix)) {
                return call.clone();
            }
            if Instant::now() >= deadline {
                panic!("timed out after {timeout:?} waiting for a record {prefix:?}; have {all:?}");
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn calls_keep_their_order_and_wait_finds_a_prefix() {
        let calls = Calls::default();
        calls.push("Suspend false");
        calls.push("Reboot true");
        assert_eq!(calls.all(), ["Suspend false", "Reboot true"]);
        assert_eq!(calls.wait("Reboot", PATIENCE), "Reboot true");
    }

    #[test]
    #[should_panic(expected = "timed out")]
    fn wait_until_gives_up() {
        wait_until::<()>("nothing", Duration::from_millis(20), || None);
    }
}
