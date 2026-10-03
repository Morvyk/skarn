//! NetworkManager's secret agent (05 §2.5): NET.3 fills this in. NB.0 fixes the names, so that
//! the status the popup shows (`NetStatus.agent`) and the registration agree from the start.

use skarn_panel_proto::config::NetworkSettings;
use skarn_panel_proto::panel::{AgentState, AgentWhy};

/// The identifier the agent registers under: D-Bus name rules without the colon, `[A-Za-z0-9_.-]`,
/// 3 to 255 characters, one agent per session per identifier.
pub const IDENTIFIER: &str = "org.skarn.panel.secret-agent";

/// Where it serves `org.freedesktop.NetworkManager.SecretAgent`.
pub const PATH: &str = "/org/freedesktop/NetworkManager/SecretAgent";

/// How long a held `GetSecrets` call waits for the user before it is answered and its prompt
/// removed (`NetPrompt::expires_in_s`).
pub const PROMPT_TIMEOUT_S: u16 = 100;

/// The agent's state before any registration was tried: `Disabled` when `agent = false`, else
/// `None` (the service decides once it has tried).
pub fn configured_off(settings: &NetworkSettings) -> Option<AgentState> {
    (!settings.agent).then_some(AgentState::NotRegistered(AgentWhy::Disabled))
}

/// The agent's state before NET.3 registers one: `Disabled` when `agent = false`, else not
/// registered.
pub fn initial_state(settings: &NetworkSettings) -> AgentState {
    configured_off(settings).unwrap_or(AgentState::NotRegistered(AgentWhy::Refused))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_identifier_is_a_legal_agent_identifier() {
        assert!((3..=255).contains(&IDENTIFIER.len()));
        assert!(
            IDENTIFIER
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'))
        );
    }

    #[test]
    fn agent_false_is_reported_as_disabled() {
        let settings = |agent| NetworkSettings {
            scan_seconds: 10,
            agent,
        };
        assert_eq!(
            configured_off(&settings(false)),
            Some(AgentState::NotRegistered(AgentWhy::Disabled))
        );
        assert_eq!(configured_off(&settings(true)), None);
    }
}
