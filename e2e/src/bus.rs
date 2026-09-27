//! The session's private D-Bus daemons: `dbus-daemon`s of its own with generated configurations,
//! so nothing the session starts talks to the user's buses (the pattern of
//! `portal/tests/common/mod.rs`).
//!
//! Every session has a private **session bus** with no service directory, so nothing can be
//! activated on it, unless the test asks for one ([`crate::SessionBuilder::bus_services_dir`], for
//! PN-39's activation canary). A panel session also has a private **system bus** (04 D9), where the
//! fake logind and polkit live; other sessions keep a system bus address that leads nowhere
//! ([`crate::dirs::PrivateDirs::no_system_bus`]). The daemons are `skarn-testkit`'s (contract
//! A12), started in the session's runtime directory with the session's environment: the session
//! bus listens at `run/bus`, the system bus at `run/system-bus`.

use std::path::Path;

pub use skarn_testkit::{BusKind, PrivateBus};

use crate::Skip;
use crate::dirs::Env;

/// Starts a `kind` bus listening in `dir` (the session's runtime directory), with `env` as its
/// whole environment and, when given, `services` as its one service directory. Skips when
/// `dbus-daemon` is not installed.
pub fn start(kind: BusKind, dir: &Path, env: &Env, services: Option<&Path>) -> Result<PrivateBus, Skip> {
    let mut options = skarn_testkit::BusOptions::new(kind);
    options.dir = Some(dir.to_owned());
    options.services = services.map(Path::to_owned);
    options.env = Some(env.iter().map(|(name, value)| (name.clone(), value.clone())).collect());
    // The kit printed the skip (or panicked under SKARN_E2E_STRICT=1) already.
    PrivateBus::start(options).map_err(|skarn_testkit::Skip(reason)| Skip(reason))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsString;

    /// Runs `future` on a runtime of its own.
    fn block_on<T>(future: impl Future<Output = T>) -> T {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(future)
    }

    /// The names `bus` could activate.
    fn activatable(bus: &PrivateBus) -> Vec<String> {
        block_on(async {
            let connection = zbus::connection::Builder::address(bus.address())
                .unwrap()
                .build()
                .await
                .unwrap();
            let dbus = zbus::fdo::DBusProxy::new(&connection).await.unwrap();
            let names = dbus.list_activatable_names().await.unwrap();
            names.into_iter().map(|name| name.to_string()).collect()
        })
    }

    fn env() -> Env {
        std::env::var_os("PATH")
            .map(|path| (OsString::from("PATH"), path))
            .into_iter()
            .collect()
    }

    /// Nothing is activatable on a session's bus, unless the test gave it a service directory
    /// (`bus_services_dir`): then what that directory holds, and only that.
    #[test]
    fn only_a_given_service_directory_is_activatable() {
        let dir = tempfile::Builder::new()
            .prefix("skarn-e2e-bus")
            .tempdir_in("/tmp")
            .unwrap();
        let Ok(plain) = start(BusKind::Session, dir.path(), &env(), None) else {
            return;
        };
        let names = activatable(&plain);
        assert!(!names.iter().any(|name| name.starts_with("org.skarn")), "{names:?}");
        drop(plain);

        let services = dir.path().join("services");
        std::fs::create_dir_all(&services).unwrap();
        std::fs::write(
            services.join("org.skarn.Canary.service"),
            "[D-BUS Service]\nName=org.skarn.Canary\nExec=/bin/true\n",
        )
        .unwrap();
        let bus = start(BusKind::Session, dir.path(), &env(), Some(&services)).unwrap();
        assert!(activatable(&bus).iter().any(|name| name == "org.skarn.Canary"));
        assert!(bus.address().contains(&*dir.path().join("bus").to_string_lossy()));
    }

    /// A panel session's system bus is a second private daemon beside the session bus, in the same
    /// directory, and never the machine's.
    #[test]
    fn the_system_bus_is_a_second_private_daemon() {
        let dir = tempfile::Builder::new()
            .prefix("skarn-e2e-bus")
            .tempdir_in("/tmp")
            .unwrap();
        let Ok(session) = start(BusKind::Session, dir.path(), &env(), None) else {
            return;
        };
        let system = start(BusKind::System, dir.path(), &env(), None).unwrap();
        assert_eq!(system.kind(), BusKind::System);
        assert_ne!(session.address(), system.address());
        assert_ne!(session.pid(), system.pid());
        assert!(
            system
                .address()
                .contains(&*dir.path().join("system-bus").to_string_lossy())
        );
        assert!(skarn_testkit::refuse_real_system_bus(Some(system.address())).is_ok());
    }
}
