//! BlueZ's pairing agent (05 §2.5): BT.3 fills this in. NB.0 fixes the names, so that the status
//! the popup shows (`BtStatus.agent`) and the registration agree from the start.

use skarn_panel_proto::config::BluetoothSettings;
use skarn_panel_proto::panel::{AgentState, AgentWhy};

/// Where the helper exports `org.bluez.Agent1`.
pub const PATH: &str = "/org/skarn/panel/agent";

/// The capability it registers with: the desktop has a keyboard and a display, so numeric
/// comparison, passkey entry either way and PIN entry all work. BlueZ's own default for the empty
/// string; `DisplayYesNo` is the fallback when BlueZ refuses it.
pub const CAPABILITY: &str = "KeyboardDisplay";

/// The fallback capability.
pub const FALLBACK_CAPABILITY: &str = "DisplayYesNo";

/// How long a held request waits for the user before it is rejected and its prompt removed
/// (`BtPrompt::expires_in_s`); BlueZ gives up after 60 s itself.
pub const PROMPT_TIMEOUT_S: u16 = 55;

/// The agent's state before any registration was tried: `Disabled` when `agent = false`, else
/// `None` (the service decides once it has tried).
pub fn configured_off(settings: &BluetoothSettings) -> Option<AgentState> {
    (!settings.agent).then_some(AgentState::NotRegistered(AgentWhy::Disabled))
}

/// What the status says until the agent registers (BT.3 replaces it with the registration's
/// outcome): off by configuration, else not registered.
pub fn initial_state(settings: &BluetoothSettings) -> AgentState {
    configured_off(settings).unwrap_or(AgentState::NotRegistered(AgentWhy::Refused))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn agent_false_is_reported_as_disabled() {
        let settings = |agent| BluetoothSettings {
            agent,
            scan_timeout_seconds: 600,
        };
        assert_eq!(
            configured_off(&settings(false)),
            Some(AgentState::NotRegistered(AgentWhy::Disabled))
        );
        assert_eq!(configured_off(&settings(true)), None);
    }

    #[test]
    fn the_prompt_timeout_is_inside_bluezs() {
        const { assert!(PROMPT_TIMEOUT_S < 60) };
    }
}
