//! The password flows (05 §2.3, §2.5): the first connection to a secured network with a password
//! the user typed first (ND5), a hidden network, the prompts NetworkManager's secret agent raises
//! and how they are answered. Everything here that touches a secret keeps it on its page and
//! never prints it: the messages have no `Debug` of the content, nothing is logged but the kind,
//! the profile's settings builder borrows the password, and the page is zeroed when it is dropped.

use std::time::Duration;

use skarn_panel_proto::Secret;
use skarn_panel_proto::panel::{Event, Failure, HiddenSecurity, NetFailure, NetPrompt, NetRowId, PromptId};
use tokio::sync::oneshot;
use tokio::time::Instant;
use zbus::zvariant::ObjectPath;

use super::super::dbus_objects::ObjectCache;
use super::agent::{
    self, AgentError, AgentMsg, Answered, Decision, IDENTIFIER, PATH, PROMPT_TIMEOUT_S, Queue, Reply, SecretAgent,
};
use super::model::{self, RowKey, RowMeta};
use super::nm::{self, Attempt, State};
use super::requests;
use super::settings::hidden_security;

/// A request the user has to answer.
pub struct Pending {
    pub prompt: NetPrompt,
    /// The profile's object path.
    pub profile: String,
    pub key: &'static str,
    pub reply: oneshot::Sender<Reply>,
}

/// What became of the last prompt of a row: a secret was given (so a refusal is a wrong
/// password), or the user cancelled (so it is not).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Answer {
    Supplied,
    Cancelled,
}

/// The queue's type.
pub fn queue() -> Queue<Pending> {
    Queue::new(Duration::from_secs(u64::from(PROMPT_TIMEOUT_S)))
}

const BACKOFF_FIRST: Duration = Duration::from_secs(1);
const BACKOFF_LAST: Duration = Duration::from_secs(30);

impl State<'_> {
    // ---- registration ------------------------------------------------------------------------

    /// Serves the agent object and registers it with NetworkManager, unless `agent = false`.
    /// A refusal is retried after 1, 2, 4 ... 30 s while the connection lives.
    pub async fn register_agent(&mut self) {
        if !self.settings.agent {
            return;
        }
        let Some(tx) = self.agent_tx.clone() else { return };
        let server = self.bus.object_server();
        let _ = server.remove::<SecretAgent, _>(PATH).await;
        if let Err(err) = server.at(PATH, SecretAgent { tx }).await {
            tracing::warn!("network: cannot serve the secret agent: {err}");
            self.agent =
                skarn_panel_proto::panel::AgentState::NotRegistered(skarn_panel_proto::panel::AgentWhy::Refused);
            return;
        }
        let body = (IDENTIFIER, 0u32);
        match nm::call(
            self.bus,
            nm::AGENT_MANAGER_PATH,
            "org.freedesktop.NetworkManager.AgentManager",
            "RegisterWithCapabilities",
            &body,
        )
        .await
        {
            Ok(_) => {
                tracing::info!("network: the secret agent is registered");
                self.agent = skarn_panel_proto::panel::AgentState::Registered;
                self.agent_retry = None;
                self.agent_backoff = BACKOFF_FIRST;
            }
            Err(err) => {
                let text = err.to_string();
                tracing::warn!("network: the secret agent was refused: {text}");
                self.agent = skarn_panel_proto::panel::AgentState::NotRegistered(agent::why_refused(&text));
                self.agent_retry = Some(Instant::now() + self.agent_backoff);
                self.agent_backoff = (self.agent_backoff * 2).min(BACKOFF_LAST);
            }
        }
    }

    /// Leaves the daemon: the agent unregisters and its object goes (best effort).
    pub async fn unregister_agent(&mut self) {
        if matches!(self.agent, skarn_panel_proto::panel::AgentState::Registered) {
            let _ = nm::call(
                self.bus,
                nm::AGENT_MANAGER_PATH,
                "org.freedesktop.NetworkManager.AgentManager",
                "Unregister",
                &(),
            )
            .await;
        }
        let _ = self.bus.object_server().remove::<SecretAgent, _>(PATH).await;
    }

    // ---- the prompts -------------------------------------------------------------------------

    fn row_of_profile(&self, profile: &str) -> Option<(NetRowId, RowKey)> {
        self.model
            .meta
            .iter()
            .find(|(_, meta)| meta.profile.as_deref() == Some(profile))
            .map(|(id, meta)| (*id, meta.key.clone()))
    }

    /// A call of NetworkManager's agent interface.
    pub fn on_agent(&mut self, cache: &ObjectCache, message: AgentMsg) {
        match message {
            AgentMsg::Cancel { path, setting } => {
                if let Some(pending) = self.queue.cancel(&(path, setting), Instant::now()) {
                    let _ = pending.reply.send(Err(AgentError::agent_canceled()));
                    self.republish(cache);
                }
            }
            AgentMsg::Get {
                path,
                setting,
                hints,
                flags,
                connection,
                reply,
            } => {
                let decision = if *self.cx.locked.borrow() {
                    Decision::NoSecrets
                } else {
                    agent::decide(&setting, &hints, flags, &connection)
                };
                let Decision::Prompt { kind, key, retry } = decision else {
                    tracing::debug!("network: a secret request for {setting} is answered NoSecrets");
                    let _ = reply.send(Err(AgentError::no_secrets()));
                    return;
                };
                let name = connection
                    .get("connection")
                    .and_then(|section| section.get("id"))
                    .and_then(|value| String::try_from(value.try_clone().ok()?).ok())
                    .unwrap_or_default();
                let id = PromptId(self.ids.next_prompt());
                let prompt = NetPrompt {
                    id,
                    row: self.row_of_profile(&path).map(|(row, _)| row),
                    name: model::sanitize(name.as_bytes()),
                    kind,
                    retry,
                    expires_in_s: PROMPT_TIMEOUT_S,
                };
                let pending = Pending {
                    prompt,
                    profile: path.clone(),
                    key,
                    reply,
                };
                let (_, replaced, given_back) = self.queue.push(id, (path, setting), pending, Instant::now());
                for old in replaced {
                    let _ = old.reply.send(Err(AgentError::agent_canceled()));
                }
                if let Some(rejected) = given_back {
                    tracing::debug!("network: the prompt queue is full, a request is refused");
                    let _ = rejected.reply.send(Err(AgentError::no_secrets()));
                }
                self.republish(cache);
            }
        }
    }

    fn note_answer(&mut self, profile: &str, answer: Answer) {
        if let Some((_, key)) = self.row_of_profile(profile) {
            self.answers.insert(key, answer);
        }
    }

    /// The user typed the answer to prompt `id`. Returns whether there was such a prompt.
    pub fn answer_prompt(&mut self, cache: &ObjectCache, id: PromptId, secret: Secret) -> bool {
        let Some(pending) = self.queue.finish(id, Instant::now()) else {
            // A prompt that is gone (withdrawn, timed out): the secret is dropped, zeroed.
            tracing::debug!("network: a secret for a prompt that no longer exists is dropped");
            return false;
        };
        self.note_answer(&pending.profile, Answer::Supplied);
        let _ = pending.reply.send(Ok(Answered {
            secret,
            key: pending.key,
        }));
        self.republish(cache);
        true
    }

    /// The user cancelled prompt `id`.
    pub fn cancel_prompt(&mut self, cache: &ObjectCache, id: PromptId) -> bool {
        let Some(pending) = self.queue.finish(id, Instant::now()) else {
            return false;
        };
        self.note_answer(&pending.profile, Answer::Cancelled);
        let _ = pending.reply.send(Err(AgentError::user_canceled()));
        self.republish(cache);
        true
    }

    /// Prompts whose time is up are answered `NoSecrets` and removed.
    pub fn expire_prompts(&mut self, cache: &ObjectCache) {
        let mut any = false;
        while let Some((_, pending)) = self.queue.expire(Instant::now()) {
            tracing::debug!("network: a prompt timed out");
            self.note_answer(&pending.profile, Answer::Cancelled);
            let _ = pending.reply.send(Err(AgentError::no_secrets()));
            any = true;
        }
        if any {
            self.republish(cache);
        }
    }

    /// Every prompt is withdrawn (the session locked).
    pub fn withdraw_prompts(&mut self, cache: &ObjectCache) {
        let withdrawn = self.queue.drain();
        if withdrawn.is_empty() {
            return;
        }
        for pending in withdrawn {
            self.note_answer(&pending.profile, Answer::Cancelled);
            let _ = pending.reply.send(Err(AgentError::user_canceled()));
        }
        self.republish(cache);
    }

    // ---- connecting with a password ----------------------------------------------------------

    /// A failure of a request that has no reply (a message with a secret): the row says so.
    fn fail_row(&mut self, key: &RowKey, name: &str, failure: Failure) {
        let failure = match failure {
            Failure::Denied => NetFailure::Denied,
            Failure::Busy | Failure::Gone => return,
            Failure::Invalid(text) | Failure::Failed(text) => NetFailure::Rejected(text),
            _ => NetFailure::Other(0),
        };
        self.failures.insert(key.clone(), failure.clone());
        self.cx.publish.event(Event::NetAttemptFailed {
            name: name.to_owned(),
            failure,
        });
    }

    /// The password of a first connection to the secured network of `row`.
    pub async fn connect_secret(&mut self, cache: &ObjectCache, row: NetRowId, secret: Secret) {
        let Some(meta) = self.model.meta.get(&row).cloned() else {
            tracing::debug!("network: a password for a row that is gone is dropped");
            return;
        };
        let busy = self
            .model
            .rows
            .iter()
            .any(|candidate| candidate.id == row && candidate.conn != skarn_panel_proto::panel::ConnState::Idle);
        if busy {
            tracing::debug!("network: a password for a row that is already connecting is dropped");
            return;
        }
        let Ok(text) = std::str::from_utf8(secret.expose()) else {
            self.fail_row(
                &meta.key,
                &meta.name,
                Failure::Invalid("the password is not text".into()),
            );
            self.republish(cache);
            return;
        };
        self.failures.remove(&meta.key);
        self.answers.remove(&meta.key);
        match requests::add_and_activate(self, &meta, Some(text), false).await {
            Ok(profile) => {
                self.attempts.insert(
                    meta.device.clone(),
                    Attempt {
                        row: meta.key.clone(),
                        supplied: true,
                        fresh_profile: Some(profile),
                        activated: false,
                    },
                );
            }
            Err(failure) => self.fail_row(&meta.key, &meta.name, failure),
        }
        self.republish(cache);
    }

    /// A hidden network: its profile is made with `hidden = true` and no access point (NetworkManager
    /// probes for it); a profile of that SSID that exists is used instead.
    pub async fn connect_hidden(
        &mut self,
        cache: &ObjectCache,
        ssid: Vec<u8>,
        security: HiddenSecurity,
        secret: Option<Secret>,
    ) {
        let device = self
            .model
            .devices
            .iter()
            .find(|device| {
                device.kind == skarn_panel_proto::panel::DeviceKind::Wifi
                    && !matches!(
                        device.state,
                        skarn_panel_proto::panel::DeviceState::Unmanaged
                            | skarn_panel_proto::panel::DeviceState::Unavailable
                    )
            })
            .and_then(|device| self.model.device_paths.get(&device.id).cloned());
        let Some(device) = device else {
            tracing::debug!("network: no Wi-Fi device for a hidden network");
            return;
        };
        if ssid.is_empty() || ssid.len() > 32 {
            return;
        }
        let key = RowKey::Wifi {
            device: device.clone(),
            ssid: ssid.clone(),
        };
        let name = model::sanitize(&ssid);
        self.failures.remove(&key);
        self.answers.remove(&key);
        let existing = self
            .profiles
            .values()
            .find(|profile| profile.kind == model::ProfileKind::Wifi && profile.ssid == ssid)
            .map(|profile| profile.path.clone());
        let result = if let Some(profile) = existing {
            let body = (
                ObjectPath::try_from(profile.as_str()).map_err(|err| Failure::Failed(err.to_string())),
                ObjectPath::try_from(device.as_str()).map_err(|err| Failure::Failed(err.to_string())),
                ObjectPath::try_from("/").map_err(|err| Failure::Failed(err.to_string())),
            );
            match body {
                (Ok(profile), Ok(device), Ok(none)) => nm::call(
                    self.bus,
                    model::MANAGER_PATH,
                    model::MANAGER,
                    "ActivateConnection",
                    &(profile, device, none),
                )
                .await
                .map(|_| None)
                .map_err(requests::failure_of),
                _ => Err(Failure::Invalid("bad path".into())),
            }
        } else {
            let meta = RowMeta {
                key: key.clone(),
                device: device.clone(),
                ap: None,
                profile: None,
                security: hidden_security(security),
                ssid: ssid.clone(),
                name: name.clone(),
                kind: skarn_panel_proto::panel::RowKind::Wifi,
                device_rsn: false,
            };
            let text = secret
                .as_ref()
                .and_then(|secret| std::str::from_utf8(secret.expose()).ok());
            requests::add_and_activate(self, &meta, text, true).await.map(Some)
        };
        match result {
            Ok(fresh_profile) => {
                self.attempts.insert(
                    device,
                    Attempt {
                        row: key,
                        supplied: secret.is_some(),
                        fresh_profile,
                        activated: false,
                    },
                );
            }
            Err(failure) => self.fail_row(&key, &name, failure),
        }
        self.republish(cache);
    }
}
