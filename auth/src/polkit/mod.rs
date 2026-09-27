//! The polkit authentication agent (01 §8.3, contract A10): polkit's dialogs drawn by Skarn.
//!
//! polkitd asks the agent registered for the user's session to authenticate someone; the agent
//! never checks a password itself. It hands the cookie and the typed answers to polkit's agent
//! helper, which runs PAM as root and tells polkitd the outcome
//! (`AuthenticationAgentResponse2`); the agent only learns `SUCCESS` or `FAILURE`. So skarn-auth:
//!
//! * registers on the system bus for its logind session ([`agent`]): `Ready`, or `Taken` when
//!   another agent holds the session (retried every 30 s), `Unavailable{NotInSession}` outside a
//!   session, `Disabled` when `[panel] polkit_agent = false`;
//! * turns each `BeginAuthentication` into `PolkitBegin` for Skarn's dialog, keeping the D-Bus
//!   call pending until the request ends (the cookie never leaves skarn-auth);
//! * runs one helper conversation per `PolkitStart` ([`session`]): polkit's socket-activated
//!   helper, or the helper binary when the socket is missing, its prompts going to Skarn and
//!   Skarn's `PolkitRespond` going to it;
//! * names the identities by the password and group databases ([`identity`]).
//!
//! A request ends when the helper says `SUCCESS` (`PolkitResult{Authorised}`, the call returns),
//! when Skarn or polkitd cancels it (`PolkitCancelled`, the call fails with `…Error.Cancelled`),
//! or after three conversations that did not succeed (the last `PolkitResult`, then
//! `PolkitCancelled`, the call fails with `…Error.Failed`). Until then a failed conversation
//! leaves the request pending for Skarn to start another (01 §8.3).

pub mod agent;
pub mod identity;
pub mod session;

use std::path::PathBuf;
use std::time::Duration;

use skarn_panel_proto::Secret;
use skarn_panel_proto::auth::FromAuth;
use tokio::sync::mpsc::{self, UnboundedSender};

pub use session::HelperPaths;

/// The object the agent serves on the system bus.
pub const OBJECT_PATH: &str = "/org/skarn/PolicyKit1/AuthenticationAgent";

/// How long a taken session waits before the agent tries to register again (01 §7.5).
pub const RETRY: Duration = Duration::from_secs(30);

/// Conversations a request may have before its call fails (01 §8.3).
pub const MAX_TRIES: u32 = 3;

/// Requests pending at once; polkitd gets `…Error.Failed` for more. Skarn shows eight and cancels
/// the rest (03 §6.12), so this is only a bound on a misbehaving authority.
pub const MAX_PENDING: usize = 16;

/// Where the agent registers and what its conversations run.
#[derive(Clone, Debug)]
pub struct AgentOptions {
    /// The system bus's address; `None`: `DBUS_SYSTEM_BUS_ADDRESS`, else the machine's.
    pub system_bus: Option<String>,
    pub helper: HelperPaths,
    /// The pause before registering again while another agent holds the session.
    pub retry: Duration,
    /// The process whose logind session is the agent's subject.
    pub pid: u32,
}

impl AgentOptions {
    /// The options of the running binary: the environment's system bus, polkit's own helper
    /// (or the fakes' through the test seams, [`crate::seams`]), this process.
    pub fn from_env() -> AgentOptions {
        AgentOptions {
            system_bus: None,
            helper: HelperPaths {
                socket: crate::seams::polkit_socket(),
                binary: crate::seams::polkit_helper(),
            },
            retry: RETRY,
            pid: std::process::id(),
        }
    }

    /// Options for a private bus at `address` and the helper at `socket` / `binary`.
    pub fn private(address: &str, socket: PathBuf, binary: PathBuf) -> AgentOptions {
        AgentOptions {
            system_bus: Some(address.to_owned()),
            helper: HelperPaths { socket, binary },
            retry: RETRY,
            pid: std::process::id(),
        }
    }
}

/// Skarn's side of a request, from the auth link.
pub enum Command {
    Start { req: u64, identity: u32 },
    Respond { req: u64, secret: Secret },
    Cancel { req: u64 },
}

/// The handle of the agent's task. The task, its registration and every conversation end when
/// this is dropped.
pub struct Polkit {
    commands: UnboundedSender<Command>,
}

impl Polkit {
    /// Starts the agent on the current tokio runtime; its messages to Skarn go to `events`.
    /// `enabled` is `[panel] polkit_agent` as the first `Hello` had it (a reload changes it at the
    /// next start of skarn-auth only, contract §1.3).
    pub fn spawn(enabled: bool, options: AgentOptions, events: UnboundedSender<FromAuth>) -> Polkit {
        let (commands, rx) = mpsc::unbounded_channel();
        tokio::spawn(agent::run(enabled, options, rx, events));
        Polkit { commands }
    }

    /// Passes on one of Skarn's messages. A task that has ended drops it.
    pub fn send(&self, command: Command) {
        let _ = self.commands.send(command);
    }
}

/// Text within `max` bytes, cut at a character boundary (01 §5.7: the helpers cap before
/// sending).
pub fn clip(mut text: String, max: usize) -> String {
    if text.len() > max {
        let mut end = max;
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        text.truncate(end);
    }
    text
}

/// The locale polkitd translates its messages to: `LC_ALL`, `LC_MESSAGES`, `LANG` (kept by the
/// hardening), else `C`.
pub fn locale_from(env: impl Fn(&str) -> Option<String>) -> String {
    ["LC_ALL", "LC_MESSAGES", "LANG"]
        .into_iter()
        .find_map(|name| env(name).filter(|value| !value.is_empty()))
        .unwrap_or_else(|| "C".to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_is_clipped_on_a_character_boundary() {
        assert_eq!(clip("Password: ".into(), 64), "Password: ");
        let clipped = clip("é".repeat(200), 255);
        assert_eq!(clipped.len(), 254);
        assert!(clipped.chars().all(|c| c == 'é'));
    }

    #[test]
    fn the_locale_comes_from_the_most_specific_variable() {
        let env = |pairs: &'static [(&'static str, &'static str)]| {
            move |name: &str| {
                pairs
                    .iter()
                    .find(|(key, _)| *key == name)
                    .map(|(_, value)| (*value).to_owned())
            }
        };
        assert_eq!(locale_from(env(&[("LANG", "en_GB.UTF-8")])), "en_GB.UTF-8");
        assert_eq!(
            locale_from(env(&[("LANG", "en_GB.UTF-8"), ("LC_MESSAGES", "de_DE.UTF-8")])),
            "de_DE.UTF-8"
        );
        assert_eq!(
            locale_from(env(&[("LC_ALL", "fr_FR.UTF-8"), ("LC_MESSAGES", "de_DE.UTF-8")])),
            "fr_FR.UTF-8"
        );
        assert_eq!(
            locale_from(env(&[("LC_ALL", ""), ("LANG", "nl_NL.UTF-8")])),
            "nl_NL.UTF-8"
        );
        assert_eq!(locale_from(env(&[])), "C");
    }
}
