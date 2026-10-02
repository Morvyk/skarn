//! `FakeBluez`: `org.bluez` on a private system bus (05 §5.3). **Package BT.1 fills this in**
//! (adapters, devices, discovery sessions counted per caller, the pairing scripts, `stop()` and
//! `start()`); NB.0 only fixes the name, the object roots and the guard every system-bus fake runs
//! before it connects, so that `testkit/src/lib.rs` is edited once.
//!
//! Like [`crate::FakeLogind`], the fake will refuse to start on the real system bus, record its
//! calls as text that never holds a PIN or a passkey, and release its name when dropped.

use crate::bus::{RealSystemBus, refuse_real_system_bus};

/// The bus name.
pub const NAME: &str = "org.bluez";
/// The ObjectManager's path: BlueZ serves it at the root.
pub const ROOT_PATH: &str = "/";
/// `AgentManager1`'s object.
pub const MANAGER_PATH: &str = "/org/bluez";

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
