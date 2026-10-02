//! `FakeNetworkManager`: `org.freedesktop.NetworkManager` on a private system bus (05 §5.3).
//! **Package NET.1 fills this in** (devices, access points, profiles, the scripted activation state
//! machine, the secret agent callbacks, `stop()` and `start()`); NB.0 only fixes the name, the
//! object roots and the guard every system-bus fake runs before it connects, so that
//! `testkit/src/lib.rs` is edited once.
//!
//! Like [`crate::FakeLogind`], the fake will refuse to start on the real system bus, record its
//! calls as text that never holds a password, and release its name when dropped.
//!
//! **Open spike (05 §6, risk 1): does `Settings.Connection.Update` drop stored secrets?** The
//! fake must be able to model both answers (a switch that keeps system-owned secrets across an
//! `Update` that omits them, and one that drops them), and NET.1 must run the helper's
//! `NetSetAutoconnect` against each: the first shows the plain path works, the second documents
//! the fallback (`Update2`, or merging a `GetSecrets` of the wireless-security setting). Real
//! NetworkManager settles which one is true: row NB7 of `docs/NETBT-TTY-CHECKLIST.md`.

use crate::bus::{RealSystemBus, refuse_real_system_bus};

/// The bus name.
pub const NAME: &str = "org.freedesktop.NetworkManager";
/// The Manager's object.
pub const MANAGER_PATH: &str = "/org/freedesktop/NetworkManager";
/// The ObjectManager's path: NetworkManager serves it one level above the Manager.
pub const ROOT_PATH: &str = "/org/freedesktop";

/// The guard of every constructor of the fake: `Err` for an address that is, or would be, the
/// machine's system bus (05 §5.3, "never the real system bus").
pub fn guard(address: &str) -> Result<(), RealSystemBus> {
    refuse_real_system_bus(Some(address))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_real_system_bus_is_refused() {
        assert!(guard("unix:path=/run/dbus/system_bus_socket").is_err());
        assert!(guard("unix:path=/var/run/dbus/system_bus_socket").is_err());
        assert!(guard("unix:path=/tmp/private-bus/socket").is_ok());
    }
}
