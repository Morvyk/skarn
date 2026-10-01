//! Hardening (01 §8.4, contract A27): what keeps the passwords skarn-auth handles away from
//! everyone else.
//!
//! * **Not dumpable** (`PR_SET_DUMPABLE 0`): other processes of the user cannot ptrace it or read
//!   its memory through `/proc`, and it writes no core dump; `RLIMIT_CORE 0` as well, for a
//!   kernel that pipes cores elsewhere.
//! * **A reduced environment**: `PATH`, `LANG`, `LC_*`, `DBUS_SYSTEM_BUS_ADDRESS`, `XDG_*` and
//!   `SKARN_*` only, so the setuid `unix_chkpwd` and the PAM modules see nothing else of the
//!   session (no `LD_*` either: a same-uid parent could otherwise load code into PAM).
//! * **No `mlockall`**: with `MCL_FUTURE` it counts every later mapping against an
//!   `RLIMIT_MEMLOCK` of a few MiB, and threads, allocations and PAM's `dlopen` start failing.
//!   Only the pages that hold secrets are locked (`SecretPage`).
//! * **No `no_new_privs` and no Landlock**: `pam_unix` checks the password through the setuid
//!   `unix_chkpwd`, and polkit's agent helper may be setuid (01 §8.4).

use tracing::{debug, warn};

/// What [`harden`] did, logged once logging exists.
#[derive(Debug, Default)]
pub struct Hardening {
    /// Steps that failed, with why.
    pub failures: Vec<String>,
    /// Variables removed from the environment (names only).
    pub removed: Vec<String>,
}

impl Hardening {
    pub fn log(&self) {
        for failure in &self.failures {
            warn!("hardening: {failure}");
        }
        if !self.removed.is_empty() {
            debug!("environment reduced by {} variables", self.removed.len());
        }
    }
}

/// Whether a variable of this name stays in skarn-auth's environment.
pub fn keeps(name: &str) -> bool {
    matches!(name, "PATH" | "LANG" | "DBUS_SYSTEM_BUS_ADDRESS")
        || name.starts_with("LC_")
        || name.starts_with("XDG_")
        || name.starts_with("SKARN_")
}

/// Applies the hardening. Must run while the process has one thread: it changes the environment.
pub fn harden() -> Hardening {
    let mut done = Hardening::default();
    if let Err(err) = rustix::process::set_dumpable_behavior(rustix::process::DumpableBehavior::NotDumpable) {
        done.failures
            .push(format!("cannot make the process non-dumpable: {err}"));
    }
    let none = rustix::process::Rlimit {
        current: Some(0),
        maximum: Some(0),
    };
    if let Err(err) = rustix::process::setrlimit(rustix::process::Resource::Core, none) {
        done.failures.push(format!("cannot turn core dumps off: {err}"));
    }
    for (name, _) in std::env::vars_os() {
        if !name.to_str().is_some_and(keeps) {
            done.removed.push(name.to_string_lossy().into_owned());
            // SAFETY: no other thread exists yet (the caller's contract), so nothing reads the
            // environment concurrently.
            unsafe { std::env::remove_var(&name) };
        }
    }
    done
}

#[cfg(test)]
mod tests {
    use super::keeps;

    #[test]
    fn the_environment_keeps_only_what_pam_and_the_buses_need() {
        for kept in [
            "PATH",
            "LANG",
            "LC_ALL",
            "LC_MESSAGES",
            "DBUS_SYSTEM_BUS_ADDRESS",
            "XDG_RUNTIME_DIR",
            "SKARN_HELPER_FD",
            "SKARN_PID",
            "SKARN_AUTH_LOG",
        ] {
            assert!(keeps(kept), "{kept}");
        }
        for dropped in [
            "HOME",
            "USER",
            "LD_PRELOAD",
            "LD_LIBRARY_PATH",
            "DBUS_SESSION_BUS_ADDRESS",
            "WAYLAND_DISPLAY",
            "DISPLAY",
            "SHELL",
            "RUST_LOG",
            "PATHS",
            "LANGUAGE",
            "path",
        ] {
            assert!(!keeps(dropped), "{dropped}");
        }
    }
}
