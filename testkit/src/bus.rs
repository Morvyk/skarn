//! Private `dbus-daemon`s: a session bus and a "system" bus of the test's own (01 §13.3, 04 D9).
//!
//! Each daemon gets a generated configuration with no service directories (unless the test
//! gives one), so nothing can be activated on it, and a cleared environment, so it inherits
//! nothing of the user's session. The system bus is the same daemon with `<type>system</type>`:
//! a test points `DBUS_SYSTEM_BUS_ADDRESS` at it, so a helper's logind and polkit calls reach
//! the fakes of this crate and never the machine's.
//!
//! [`refuse_real_system_bus`] is the guard every system-bus fake runs before it connects: an
//! address that leads to the machine's `/run/dbus/system_bus_socket` (or the default an unset
//! `DBUS_SYSTEM_BUS_ADDRESS` would mean) is refused, so a harness that forgot to set the address
//! fails loudly instead of registering a fake logind with the real bus.

use std::ffi::OsString;
use std::fmt;
use std::io::{BufRead, BufReader};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};

use crate::Skip;

/// The machine's system bus socket.
pub const REAL_SYSTEM_BUS: &str = "/run/dbus/system_bus_socket";

/// What libdbus and zbus connect to when `DBUS_SYSTEM_BUS_ADDRESS` is unset.
pub const DEFAULT_SYSTEM_BUS_ADDRESS: &str = "unix:path=/var/run/dbus/system_bus_socket";

/// Which bus a daemon plays.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BusKind {
    Session,
    System,
}

impl BusKind {
    /// The variable a client reads the bus's address from.
    pub fn variable(self) -> &'static str {
        match self {
            BusKind::Session => "DBUS_SESSION_BUS_ADDRESS",
            BusKind::System => "DBUS_SYSTEM_BUS_ADDRESS",
        }
    }

    fn config_type(self) -> &'static str {
        match self {
            BusKind::Session => "session",
            BusKind::System => "system",
        }
    }
}

/// How to start a [`PrivateBus`].
#[derive(Clone, Debug)]
pub struct BusOptions {
    pub kind: BusKind,
    /// The directory for its configuration and socket (a session's runtime directory); a new
    /// temporary one, removed with the bus, when `None`.
    pub dir: Option<PathBuf>,
    /// A directory of `.service` files it may activate (and no other); none when `None`.
    pub services: Option<PathBuf>,
    /// The daemon's whole environment; only `PATH` when `None`.
    pub env: Option<Vec<(OsString, OsString)>>,
}

impl BusOptions {
    pub fn new(kind: BusKind) -> BusOptions {
        BusOptions {
            kind,
            dir: None,
            services: None,
            env: None,
        }
    }
}

/// A private `dbus-daemon`, stopped when dropped.
pub struct PrivateBus {
    daemon: Child,
    address: String,
    kind: BusKind,
    _dir: Option<tempfile::TempDir>,
}

impl PrivateBus {
    /// A private session bus.
    pub fn session() -> Result<PrivateBus, Skip> {
        PrivateBus::start(BusOptions::new(BusKind::Session))
    }

    /// A private system bus, for the fakes of logind and polkit.
    pub fn system() -> Result<PrivateBus, Skip> {
        PrivateBus::start(BusOptions::new(BusKind::System))
    }

    /// Starts one. Skips when `dbus-daemon` is not installed.
    pub fn start(options: BusOptions) -> Result<PrivateBus, Skip> {
        let Some(program) = which("dbus-daemon") else {
            return Err(crate::skip("dbus-daemon not installed"));
        };
        let (temp, dir) = match &options.dir {
            Some(dir) => (None, dir.clone()),
            None => {
                let temp = short_tempdir("skarn-bus");
                let dir = temp.path().to_owned();
                (Some(temp), dir)
            }
        };
        let name = match options.kind {
            BusKind::Session => "bus",
            BusKind::System => "system-bus",
        };
        let config = dir.join(format!("{name}.conf"));
        std::fs::write(
            &config,
            config_text(options.kind, &dir.join(name), options.services.as_deref()),
        )
        .expect("cannot write the bus configuration");
        let mut command = Command::new(program);
        command
            .arg(format!("--config-file={}", config.display()))
            .args(["--nofork", "--nopidfile", "--nosyslog", "--print-address"])
            .env_clear()
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        match &options.env {
            Some(env) => {
                command.envs(env.iter().map(|(key, value)| (key, value)));
            }
            None => {
                if let Some(path) = std::env::var_os("PATH") {
                    command.env("PATH", path);
                }
            }
        }
        die_with_parent(&mut command);
        let mut daemon = command.spawn().expect("cannot start dbus-daemon");
        let mut address = String::new();
        BufReader::new(daemon.stdout.take().unwrap())
            .read_line(&mut address)
            .expect("dbus-daemon printed no address");
        let address = address.trim().to_owned();
        assert!(address.starts_with("unix:"), "dbus-daemon printed {address:?}");
        if options.kind == BusKind::System {
            // A generated path can never be the real socket; the check keeps it so.
            refuse_real_system_bus(Some(&address)).expect("a private system bus");
        }
        Ok(PrivateBus {
            daemon,
            address,
            kind: options.kind,
            _dir: temp,
        })
    }

    /// The address, for [`BusKind::variable`].
    pub fn address(&self) -> &str {
        &self.address
    }

    pub fn kind(&self) -> BusKind {
        self.kind
    }

    /// The daemon's process id.
    pub fn pid(&self) -> u32 {
        self.daemon.id()
    }

    /// Makes `command` a client of this bus: `DBUS_SESSION_BUS_ADDRESS` or
    /// `DBUS_SYSTEM_BUS_ADDRESS`.
    pub fn apply(&self, command: &mut Command) {
        command.env(self.kind.variable(), &self.address);
    }

    /// A new connection to the bus.
    pub async fn connect(&self) -> zbus::Connection {
        zbus::connection::Builder::address(self.address.as_str())
            .expect("a private bus address")
            .build()
            .await
            .expect("cannot connect to the private bus")
    }
}

impl Drop for PrivateBus {
    fn drop(&mut self) {
        let _ = self.daemon.kill();
        let _ = self.daemon.wait();
    }
}

/// A bus configuration listening on `socket`: every name ownable, every message allowed, nothing
/// activatable but the services in `services`.
fn config_text(kind: BusKind, socket: &Path, services: Option<&Path>) -> String {
    let servicedir = services
        .map(|services| format!("<servicedir>{}</servicedir>\n  ", services.display()))
        .unwrap_or_default();
    format!(
        r#"<!DOCTYPE busconfig PUBLIC "-//freedesktop//DTD D-Bus Bus Configuration 1.0//EN"
 "http://www.freedesktop.org/standards/dbus/1.0/busconfig.dtd">
<busconfig>
  <type>{}</type>
  <listen>unix:path={}</listen>
  <auth>EXTERNAL</auth>
  {servicedir}<policy context="default">
    <allow send_destination="*" eavesdrop="true"/>
    <allow eavesdrop="true"/>
    <allow own="*"/>
  </policy>
</busconfig>
"#,
        kind.config_type(),
        socket.display()
    )
}

/// The address a system-bus fake was about to use leads to the machine's system bus.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RealSystemBus(pub String);

impl fmt::Display for RealSystemBus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "refusing to use the real system bus ({:?} leads to {REAL_SYSTEM_BUS}); start a PrivateBus::system()",
            self.0
        )
    }
}

impl std::error::Error for RealSystemBus {}

/// Refuses an address that is, or would be, the machine's system bus: `address` itself, else
/// `DBUS_SYSTEM_BUS_ADDRESS`, else the default a client uses when that is unset. Every entry of
/// the address list counts, since a client tries them in order.
pub fn refuse_real_system_bus(address: Option<&str>) -> Result<(), RealSystemBus> {
    let from_env = std::env::var("DBUS_SYSTEM_BUS_ADDRESS").ok();
    check_system_bus(address, from_env.as_deref())
}

fn check_system_bus(address: Option<&str>, from_env: Option<&str>) -> Result<(), RealSystemBus> {
    let effective = address
        .filter(|address| !address.trim().is_empty())
        .or(from_env.filter(|address| !address.trim().is_empty()))
        .unwrap_or(DEFAULT_SYSTEM_BUS_ADDRESS);
    if effective.split(';').any(entry_is_real) {
        return Err(RealSystemBus(effective.to_owned()));
    }
    Ok(())
}

/// Whether one `transport:key=value,…` entry reaches the real socket.
fn entry_is_real(entry: &str) -> bool {
    let Some((transport, rest)) = entry.trim().split_once(':') else {
        return false;
    };
    if transport != "unix" {
        return false;
    }
    rest.split(',')
        .filter_map(|pair| pair.split_once('='))
        .filter(|(key, _)| *key == "path")
        .any(|(_, value)| is_real_socket(Path::new(&unescape(value))))
}

/// Whether `path` names the real socket: lexically (`/var/run` is `/run` here) or once every
/// symbolic link is resolved.
fn is_real_socket(path: &Path) -> bool {
    let lexical = path
        .strip_prefix("/var")
        .ok()
        .filter(|rest| rest.starts_with("run"))
        .map(|rest| Path::new("/").join(rest))
        .unwrap_or_else(|| path.to_owned());
    if lexical == Path::new(REAL_SYSTEM_BUS) {
        return true;
    }
    match (path.canonicalize(), Path::new(REAL_SYSTEM_BUS).canonicalize()) {
        (Ok(resolved), Ok(real)) => resolved == real,
        _ => false,
    }
}

/// A D-Bus address value with its `%xx` escapes decoded.
fn unescape(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        let escaped = (bytes[index] == b'%')
            .then(|| value.get(index + 1..index + 3))
            .flatten()
            .and_then(|hex| u8::from_str_radix(hex, 16).ok());
        if let Some(byte) = escaped {
            out.push(byte);
            index += 3;
            continue;
        }
        out.push(bytes[index]);
        index += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// The executable `name` on `PATH`.
pub(crate) fn which(name: &str) -> Option<PathBuf> {
    use std::os::unix::fs::PermissionsExt;
    std::env::split_paths(&std::env::var_os("PATH")?)
        .map(|dir| dir.join(name))
        .find(|candidate| {
            candidate
                .metadata()
                .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
        })
}

/// A temporary directory whose socket paths fit `sockaddr_un`'s 108 bytes: in `TMPDIR` when that
/// is short, else in `/tmp`.
pub(crate) fn short_tempdir(prefix: &str) -> tempfile::TempDir {
    let dir = tempfile::Builder::new()
        .prefix(prefix)
        .tempdir()
        .expect("a temporary directory");
    if dir.path().as_os_str().len() <= 60 {
        return dir;
    }
    tempfile::Builder::new()
        .prefix(prefix)
        .tempdir_in("/tmp")
        .expect("a temporary directory in /tmp")
}

/// Makes the child die with the thread that started it, should the test process crash before it
/// kills the daemon.
pub(crate) fn die_with_parent(command: &mut Command) {
    // SAFETY: prctl is async-signal-safe, as the child between fork and exec requires.
    unsafe {
        command.pre_exec(|| {
            rustix::process::set_parent_process_death_signal(Some(rustix::process::Signal::KILL)).map_err(Into::into)
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_configuration_names_its_type_and_no_service_directory() {
        let text = config_text(BusKind::System, Path::new("/tmp/x/system-bus"), None);
        assert!(text.contains("<type>system</type>"));
        assert!(text.contains("<listen>unix:path=/tmp/x/system-bus</listen>"));
        assert!(!text.contains("servicedir"));
        let text = config_text(
            BusKind::Session,
            Path::new("/tmp/x/bus"),
            Some(Path::new("/tmp/x/services")),
        );
        assert!(text.contains("<type>session</type>"));
        assert!(text.contains("<servicedir>/tmp/x/services</servicedir>"));
        assert!(!text.contains("standard_session_servicedirs"));
    }

    #[test]
    fn the_real_system_bus_is_refused_however_it_is_named() {
        for address in [
            "unix:path=/run/dbus/system_bus_socket",
            "unix:path=/var/run/dbus/system_bus_socket",
            "unix:guid=0123,path=/run/dbus/system_bus_socket",
            "unix:path=/tmp/private;unix:path=/run/dbus/system_bus_socket",
            "unix:path=%2frun%2fdbus%2fsystem_bus_socket",
        ] {
            assert!(check_system_bus(Some(address), None).is_err(), "{address}");
        }
    }

    #[test]
    fn an_unset_address_would_be_the_real_one() {
        assert!(check_system_bus(None, None).is_err());
        assert!(check_system_bus(Some(""), None).is_err());
        assert!(check_system_bus(None, Some("unix:path=/run/dbus/system_bus_socket")).is_err());
        assert!(check_system_bus(None, Some("unix:path=/tmp/skarn-bus/system-bus")).is_ok());
        // The address given wins over the variable.
        assert!(check_system_bus(Some("unix:path=/tmp/a"), Some("unix:path=/run/dbus/system_bus_socket")).is_ok());
    }

    #[test]
    fn private_and_abstract_addresses_pass() {
        for address in [
            "unix:path=/tmp/skarn-bus-1/system-bus,guid=00",
            "unix:abstract=/run/dbus/system_bus_socket",
            "tcp:host=127.0.0.1,port=1",
        ] {
            assert!(check_system_bus(Some(address), None).is_ok(), "{address}");
        }
    }

    #[test]
    fn a_system_bus_is_private() {
        let Ok(bus) = PrivateBus::system() else {
            return;
        };
        assert_eq!(bus.kind(), BusKind::System);
        assert!(refuse_real_system_bus(Some(bus.address())).is_ok());
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let connection = bus.connect().await;
            let dbus = zbus::fdo::DBusProxy::new(&connection).await.unwrap();
            let names = dbus.list_names().await.unwrap();
            // Nothing but the daemon and this connection.
            assert!(
                names
                    .iter()
                    .all(|name| name.as_str() == "org.freedesktop.DBus" || name.starts_with(':'))
            );
        });
    }
}
