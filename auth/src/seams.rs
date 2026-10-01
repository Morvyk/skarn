//! The test seams (04 D8, contract §1.7), compiled in only with the cargo feature `test-seams`.
//!
//! An installed skarn-auth takes where a password goes from nowhere but its own code: polkit's
//! agent-helper socket and binary are fixed paths. A build for the end-to-end suite (`make
//! e2e-build`) may point both at fakes through `SKARN_AUTH_POLKIT_SOCKET` and
//! `SKARN_AUTH_POLKIT_HELPER`; without the feature the variables are ignored, and `make install`
//! refuses a binary whose `--build-info` says `test-seams=yes`. The lock screen's PAM stack has no
//! seam: tests use `[lock] pam_config_dir`, a real config key.

use std::ffi::OsString;
use std::path::PathBuf;

/// Whether this build has the seams.
pub const ENABLED: bool = cfg!(feature = "test-seams");

/// The variable naming a fake agent-helper socket.
pub const POLKIT_SOCKET_ENV: &str = "SKARN_AUTH_POLKIT_SOCKET";

/// The variable naming a fake agent-helper binary.
pub const POLKIT_HELPER_ENV: &str = "SKARN_AUTH_POLKIT_HELPER";

/// polkit's socket-activated agent helper (polkit ≥ 126).
pub const POLKIT_SOCKET: &str = "/run/polkit/agent-helper.socket";

/// polkit's agent helper binary, for the spawn mode.
pub const POLKIT_HELPER: &str = "/usr/lib/polkit-1/polkit-agent-helper-1";

/// The agent-helper socket to connect to.
pub fn polkit_socket() -> PathBuf {
    polkit_socket_from(|name| std::env::var_os(name))
}

/// The agent-helper binary to run.
pub fn polkit_helper() -> PathBuf {
    polkit_helper_from(|name| std::env::var_os(name))
}

/// [`polkit_socket`] with the environment given.
pub fn polkit_socket_from(env: impl Fn(&str) -> Option<OsString>) -> PathBuf {
    seam(&env, POLKIT_SOCKET_ENV).unwrap_or_else(|| POLKIT_SOCKET.into())
}

/// [`polkit_helper`] with the environment given.
pub fn polkit_helper_from(env: impl Fn(&str) -> Option<OsString>) -> PathBuf {
    seam(&env, POLKIT_HELPER_ENV).unwrap_or_else(|| POLKIT_HELPER.into())
}

/// The value of the seam `name`: always `None` without the feature.
fn seam(env: &impl Fn(&str) -> Option<OsString>, name: &str) -> Option<PathBuf> {
    if !ENABLED {
        return None;
    }
    env(name).filter(|value| !value.is_empty()).map(PathBuf::from)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(name: &str) -> Option<OsString> {
        match name {
            POLKIT_SOCKET_ENV => Some("/tmp/fake.socket".into()),
            POLKIT_HELPER_ENV => Some("/tmp/fake-helper".into()),
            _ => None,
        }
    }

    /// Contract §2 AUTH.1: without `test-seams` the variables are ignored.
    #[cfg(not(feature = "test-seams"))]
    #[test]
    fn without_the_feature_the_variables_are_ignored() {
        const { assert!(!ENABLED) };
        assert_eq!(polkit_socket_from(env), PathBuf::from(POLKIT_SOCKET));
        assert_eq!(polkit_helper_from(env), PathBuf::from(POLKIT_HELPER));
        assert!(
            crate::build_info().ends_with(" test-seams=no"),
            "{}",
            crate::build_info()
        );
    }

    #[cfg(feature = "test-seams")]
    #[test]
    fn with_the_feature_the_variables_name_the_fakes() {
        const { assert!(ENABLED) };
        assert_eq!(polkit_socket_from(env), PathBuf::from("/tmp/fake.socket"));
        assert_eq!(polkit_helper_from(env), PathBuf::from("/tmp/fake-helper"));
        assert!(
            crate::build_info().ends_with(" test-seams=yes"),
            "{}",
            crate::build_info()
        );
    }

    #[test]
    fn unset_or_empty_means_the_real_paths() {
        assert_eq!(polkit_socket_from(|_| None), PathBuf::from(POLKIT_SOCKET));
        assert_eq!(
            polkit_helper_from(|_| Some(OsString::new())),
            PathBuf::from(POLKIT_HELPER)
        );
    }
}
