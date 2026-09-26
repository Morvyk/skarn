//! The session's private D-Bus: a `dbus-daemon` of its own with a generated configuration and no
//! service directories, so nothing can be activated on it and nothing the session starts talks
//! to the user's bus (the pattern of `portal/tests/common/mod.rs`).

use std::io::{BufRead, BufReader};
use std::path::Path;
use std::process::{Child, Command, Stdio};

use crate::Skip;
use crate::dirs::Env;

/// A private `dbus-daemon`, stopped when dropped.
pub struct PrivateBus {
    daemon: Child,
    address: String,
}

impl PrivateBus {
    /// Starts one listening in `dir` (the session's runtime directory), with `env` as its whole
    /// environment. Skips when `dbus-daemon` is not installed.
    pub fn start(dir: &Path, env: &Env) -> Result<PrivateBus, Skip> {
        let daemon_path = crate::tools::require_tool("dbus-daemon")?;
        let config = dir.join("bus.conf");
        std::fs::write(&config, config_text(&dir.join("bus"))).expect("cannot write the bus configuration");
        let mut daemon = Command::new(daemon_path)
            .arg(format!("--config-file={}", config.display()))
            .args(["--nofork", "--nopidfile", "--nosyslog", "--print-address"])
            .env_clear()
            .envs(env)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("cannot start dbus-daemon");
        let mut address = String::new();
        BufReader::new(daemon.stdout.take().unwrap())
            .read_line(&mut address)
            .expect("dbus-daemon printed no address");
        let address = address.trim().to_owned();
        assert!(address.starts_with("unix:"), "dbus-daemon printed {address:?}");
        Ok(PrivateBus { daemon, address })
    }

    /// The address, for `DBUS_SESSION_BUS_ADDRESS`.
    pub fn address(&self) -> &str {
        &self.address
    }

    /// The daemon's process id.
    pub fn pid(&self) -> u32 {
        self.daemon.id()
    }
}

impl Drop for PrivateBus {
    fn drop(&mut self) {
        let _ = self.daemon.kill();
        let _ = self.daemon.wait();
    }
}

/// A session bus configuration that listens on `socket` and has no service directories: every
/// name is ownable, nothing is activatable.
fn config_text(socket: &Path) -> String {
    format!(
        r#"<!DOCTYPE busconfig PUBLIC "-//freedesktop//DTD D-Bus Bus Configuration 1.0//EN"
 "http://www.freedesktop.org/standards/dbus/1.0/busconfig.dtd">
<busconfig>
  <type>session</type>
  <listen>unix:path={}</listen>
  <auth>EXTERNAL</auth>
  <policy context="default">
    <allow send_destination="*" eavesdrop="true"/>
    <allow eavesdrop="true"/>
    <allow own="*"/>
  </policy>
</busconfig>
"#,
        socket.display()
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_configuration_has_no_service_directories() {
        let text = config_text(Path::new("/tmp/x/run/bus"));
        assert!(text.contains("<listen>unix:path=/tmp/x/run/bus</listen>"));
        assert!(!text.contains("servicedir"));
        assert!(!text.contains("standard_session_servicedirs"));
    }
}
