//! The Network button's and popup's words (05 §2.8). Our own wording: nothing here is KDE's.
//! NB.0 holds the placeholder states and the button's tooltip; NET.2 appends the rows' words.

use skarn_panel_proto::{common::Unavailable, panel::ServiceState};

/// The tooltip's first line.
pub const TOOLTIP: &str = "Network";
/// The last tooltip line while the radio can be switched with the middle button.
pub const TOOLTIP_HINT: &str = "Middle-click: turn Wi-Fi off/on";
/// What the tooltip says when nothing is known.
pub const TOOLTIP_UNAVAILABLE: &str = "Network unavailable";

/// The command the "not installed" and "not running" cards offer to copy.
pub const ENABLE_COMMAND: &str = "systemctl enable --now NetworkManager";
/// The button that copies it.
pub const COPY_COMMAND: &str = "Copy command";

/// What a placeholder card says: the headline, the paragraph and whether it offers the command.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Message {
    pub headline: String,
    pub line: String,
    /// The card offers [`ENABLE_COMMAND`] as a button.
    pub copy: bool,
}

fn message(headline: &str, line: &str, copy: bool) -> Message {
    Message {
        headline: headline.to_owned(),
        line: line.to_owned(),
        copy,
    }
}

/// The message for a service that is not ready, `None` for one that is (05 §2.8.2's table).
/// `state` is what the helper last reported for the Network service, `None` before it reported.
pub fn unavailable(state: Option<&ServiceState>) -> Option<Message> {
    Some(match state {
        None | Some(ServiceState::Starting) => message(
            "Looking for the network service",
            "The panel helper has not reported yet.",
            false,
        ),
        Some(ServiceState::Ready) => return None,
        Some(ServiceState::Disabled) => message(
            "The network panel is switched off",
            "Set enable = true in [panel.network] to use it.",
            false,
        ),
        Some(ServiceState::Taken { .. }) => message(
            "Network is handled by another program",
            "Another program owns what the panel needs.",
            false,
        ),
        Some(ServiceState::Unavailable { reason, detail }) => match reason {
            Unavailable::NotInstalled => message(
                "NetworkManager is not installed",
                &format!("Install NetworkManager and enable it: {ENABLE_COMMAND}"),
                true,
            ),
            Unavailable::NotRunning => message(
                "NetworkManager is not running",
                &format!("Start it with {ENABLE_COMMAND}."),
                true,
            ),
            Unavailable::NoSystemBus => message("No system D-Bus", "The panel cannot reach the system bus.", false),
            _ => message(
                "Network is unavailable",
                if detail.is_empty() {
                    "The network service did not start."
                } else {
                    detail
                },
                false,
            ),
        },
    })
}

/// The card of a service that is ready but has nothing to list yet: NET.2 replaces it with the
/// connection list.
pub fn nothing_yet() -> Message {
    message(
        "Nothing to show yet",
        "The connection list is not part of this build yet.",
        false,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_state_of_the_table_has_its_words() {
        assert_eq!(unavailable(Some(&ServiceState::Ready)), None);
        let reason = |reason| {
            unavailable(Some(&ServiceState::Unavailable {
                reason,
                detail: "boom".into(),
            }))
            .unwrap()
        };
        let installed = reason(Unavailable::NotInstalled);
        assert_eq!(installed.headline, "NetworkManager is not installed");
        assert!(installed.copy && installed.line.contains(ENABLE_COMMAND));
        let running = reason(Unavailable::NotRunning);
        assert_eq!(running.headline, "NetworkManager is not running");
        assert!(running.copy);
        assert!(!reason(Unavailable::NoSystemBus).copy);
        let failed = reason(Unavailable::Failed);
        assert_eq!(failed.line, "boom", "the helper's own words when it has some");
        assert!(unavailable(None).unwrap().headline.contains("Looking"));
        assert!(unavailable(Some(&ServiceState::Disabled))
            .unwrap()
            .line
            .contains("[panel.network]"));
    }
}
