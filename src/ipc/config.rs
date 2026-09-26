//! `[ipc]` (02 §18.1): whether the socket is served, which classes programs of the user may use
//! through it, which sandboxed applications may read, and how loudly it is audited.
//!
//! The table is [`crate::config::Config::ipc`]. Every key applies on reload: `enable` opens or
//! closes the socket, `allow` and `sandboxed_read` take effect for the next request of every
//! connection (a connection's classes are worked out from them at each request, never stored),
//! `audit` for the next audit line.

use serde::{Deserialize, Serialize};
use skarn_ipc::{Class, ClassSet};

/// `[ipc]`.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct IpcConfig {
    /// Serve the socket.
    pub enable: bool,
    /// The classes unsandboxed programs of the user may use (02 §12.3). Default: all nine
    /// (RQ-IPC-14).
    pub allow: ClassSet,
    /// Flatpak and Snap application ids that may use the `read` class (if `allow` has it);
    /// every other sandboxed peer is refused.
    pub sandboxed_read: Vec<String>,
    /// Audit lines (connections, privileged actions) at info level; `false`: debug.
    pub audit: bool,
}

impl Default for IpcConfig {
    fn default() -> Self {
        IpcConfig {
            enable: true,
            allow: ClassSet::ALL,
            sandboxed_read: Vec::new(),
            audit: true,
        }
    }
}

impl IpcConfig {
    /// What a peer admitted as a sandboxed application may use: `read`, if `allow` has it.
    pub fn sandboxed_classes(&self) -> ClassSet {
        let mut classes = ClassSet::NONE;
        if self.allow.contains(Class::Read) {
            classes.insert(Class::Read);
        }
        classes
    }

    /// Whether the sandboxed application `app_id` may be admitted (for `read` only).
    pub fn admits_sandboxed(&self, app_id: Option<&str>) -> bool {
        app_id.is_some_and(|app_id| self.sandboxed_read.iter().any(|allowed| allowed == app_id))
    }

    /// One line for `skarn --check-config`.
    pub fn describe(&self) -> String {
        let allow: Vec<&str> = self.allow.iter().map(Class::as_str).collect();
        format!(
            "enable={} allow=[{}] sandboxed_read=[{}] audit={}",
            self.enable,
            allow.join(", "),
            self.sandboxed_read.join(", "),
            self.audit
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::parse;

    #[test]
    fn defaults_serve_every_class_to_the_user_and_nothing_to_sandboxes() {
        let default = IpcConfig::default();
        assert_eq!(parse("").unwrap().ipc, default);
        assert_eq!(parse("[ipc]\n").unwrap().ipc, default);
        assert!(default.enable && default.audit);
        assert_eq!(default.allow, ClassSet::ALL, "RQ-IPC-14: all nine classes");
        assert!(!default.admits_sandboxed(Some("org.example.App")));
        assert!(!default.admits_sandboxed(None));
    }

    #[test]
    fn keys_parse_and_bad_values_name_their_position() {
        let config = parse(
            "[ipc]\nenable = false\nallow = [\"read\", \"window\", \"cursor\"]\n\
             sandboxed_read = [\"org.example.Shell\"]\naudit = false\n",
        )
        .unwrap()
        .ipc;
        assert!(!config.enable && !config.audit);
        assert_eq!(
            config.allow,
            [Class::Read, Class::Window, Class::Cursor].into_iter().collect()
        );
        assert!(config.admits_sandboxed(Some("org.example.Shell")));
        assert!(!config.admits_sandboxed(Some("org.example.Other")));
        assert_eq!(config.sandboxed_classes(), Class::Read.into());
        assert_eq!(
            config.describe(),
            "enable=false allow=[read, cursor, window] sandboxed_read=[org.example.Shell] audit=false"
        );

        let without_read = parse("[ipc]\nallow = [\"window\"]\n").unwrap().ipc;
        assert!(without_read.sandboxed_classes().is_empty());

        let err = parse("[ipc]\nallow = [\"read\", \"root\"]\n").unwrap_err();
        assert!(err.starts_with("line 2, column"), "{err}");
        let err = parse("[ipc]\nenabled = true\n").unwrap_err();
        assert!(err.starts_with("line 2, column 1"), "{err}");
    }
}
