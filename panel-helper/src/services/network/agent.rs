//! NetworkManager's secret agent (05 §2.5): the object NetworkManager calls for a secret it does
//! not have, and the queue that decides which request the user sees.
//!
//! **A prompt is one held method call.** `GetSecrets` arrives on the bus; the handler here turns it
//! into a message for the service loop ([`AgentMsg`]) and waits for the answer on a channel; the
//! loop publishes a `NetPrompt` (one at a time, [`Queue`]), and the user's answer comes back as
//! `PromptSecret` (the typed secret) or `PromptDecision` (a cancel). Which call is answered how:
//!
//! * without `ALLOW_INTERACTION` and without `REQUEST_NEW` (autoconnect at login, a retry of
//!   something that failed): `NoSecrets` at once, so NetworkManager tries another agent and then
//!   fails the activation without asking anyone;
//! * a setting other than Wi-Fi security and 802.1X (VPN, GSM, ...): `NoSecrets`;
//! * the session is locked: `NoSecrets` (no password entry on a locked screen);
//! * otherwise a prompt, one shown and at most three waiting; a request for the same profile and
//!   setting replaces the one before (`AgentCanceled` to the old call), anything beyond the queue
//!   is refused at once; after [`PROMPT_TIMEOUT_S`] the call is answered `NoSecrets` and the prompt
//!   removed; `CancelGetSecrets` removes it and answers `AgentCanceled`.
//!
//! The reply holds **only** the requested secret: `{ setting: { psk: <value> } }`. `SaveSecrets`
//! and `DeleteSecrets` are acknowledged and store nothing: Skarn has no store (05 ND8).

use std::collections::{HashMap, VecDeque};
use std::time::Duration;

use skarn_panel_proto::Secret;
use skarn_panel_proto::config::NetworkSettings;
use skarn_panel_proto::panel::{AgentState, AgentWhy, PromptId, SecretKind};
use tokio::sync::{mpsc, oneshot};
use tokio::time::Instant;
use zbus::interface;
use zbus::zvariant::{ObjectPath, Value};

use super::model::Dict;

/// The identifier the agent registers under: D-Bus name rules without the colon, `[A-Za-z0-9_.-]`,
/// 3 to 255 characters, one agent per session per identifier.
pub const IDENTIFIER: &str = "org.skarn.panel.secret-agent";

/// Where it serves `org.freedesktop.NetworkManager.SecretAgent`.
pub const PATH: &str = "/org/freedesktop/NetworkManager/SecretAgent";

/// How long a held `GetSecrets` call waits for the user before it is answered and its prompt
/// removed (`NetPrompt::expires_in_s`).
pub const PROMPT_TIMEOUT_S: u16 = 100;

/// How many requests wait behind the one the user sees.
pub const MAX_WAITING: usize = 3;

/// `NMSecretAgentGetSecretsFlags`.
pub const ALLOW_INTERACTION: u32 = 0x1;
pub const REQUEST_NEW: u32 = 0x2;

pub const WIFI_SECURITY: &str = "802-11-wireless-security";
pub const EAP: &str = "802-1x";

/// The agent's state before any registration was tried: `Disabled` when `agent = false`, else
/// `None` (the service decides once it has tried).
pub fn configured_off(settings: &NetworkSettings) -> Option<AgentState> {
    (!settings.agent).then_some(AgentState::NotRegistered(AgentWhy::Disabled))
}

/// The agent's state before a registration was tried: `Disabled` when `agent = false`, else not
/// registered.
pub fn initial_state(settings: &NetworkSettings) -> AgentState {
    configured_off(settings).unwrap_or(AgentState::NotRegistered(AgentWhy::Refused))
}

/// Why `Register` failed, from NetworkManager's error text: a process outside a logind session is
/// refused for its session.
pub fn why_refused(error_text: &str) -> AgentWhy {
    if error_text.to_lowercase().contains("session") {
        AgentWhy::NoSession
    } else {
        AgentWhy::Refused
    }
}

// ---------------------------------------------------------------------------------------------
// The D-Bus object
// ---------------------------------------------------------------------------------------------

/// The errors an agent answers with, under NetworkManager's names.
#[derive(Debug, zbus::DBusError)]
#[zbus(prefix = "org.freedesktop.NetworkManager.SecretAgent")]
pub enum AgentError {
    #[zbus(error)]
    ZBus(zbus::Error),
    NotAuthorized(String),
    InvalidConnection(String),
    UserCanceled(String),
    AgentCanceled(String),
    InternalError(String),
    NoSecrets(String),
}

impl AgentError {
    pub fn no_secrets() -> AgentError {
        AgentError::NoSecrets("no secrets".into())
    }

    pub fn user_canceled() -> AgentError {
        AgentError::UserCanceled("the user cancelled".into())
    }

    pub fn agent_canceled() -> AgentError {
        AgentError::AgentCanceled("the request was withdrawn".into())
    }
}

/// A typed secret and the key it answers (`psk`, `wep-key0`, `password`, ...).
pub struct Answered {
    pub secret: Secret,
    pub key: &'static str,
}

/// What a held call is answered with.
pub type Reply = Result<Answered, AgentError>;

/// What the object tells the service loop.
pub enum AgentMsg {
    Get {
        /// The profile's object path.
        path: String,
        setting: String,
        hints: Vec<String>,
        flags: u32,
        connection: Dict,
        reply: oneshot::Sender<Reply>,
    },
    Cancel {
        path: String,
        setting: String,
    },
}

/// The object NetworkManager calls.
pub struct SecretAgent {
    pub tx: mpsc::UnboundedSender<AgentMsg>,
}

#[interface(name = "org.freedesktop.NetworkManager.SecretAgent")]
impl SecretAgent {
    async fn get_secrets(
        &self,
        connection: Dict,
        connection_path: ObjectPath<'_>,
        setting_name: String,
        hints: Vec<String>,
        flags: u32,
    ) -> Result<Dict, AgentError> {
        let (reply, answer) = oneshot::channel();
        let message = AgentMsg::Get {
            path: connection_path.to_string(),
            setting: setting_name.clone(),
            hints,
            flags,
            connection,
            reply,
        };
        if self.tx.send(message).is_err() {
            return Err(AgentError::agent_canceled());
        }
        // The service loop answers (a secret, a cancel, a timeout); if it goes away the sender
        // drops and the call ends as withdrawn.
        match answer.await {
            Ok(Ok(answered)) => Ok(reply_dict(&setting_name, answered.key, &answered.secret)),
            Ok(Err(err)) => Err(err),
            Err(_) => Err(AgentError::agent_canceled()),
        }
    }

    fn cancel_get_secrets(&self, connection_path: ObjectPath<'_>, setting_name: String) {
        let _ = self.tx.send(AgentMsg::Cancel {
            path: connection_path.to_string(),
            setting: setting_name,
        });
    }

    fn save_secrets(&self, _connection: Dict, _connection_path: ObjectPath<'_>) {}

    fn delete_secrets(&self, _connection: Dict, _connection_path: ObjectPath<'_>) {}
}

/// The reply of an answered request: `{ setting: { key: secret } }`. The secret is copied into the
/// message (the unavoidable residue, 05 §4.2 rule 4).
pub fn reply_dict(setting: &str, key: &str, secret: &Secret) -> Dict {
    let text = String::from_utf8_lossy(secret.expose()).into_owned();
    let value = Value::from(text).try_to_owned().expect("a string has no fds");
    HashMap::from([(setting.to_owned(), HashMap::from([(key.to_owned(), value)]))])
}

// ---------------------------------------------------------------------------------------------
// Deciding
// ---------------------------------------------------------------------------------------------

/// What a `GetSecrets` call turns into.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Decision {
    /// Ask the user.
    Prompt {
        kind: SecretKind,
        /// The key of the reply (`psk`, `wep-key0`, `password`, `private-key-password`).
        key: &'static str,
        /// The stored secret was wrong: ask again.
        retry: bool,
    },
    NoSecrets,
}

fn text(dict: &Dict, setting: &str, key: &str) -> Option<String> {
    String::try_from(dict.get(setting)?.get(key)?.try_clone().ok()?).ok()
}

/// What to do with a request (05 §2.5): the flags, the setting and what the connection says.
pub fn decide(setting: &str, hints: &[String], flags: u32, connection: &Dict) -> Decision {
    if flags & (ALLOW_INTERACTION | REQUEST_NEW) == 0 {
        return Decision::NoSecrets;
    }
    let retry = flags & REQUEST_NEW != 0;
    match setting {
        WIFI_SECURITY => match text(connection, WIFI_SECURITY, "key-mgmt").as_deref() {
            Some("wpa-psk" | "sae") => Decision::Prompt {
                kind: SecretKind::WifiPsk,
                key: "psk",
                retry,
            },
            Some("none") => Decision::Prompt {
                kind: SecretKind::WifiWep,
                key: "wep-key0",
                retry,
            },
            _ => Decision::NoSecrets,
        },
        EAP => {
            let wants = |name: &str| hints.iter().any(|hint| hint == name);
            let key_password = wants("private-key-password") && !wants("password");
            Decision::Prompt {
                kind: SecretKind::Eap {
                    identity: false,
                    password: !key_password,
                    key_password,
                },
                key: if key_password {
                    "private-key-password"
                } else {
                    "password"
                },
                retry,
            }
        }
        _ => Decision::NoSecrets,
    }
}

// ---------------------------------------------------------------------------------------------
// The queue
// ---------------------------------------------------------------------------------------------

/// One request of the queue.
#[derive(Debug)]
pub struct Entry<T> {
    pub id: PromptId,
    /// The profile and the setting: a second request for the same replaces the first.
    pub key: (String, String),
    pub deadline: Option<Instant>,
    pub item: T,
}

/// What became of a request that was offered.
#[derive(Debug, PartialEq, Eq)]
pub enum Admit {
    /// It is the one shown.
    Shown,
    /// It waits.
    Queued,
    /// There is no room.
    Rejected,
}

/// The requests the user has to answer: one shown, up to [`MAX_WAITING`] waiting.
#[derive(Debug)]
pub struct Queue<T> {
    shown: Option<Entry<T>>,
    waiting: VecDeque<Entry<T>>,
    timeout: Duration,
}

impl<T> Queue<T> {
    pub fn new(timeout: Duration) -> Queue<T> {
        Queue {
            shown: None,
            waiting: VecDeque::new(),
            timeout,
        }
    }

    pub fn shown(&self) -> Option<&Entry<T>> {
        self.shown.as_ref()
    }

    pub fn len(&self) -> usize {
        usize::from(self.shown.is_some()) + self.waiting.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Offers a request. A request for the same profile and setting replaces the old one, which
    /// is returned; when the queue is full the item is given back with [`Admit::Rejected`].
    pub fn push(&mut self, id: PromptId, key: (String, String), item: T, now: Instant) -> (Admit, Vec<T>, Option<T>) {
        let mut replaced = Vec::new();
        if self.shown.as_ref().is_some_and(|entry| entry.key == key) {
            replaced.extend(self.shown.take().map(|entry| entry.item));
        }
        let mut kept = VecDeque::new();
        for entry in self.waiting.drain(..) {
            if entry.key == key {
                replaced.push(entry.item);
            } else {
                kept.push_back(entry);
            }
        }
        self.waiting = kept;
        if self.shown.is_none() {
            // The first of the queue is shown, if there is one; else this one.
            self.shown = Some(Entry {
                id,
                key,
                deadline: Some(now + self.timeout),
                item,
            });
            return (Admit::Shown, replaced, None);
        }
        if self.waiting.len() >= MAX_WAITING {
            return (Admit::Rejected, replaced, Some(item));
        }
        self.waiting.push_back(Entry {
            id,
            key,
            deadline: None,
            item,
        });
        (Admit::Queued, replaced, None)
    }

    /// Takes the request `id` out (answered, cancelled): the next one is shown.
    pub fn finish(&mut self, id: PromptId, now: Instant) -> Option<T> {
        if self.shown.as_ref().is_some_and(|entry| entry.id == id) {
            let entry = self.shown.take();
            self.promote(now);
            return entry.map(|entry| entry.item);
        }
        let at = self.waiting.iter().position(|entry| entry.id == id)?;
        self.waiting.remove(at).map(|entry| entry.item)
    }

    /// Takes the request for `key` out (`CancelGetSecrets`).
    pub fn cancel(&mut self, key: &(String, String), now: Instant) -> Option<T> {
        let id = self
            .shown
            .iter()
            .chain(self.waiting.iter())
            .find(|entry| entry.key == *key)
            .map(|entry| entry.id)?;
        self.finish(id, now)
    }

    /// Every request, withdrawn (the session locked, the daemon left).
    pub fn drain(&mut self) -> Vec<T> {
        self.shown
            .take()
            .into_iter()
            .chain(self.waiting.drain(..))
            .map(|entry| entry.item)
            .collect()
    }

    /// The request whose time is up, if the shown one's is.
    pub fn expire(&mut self, now: Instant) -> Option<(PromptId, T)> {
        let due = self
            .shown
            .as_ref()
            .is_some_and(|entry| entry.deadline.is_some_and(|deadline| deadline <= now));
        if !due {
            return None;
        }
        let entry = self.shown.take()?;
        self.promote(now);
        Some((entry.id, entry.item))
    }

    /// When the shown request times out.
    pub fn deadline(&self) -> Option<Instant> {
        self.shown.as_ref().and_then(|entry| entry.deadline)
    }

    fn promote(&mut self, now: Instant) {
        if self.shown.is_none() {
            self.shown = self.waiting.pop_front().map(|mut entry| {
                entry.deadline = Some(now + self.timeout);
                entry
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dict(key_mgmt: &str) -> Dict {
        HashMap::from([(
            WIFI_SECURITY.to_owned(),
            HashMap::from([("key-mgmt".to_owned(), Value::from(key_mgmt).try_to_owned().unwrap())]),
        )])
    }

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

    #[test]
    fn a_refusal_for_the_session_is_told_apart() {
        assert_eq!(why_refused("Session not found"), AgentWhy::NoSession);
        assert_eq!(why_refused("identifier already registered"), AgentWhy::Refused);
    }

    #[test]
    fn requests_without_interaction_or_for_other_settings_get_no_secrets() {
        let hints: Vec<String> = Vec::new();
        assert_eq!(decide(WIFI_SECURITY, &hints, 0, &dict("wpa-psk")), Decision::NoSecrets);
        assert_eq!(
            decide("vpn", &hints, ALLOW_INTERACTION, &dict("wpa-psk")),
            Decision::NoSecrets
        );
        assert_eq!(
            decide("gsm", &hints, REQUEST_NEW | ALLOW_INTERACTION, &Dict::new()),
            Decision::NoSecrets
        );
        // A key management we cannot ask for (the secrets are elsewhere).
        assert_eq!(
            decide(WIFI_SECURITY, &hints, ALLOW_INTERACTION, &dict("wpa-eap")),
            Decision::NoSecrets
        );
        assert_eq!(
            decide(WIFI_SECURITY, &hints, ALLOW_INTERACTION, &Dict::new()),
            Decision::NoSecrets
        );
    }

    #[test]
    fn a_prompt_is_a_retry_when_the_stored_secret_was_wrong() {
        let hints: Vec<String> = Vec::new();
        assert_eq!(
            decide(WIFI_SECURITY, &hints, ALLOW_INTERACTION, &dict("wpa-psk")),
            Decision::Prompt {
                kind: SecretKind::WifiPsk,
                key: "psk",
                retry: false
            }
        );
        assert_eq!(
            decide(WIFI_SECURITY, &hints, REQUEST_NEW | ALLOW_INTERACTION, &dict("sae")),
            Decision::Prompt {
                kind: SecretKind::WifiPsk,
                key: "psk",
                retry: true
            }
        );
        // REQUEST_NEW alone is enough: the stored secret was wrong.
        assert!(matches!(
            decide(WIFI_SECURITY, &hints, REQUEST_NEW, &dict("none")),
            Decision::Prompt {
                kind: SecretKind::WifiWep,
                key: "wep-key0",
                retry: true
            }
        ));
        let hints = vec!["private-key-password".to_owned()];
        assert_eq!(
            decide(EAP, &hints, ALLOW_INTERACTION, &Dict::new()),
            Decision::Prompt {
                kind: SecretKind::Eap {
                    identity: false,
                    password: false,
                    key_password: true
                },
                key: "private-key-password",
                retry: false
            }
        );
    }

    #[test]
    fn the_reply_holds_only_the_secret_asked_for() {
        let secret = Secret::from_bytes(b"skarn-test-password").unwrap();
        let reply = reply_dict(WIFI_SECURITY, "psk", &secret);
        assert_eq!(reply.len(), 1);
        assert_eq!(reply[WIFI_SECURITY].len(), 1);
        assert_eq!(
            String::try_from(reply[WIFI_SECURITY]["psk"].try_clone().unwrap()).unwrap(),
            "skarn-test-password"
        );
    }

    fn key(path: &str) -> (String, String) {
        (path.to_owned(), WIFI_SECURITY.to_owned())
    }

    #[test]
    fn one_is_shown_three_wait_and_the_rest_are_rejected() {
        let now = Instant::now();
        let mut queue = Queue::new(Duration::from_secs(100));
        assert_eq!(queue.push(PromptId(1), key("/a"), "a", now).0, Admit::Shown);
        for (id, path) in [(2, "/b"), (3, "/c"), (4, "/d")] {
            assert_eq!(queue.push(PromptId(id), key(path), path, now).0, Admit::Queued);
        }
        let (admit, replaced, given_back) = queue.push(PromptId(5), key("/e"), "/e", now);
        assert_eq!((admit, replaced.len(), given_back), (Admit::Rejected, 0, Some("/e")));
        assert_eq!(queue.len(), 4);
        assert_eq!(queue.shown().unwrap().id, PromptId(1));
        // Answering the shown one shows the next, with a fresh time.
        let later = now + Duration::from_secs(60);
        assert_eq!(queue.finish(PromptId(1), later), Some("a"));
        assert_eq!(queue.shown().unwrap().id, PromptId(2));
        assert_eq!(queue.deadline(), Some(later + Duration::from_secs(100)));
    }

    #[test]
    fn a_second_request_for_the_same_profile_replaces_the_first() {
        let now = Instant::now();
        let mut queue = Queue::new(Duration::from_secs(100));
        queue.push(PromptId(1), key("/a"), "first", now);
        queue.push(PromptId(2), key("/b"), "other", now);
        let (admit, replaced, _) = queue.push(PromptId(3), key("/a"), "second", now);
        // The shown request is withdrawn and its successor takes its place.
        assert_eq!(replaced, ["first"]);
        assert_eq!(admit, Admit::Shown);
        assert_eq!(queue.shown().map(|entry| entry.id), Some(PromptId(3)));
        // A waiting one is replaced too.
        queue.push(PromptId(4), key("/c"), "c", now);
        let (_, replaced, _) = queue.push(PromptId(5), key("/c"), "c again", now);
        assert_eq!(replaced, ["c"]);
        assert_eq!(queue.len(), 3);
    }

    #[test]
    fn the_shown_prompt_times_out_and_the_next_follows() {
        let now = Instant::now();
        let mut queue = Queue::new(Duration::from_secs(100));
        queue.push(PromptId(1), key("/a"), "a", now);
        queue.push(PromptId(2), key("/b"), "b", now);
        assert_eq!(queue.expire(now + Duration::from_secs(99)), None);
        let expired = queue.expire(now + Duration::from_secs(100));
        assert_eq!(expired, Some((PromptId(1), "a")));
        assert_eq!(queue.shown().unwrap().id, PromptId(2));
        assert_eq!(queue.deadline(), Some(now + Duration::from_secs(200)));
    }

    #[test]
    fn a_cancel_removes_by_profile_and_a_drain_empties_everything() {
        let now = Instant::now();
        let mut queue = Queue::new(Duration::from_secs(100));
        queue.push(PromptId(1), key("/a"), "a", now);
        queue.push(PromptId(2), key("/b"), "b", now);
        assert_eq!(queue.cancel(&key("/b"), now), Some("b"));
        assert_eq!(queue.cancel(&key("/b"), now), None);
        assert_eq!(queue.cancel(&key("/a"), now), Some("a"));
        assert!(queue.is_empty());
        queue.push(PromptId(3), key("/c"), "c", now);
        queue.push(PromptId(4), key("/d"), "d", now);
        assert_eq!(queue.drain(), ["c", "d"]);
        assert!(queue.is_empty() && queue.deadline().is_none());
    }
}
