//! xdg-desktop-portal-skarn: the xdg-desktop-portal backend of the Skarn compositor.
//!
//! Skarn spawns the portal with a privileged Wayland connection in `WAYLAND_SOCKET` and restarts
//! it when it dies. The portal serves ScreenCast, Screenshot, GlobalShortcuts, FileChooser and
//! RemoteDesktop on the session bus as `org.freedesktop.impl.portal.desktop.skarn`.
//!
//! Two threads share the work. The D-Bus side ([`dbus`]) owns every D-Bus object on a tokio
//! current-thread runtime; the media thread owns the Wayland connection and PipeWire. They talk
//! over the channels of [`media::api`] and share nothing else.
//!
//! The entry point is `main.rs`; everything else lives in this library so that the tests in
//! `tests/` can run the D-Bus side against a private bus and a fake media thread.

pub mod capture;
pub mod cli;
pub mod dbus;
pub mod debug;
pub mod dismissals;
pub mod file_chooser;
pub mod logging;
pub mod media;
pub mod notify;
pub mod paths;
pub mod permissions;
pub mod pipewire;
pub mod remote_desktop;
pub mod routing;
pub mod runtime_state;
pub mod screencast;
pub mod screenshot;
pub mod session_env;
pub mod shortcuts;

use std::process::ExitCode;

/// How the portal exits. Skarn restarts it after anything but [`Exit::NoSessionBus`] and
/// [`Exit::NameTaken`], which a restart would not cure. A panic on the main thread exits with
/// Rust's 101.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Exit {
    /// 0: a normal shutdown: Skarn closed the Wayland connection, SIGTERM, SIGINT or SIGHUP
    /// arrived, or the bus name was lost.
    Normal = 0,
    /// 1: a fatal error: no `WAYLAND_SOCKET` (without `--dev`), a failed Wayland connection, a
    /// panic on the media thread, a bad command line, or the loss of the session bus while the
    /// portal runs (a restarted bus comes back).
    Fatal = 1,
    /// 2: there is no session bus at startup, or it refused the portal its name.
    NoSessionBus = 2,
    /// 3: the bus name still belongs to another live instance after the retries (another Skarn
    /// session of the same user).
    NameTaken = 3,
}

impl From<Exit> for ExitCode {
    fn from(exit: Exit) -> Self {
        ExitCode::from(exit as u8)
    }
}

/// Whether the switch `name` (e.g. `SKARN_PORTAL_LOG_STDERR=1`) is on: set to anything but an
/// empty string, `0`, `false` or `no`, as Skarn reads its own.
pub fn env_flag(name: &str) -> bool {
    std::env::var(name).is_ok_and(|value| flag_on(&value))
}

fn flag_on(value: &str) -> bool {
    !matches!(value.trim(), "" | "0" | "false" | "no")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exit_codes() {
        let codes = [Exit::Normal, Exit::Fatal, Exit::NoSessionBus, Exit::NameTaken].map(|exit| exit as u8);
        assert_eq!(codes, [0, 1, 2, 3]);
    }

    #[test]
    fn flags_read_like_skarns() {
        for on in ["1", "yes", "true", " 1 "] {
            assert!(flag_on(on), "{on:?}");
        }
        for off in ["", " ", "0", "false", "no"] {
            assert!(!flag_on(off), "{off:?}");
        }
    }
}
