//! BlueZ's pairing agent (05 §2.5): `org.bluez.Agent1` exported on the helper's system bus
//! connection, registered with `AgentManager1.RegisterAgent` and `RequestDefaultAgent`, so that a
//! pairing the user starts and one a nearby device starts both reach the popup.
//!
//! **Each request is one held method call.** The agent object turns a call into an
//! [`AgentEvent`] for the service and waits on a one-shot channel for the user's answer; the
//! service shows it as a `BtPrompt` ([`Queue`] decides which and in what order), and the answer
//! comes back as `Req::PromptDecision` or, for a PIN or a passkey, as `Notice::PromptSecret`. A
//! call nobody answers is rejected after [`PROMPT_TIMEOUT_S`] (BlueZ gives up after 60 s itself);
//! `Cancel()` removes everything at once.
//!
//! **Secrets (05 §4.2).** A PIN or a passkey is a [`Secret`] from the moment Skarn sends it: it is
//! never formatted, logged or put in an error, it goes into exactly one method reply, and its page
//! is zeroed when it is dropped. The prompts' passkeys that are *shown* (the six digits of a numeric
//! comparison, the code a keyboard must type) are on screen anyway and travel in the replicated
//! `BtPrompt`, but they are still kept out of every log line: nothing here derives `Debug` for
//! them.
//!
//! **Who may call.** Only the current owner of `org.bluez` (its unique name) is served; a call from
//! any other connection is rejected.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use skarn_panel_proto::config::BluetoothSettings;
use skarn_panel_proto::panel::{AgentState, AgentWhy, BtPromptKind, PromptId, Secret};
use tokio::sync::{mpsc, oneshot};
use tokio::time::Instant;
use zbus::Connection;
use zbus::message::Header;
use zbus::proxy::CacheProperties;
use zbus::zvariant::{ObjectPath, OwnedObjectPath};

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

/// How many prompts are kept: the one that shows and three behind it (05 §2.5).
pub const QUEUE_LIMIT: usize = 4;

/// The agent's state before any registration was tried: `Disabled` when `agent = false`, else
/// `None` (the service decides once it has tried).
pub fn configured_off(settings: &BluetoothSettings) -> Option<AgentState> {
    (!settings.agent).then_some(AgentState::NotRegistered(AgentWhy::Disabled))
}

/// What the status says until the agent registers: off by configuration, else not registered.
pub fn initial_state(settings: &BluetoothSettings) -> AgentState {
    configured_off(settings).unwrap_or(AgentState::NotRegistered(AgentWhy::Refused))
}

// ---------------------------------------------------------------------------------------------
// What the agent object tells the service
// ---------------------------------------------------------------------------------------------

/// What a request asks of the user. No `Debug`: passkeys and PINs must not reach a log.
pub enum Kind {
    /// `RequestConfirmation`: do these six digits match?
    Confirm(u32),
    /// `RequestPasskey`: type the digits the device shows.
    EnterPasskey,
    /// `RequestPinCode`: type the PIN.
    EnterPin,
    /// `DisplayPasskey`: type this on the device; `entered` of its digits are typed already.
    DisplayPasskey { passkey: u32, entered: u16 },
    /// `DisplayPinCode`.
    DisplayPin(String),
    /// `RequestAuthorization`: an incoming pairing.
    Authorize,
    /// `AuthorizeService`: a paired device wants a service (the UUID).
    AuthorizeService(String),
}

impl Kind {
    /// Whether the call is held until the user answers (the `Display*` calls are not: they only
    /// show something).
    pub fn held(&self) -> bool {
        !matches!(self, Kind::DisplayPasskey { .. } | Kind::DisplayPin(_))
    }

    /// The replicated shape of the prompt.
    pub fn wire(&self) -> BtPromptKind {
        match self {
            Kind::Confirm(passkey) => BtPromptKind::Confirm {
                passkey: passkey_text(*passkey),
            },
            Kind::EnterPasskey => BtPromptKind::EnterPasskey,
            Kind::EnterPin => BtPromptKind::EnterPin,
            Kind::DisplayPasskey { passkey, entered } => BtPromptKind::DisplayPasskey {
                passkey: passkey_text(*passkey),
                entered: *entered,
            },
            Kind::DisplayPin(pin) => BtPromptKind::DisplayPin { pin: pin.clone() },
            Kind::Authorize => BtPromptKind::Authorize,
            Kind::AuthorizeService(uuid) => BtPromptKind::AuthorizeService {
                service: service_name(uuid),
            },
        }
    }

    /// Whether the answer is typed text (a PIN or a passkey).
    pub fn wants_secret(&self) -> bool {
        matches!(self, Kind::EnterPasskey | Kind::EnterPin)
    }
}

/// A passkey as six digits, zero padded: how every pairing shows it.
pub fn passkey_text(passkey: u32) -> String {
    format!("{:06}", passkey % 1_000_000)
}

/// A friendly name for a service UUID, else the UUID itself.
pub fn service_name(uuid: &str) -> String {
    let short = uuid.to_ascii_lowercase();
    let short = short
        .strip_prefix("0000")
        .and_then(|rest| rest.strip_suffix("-0000-1000-8000-00805f9b34fb"));
    match short {
        Some("110a") => "audio source",
        Some("110b") => "audio playback",
        Some("1108") | Some("111e") | Some("1112") | Some("111f") => "hands-free calls",
        Some("1124") | Some("1812") => "input device",
        Some("1105") => "file transfer",
        Some("1106") => "file browsing",
        Some("1115") | Some("1116") | Some("1117") => "network access",
        _ => return uuid.chars().take(64).collect(),
    }
    .to_owned()
}

/// How the user answered.
pub enum Decision {
    /// Yes (`trust`: and trust the device from now on).
    Accept { trust: bool },
    /// No.
    Reject,
    /// bluetoothd withdrew the question, or the helper dropped it.
    Cancelled,
    /// The typed PIN or passkey.
    Secret(Secret),
}

/// A request from bluetoothd.
pub struct Incoming {
    /// The device's object path.
    pub device: String,
    pub kind: Kind,
    /// `Some` for a held call: the answer goes here. Dropped unanswered, the call is cancelled.
    pub reply: Option<oneshot::Sender<Decision>>,
}

/// What the agent object sends the service.
pub enum AgentEvent {
    Incoming(Incoming),
    /// `Cancel()`: bluetoothd withdraws every request.
    Cancel,
    /// `Release()`: bluetoothd dropped the registration.
    Released,
}

// ---------------------------------------------------------------------------------------------
// The object bluetoothd calls
// ---------------------------------------------------------------------------------------------

/// What an agent method answers with when it does not say yes.
#[derive(Debug, zbus::DBusError)]
#[zbus(prefix = "org.bluez.Error")]
pub enum AgentError {
    #[zbus(error)]
    ZBus(zbus::Error),
    Rejected(String),
    Canceled(String),
}

/// `org.bluez.Agent1` as the service exports it.
pub struct AgentObject {
    events: mpsc::UnboundedSender<AgentEvent>,
    /// The unique name of the current owner of `org.bluez`: the only caller served.
    owner: Arc<Mutex<Option<String>>>,
}

impl AgentObject {
    pub fn new(events: mpsc::UnboundedSender<AgentEvent>, owner: Arc<Mutex<Option<String>>>) -> AgentObject {
        AgentObject { events, owner }
    }

    fn check(&self, header: &Header<'_>) -> Result<(), AgentError> {
        let owner = self.owner.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let sender = header.sender().map(|sender| sender.as_str());
        if owner.as_deref().is_some() && owner.as_deref() == sender {
            Ok(())
        } else {
            Err(AgentError::Rejected("not bluetoothd".into()))
        }
    }

    /// Shows `kind` for `device` and waits for the answer.
    async fn ask(&self, header: &Header<'_>, device: &OwnedObjectPath, kind: Kind) -> Result<Decision, AgentError> {
        self.check(header)?;
        let (reply, answer) = oneshot::channel();
        let incoming = Incoming {
            device: device.to_string(),
            kind,
            reply: Some(reply),
        };
        if self.events.send(AgentEvent::Incoming(incoming)).is_err() {
            return Err(AgentError::Canceled("the panel is going away".into()));
        }
        answer
            .await
            .map_err(|_| AgentError::Canceled("the request was withdrawn".into()))
    }

    /// Shows `kind` and answers at once.
    fn show(&self, header: &Header<'_>, device: &OwnedObjectPath, kind: Kind) -> Result<(), AgentError> {
        self.check(header)?;
        let incoming = Incoming {
            device: device.to_string(),
            kind,
            reply: None,
        };
        let _ = self.events.send(AgentEvent::Incoming(incoming));
        Ok(())
    }
}

/// `Ok` for an acceptance, the error bluetoothd expects for anything else.
fn accepted(decision: Decision) -> Result<bool, AgentError> {
    match decision {
        Decision::Accept { trust } => Ok(trust),
        Decision::Cancelled => Err(AgentError::Canceled("canceled".into())),
        Decision::Reject | Decision::Secret(_) => Err(AgentError::Rejected("rejected".into())),
    }
}

#[zbus::interface(name = "org.bluez.Agent1")]
impl AgentObject {
    fn release(&self, #[zbus(header)] header: Header<'_>) {
        if self.check(&header).is_ok() {
            let _ = self.events.send(AgentEvent::Released);
        }
    }

    async fn request_pin_code(
        &self,
        device: OwnedObjectPath,
        #[zbus(header)] header: Header<'_>,
    ) -> Result<String, AgentError> {
        match self.ask(&header, &device, Kind::EnterPin).await? {
            Decision::Secret(secret) => pin_of(&secret).ok_or_else(|| AgentError::Rejected("not a PIN".into())),
            Decision::Cancelled => Err(AgentError::Canceled("canceled".into())),
            _ => Err(AgentError::Rejected("rejected".into())),
        }
    }

    fn display_pin_code(
        &self,
        device: OwnedObjectPath,
        pincode: String,
        #[zbus(header)] header: Header<'_>,
    ) -> Result<(), AgentError> {
        self.show(&header, &device, Kind::DisplayPin(pincode))
    }

    async fn request_passkey(
        &self,
        device: OwnedObjectPath,
        #[zbus(header)] header: Header<'_>,
    ) -> Result<u32, AgentError> {
        match self.ask(&header, &device, Kind::EnterPasskey).await? {
            Decision::Secret(secret) => passkey_of(&secret).ok_or_else(|| AgentError::Rejected("not a passkey".into())),
            Decision::Cancelled => Err(AgentError::Canceled("canceled".into())),
            _ => Err(AgentError::Rejected("rejected".into())),
        }
    }

    fn display_passkey(
        &self,
        device: OwnedObjectPath,
        passkey: u32,
        entered: u16,
        #[zbus(header)] header: Header<'_>,
    ) -> Result<(), AgentError> {
        self.show(&header, &device, Kind::DisplayPasskey { passkey, entered })
    }

    async fn request_confirmation(
        &self,
        device: OwnedObjectPath,
        passkey: u32,
        #[zbus(header)] header: Header<'_>,
    ) -> Result<(), AgentError> {
        accepted(self.ask(&header, &device, Kind::Confirm(passkey)).await?).map(|_| ())
    }

    async fn request_authorization(
        &self,
        device: OwnedObjectPath,
        #[zbus(header)] header: Header<'_>,
        #[zbus(connection)] connection: &Connection,
    ) -> Result<(), AgentError> {
        let trust = accepted(self.ask(&header, &device, Kind::Authorize).await?)?;
        if trust {
            tokio::spawn(super::requests::set_trusted(
                connection.clone(),
                device.to_string(),
                true,
            ));
        }
        Ok(())
    }

    async fn authorize_service(
        &self,
        device: OwnedObjectPath,
        uuid: String,
        #[zbus(header)] header: Header<'_>,
        #[zbus(connection)] connection: &Connection,
    ) -> Result<(), AgentError> {
        let trust = accepted(self.ask(&header, &device, Kind::AuthorizeService(uuid)).await?)?;
        if trust {
            tokio::spawn(super::requests::set_trusted(
                connection.clone(),
                device.to_string(),
                true,
            ));
        }
        Ok(())
    }

    fn cancel(&self, #[zbus(header)] header: Header<'_>) {
        if self.check(&header).is_ok() {
            let _ = self.events.send(AgentEvent::Cancel);
        }
    }
}

/// A PIN: 1 to 16 letters and digits.
fn pin_of(secret: &Secret) -> Option<String> {
    let text = std::str::from_utf8(secret.expose()).ok()?;
    (!text.is_empty() && text.len() <= 16 && text.bytes().all(|byte| byte.is_ascii_alphanumeric()))
        .then(|| text.to_owned())
}

/// A passkey: 1 to 6 digits.
fn passkey_of(secret: &Secret) -> Option<u32> {
    let text = std::str::from_utf8(secret.expose()).ok()?;
    (!text.is_empty() && text.len() <= 6 && text.bytes().all(|byte| byte.is_ascii_digit()))
        .then(|| text.parse().ok())
        .flatten()
}

// ---------------------------------------------------------------------------------------------
// Registration
// ---------------------------------------------------------------------------------------------

#[zbus::proxy(
    interface = "org.bluez.AgentManager1",
    default_service = "org.bluez",
    default_path = "/org/bluez"
)]
trait AgentManager1 {
    fn register_agent(&self, agent: &ObjectPath<'_>, capability: &str) -> zbus::Result<()>;
    fn unregister_agent(&self, agent: &ObjectPath<'_>) -> zbus::Result<()>;
    fn request_default_agent(&self, agent: &ObjectPath<'_>) -> zbus::Result<()>;
}

async fn manager(bus: &Connection) -> zbus::Result<AgentManager1Proxy<'static>> {
    AgentManager1Proxy::builder(bus)
        .cache_properties(CacheProperties::No)
        .build()
        .await
}

fn is_error(error: &zbus::Error, short: &str) -> bool {
    matches!(error, zbus::Error::MethodError(name, ..) if name.as_str() == format!("org.bluez.Error.{short}"))
}

/// Registers the agent and asks to be the default one. `KeyboardDisplay` first, `DisplayYesNo` when
/// BlueZ refuses it; an agent that is registered already (a leftover of ours) is as good.
pub async fn register(bus: &Connection) -> zbus::Result<()> {
    let manager = manager(bus).await?;
    let path = ObjectPath::try_from(PATH)?;
    let patience = super::bluez::PATIENCE;
    let call = |capability: &'static str| {
        let manager = manager.clone();
        let path = path.clone();
        async move {
            tokio::time::timeout(patience, manager.register_agent(&path, capability))
                .await
                .unwrap_or_else(|_| Err(zbus::Error::Failure("timed out".into())))
        }
    };
    match call(CAPABILITY).await {
        Ok(()) => {}
        Err(err) if is_error(&err, "AlreadyExists") => {}
        Err(err) if is_error(&err, "InvalidArguments") => match call(FALLBACK_CAPABILITY).await {
            Ok(()) => {}
            Err(err) if is_error(&err, "AlreadyExists") => {}
            Err(err) => return Err(err),
        },
        Err(err) => return Err(err),
    }
    tokio::time::timeout(patience, manager.request_default_agent(&path))
        .await
        .unwrap_or_else(|_| Err(zbus::Error::Failure("timed out".into())))
}

/// Takes the registration back (the configuration turned the agent off).
pub async fn unregister(bus: &Connection) {
    let Ok(manager) = manager(bus).await else { return };
    if let Ok(path) = ObjectPath::try_from(PATH) {
        let _ = tokio::time::timeout(super::bluez::PATIENCE, manager.unregister_agent(&path)).await;
    }
}

/// Registers, and tells the service how it went; a refusal is tried again after `retry`, doubling
/// up to 30 s, for as long as the task lives (the service aborts it when the pass ends).
pub async fn registrar(bus: Connection, done: mpsc::UnboundedSender<super::requests::Done>, retry: Duration) {
    let mut delay = retry;
    loop {
        let state = match register(&bus).await {
            Ok(()) => AgentState::Registered,
            Err(err) => {
                tracing::debug!("the pairing agent is not registered: {err}");
                AgentState::NotRegistered(AgentWhy::Refused)
            }
        };
        let _ = done.send(super::requests::Done::Agent(state));
        if state == AgentState::Registered {
            return;
        }
        tokio::time::sleep(delay).await;
        delay = (delay * 2).min(Duration::from_secs(30));
    }
}

// ---------------------------------------------------------------------------------------------
// The prompts, in order
// ---------------------------------------------------------------------------------------------

/// A prompt the service holds.
pub struct Entry {
    pub id: PromptId,
    /// The device's object path.
    pub device: String,
    pub kind: Kind,
    /// We started this pairing.
    pub local: bool,
    reply: Option<oneshot::Sender<Decision>>,
    deadline: Instant,
}

/// What became of a request that came in.
#[derive(Debug, PartialEq, Eq)]
pub enum Added {
    /// Held: it is (or will be) shown.
    Queued(PromptId),
    /// A `DisplayPasskey` that updated the one already shown.
    Updated(PromptId),
    /// Refused at once (locked, or the queue is full): the call is answered rejected.
    Refused,
}

/// The prompts: the first shows, up to [`QUEUE_LIMIT`] - 1 wait behind it (05 §2.5).
pub struct Queue {
    entries: Vec<Entry>,
    next: u64,
    timeout: Duration,
}

impl Queue {
    pub fn new(timeout: Duration) -> Queue {
        Queue {
            entries: Vec::new(),
            next: 0,
            timeout,
        }
    }

    /// The prompt that shows.
    pub fn shown(&self) -> Option<&Entry> {
        self.entries.first()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn get(&self, id: PromptId) -> Option<&Entry> {
        self.entries.iter().find(|entry| entry.id == id)
    }

    /// Whether any prompt is about `device`.
    pub fn has_device(&self, device: &str) -> bool {
        self.entries.iter().any(|entry| entry.device == device)
    }

    /// Adds `incoming`. While `locked`, a request that is not part of a pairing the user started
    /// (`local`) is rejected at once; a request from a device that has one already replaces it
    /// (the older is cancelled), except a `DisplayPasskey` that only moves the typed count; a full
    /// queue refuses.
    pub fn add(&mut self, now: Instant, incoming: Incoming, local: bool, locked: bool) -> Added {
        let Incoming { device, kind, reply } = incoming;
        if locked && !local {
            refuse(reply);
            return Added::Refused;
        }
        if let (Kind::DisplayPasskey { passkey, entered }, Some(existing)) = (
            &kind,
            self.entries
                .iter_mut()
                .find(|entry| entry.device == device && matches!(entry.kind, Kind::DisplayPasskey { .. })),
        ) {
            existing.kind = Kind::DisplayPasskey {
                passkey: *passkey,
                entered: *entered,
            };
            return Added::Updated(existing.id);
        }
        // A newer request from the same device replaces the older: the older is withdrawn.
        if let Some(at) = self.entries.iter().position(|entry| entry.device == device) {
            self.entries.remove(at);
        }
        if self.entries.len() >= QUEUE_LIMIT {
            refuse(reply);
            return Added::Refused;
        }
        self.next += 1;
        let id = PromptId(self.next);
        self.entries.push(Entry {
            id,
            device,
            kind,
            local,
            reply,
            deadline: now + self.timeout,
        });
        Added::Queued(id)
    }

    /// Answers prompt `id` and removes it. `false`: there is none (it timed out, was withdrawn).
    pub fn decide(&mut self, id: PromptId, decision: Decision) -> bool {
        let Some(at) = self.entries.iter().position(|entry| entry.id == id) else {
            return false;
        };
        let mut entry = self.entries.remove(at);
        if let Some(reply) = entry.reply.take() {
            let _ = reply.send(decision);
        }
        true
    }

    /// Removes prompt `id` without an answer (a display prompt; a held call is cancelled).
    pub fn remove(&mut self, id: PromptId) -> bool {
        match self.entries.iter().position(|entry| entry.id == id) {
            Some(at) => {
                self.entries.remove(at);
                true
            }
            None => false,
        }
    }

    /// Removes every prompt about `device`; held calls are cancelled.
    pub fn remove_device(&mut self, device: &str) -> bool {
        let before = self.entries.len();
        self.entries.retain(|entry| entry.device != device);
        self.entries.len() != before
    }

    /// Removes every prompt (`Cancel()`, the daemon going away): held calls are cancelled.
    pub fn clear(&mut self) -> bool {
        let any = !self.entries.is_empty();
        self.entries.clear();
        any
    }

    /// Rejects every prompt that is not part of a pairing the user started (the session locked).
    pub fn reject_remote(&mut self) -> bool {
        let before = self.entries.len();
        let mut kept = Vec::new();
        for mut entry in self.entries.drain(..) {
            if entry.local {
                kept.push(entry);
            } else if let Some(reply) = entry.reply.take() {
                let _ = reply.send(Decision::Reject);
            }
        }
        self.entries = kept;
        self.entries.len() != before
    }

    /// Rejects what waited past its time; display prompts simply go. Whether any did.
    pub fn expire(&mut self, now: Instant) -> bool {
        let before = self.entries.len();
        let mut kept = Vec::new();
        for mut entry in self.entries.drain(..) {
            if now < entry.deadline {
                kept.push(entry);
            } else if let Some(reply) = entry.reply.take() {
                let _ = reply.send(Decision::Reject);
            }
        }
        self.entries = kept;
        self.entries.len() != before
    }

    /// When the next prompt times out.
    pub fn deadline(&self) -> Option<Instant> {
        self.entries.iter().map(|entry| entry.deadline).min()
    }
}

/// Answers a refused call.
fn refuse(reply: Option<oneshot::Sender<Decision>>) {
    if let Some(reply) = reply {
        let _ = reply.send(Decision::Reject);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn settings(agent: bool) -> BluetoothSettings {
        BluetoothSettings {
            agent,
            scan_timeout_seconds: 600,
        }
    }

    #[test]
    fn agent_false_is_reported_as_disabled() {
        assert_eq!(
            configured_off(&settings(false)),
            Some(AgentState::NotRegistered(AgentWhy::Disabled))
        );
        assert_eq!(configured_off(&settings(true)), None);
        assert_eq!(
            initial_state(&settings(true)),
            AgentState::NotRegistered(AgentWhy::Refused)
        );
    }

    #[test]
    fn the_prompt_timeout_is_inside_bluezs() {
        const { assert!(PROMPT_TIMEOUT_S < 60) };
    }

    #[test]
    fn passkeys_are_six_digits_zero_padded() {
        assert_eq!(passkey_text(0), "000000");
        assert_eq!(passkey_text(42), "000042");
        assert_eq!(passkey_text(123456), "123456");
        assert_eq!(passkey_text(1_234_567), "234567", "never more than six");
    }

    #[test]
    fn typed_pins_and_passkeys_are_checked() {
        let secret = |text: &str| Secret::from_bytes(text.as_bytes()).unwrap();
        assert_eq!(pin_of(&secret("a1B2")).as_deref(), Some("a1B2"));
        assert_eq!(pin_of(&secret("1234567890123456")).as_deref(), Some("1234567890123456"));
        assert_eq!(pin_of(&secret("12345678901234567")), None, "17 characters");
        assert_eq!(pin_of(&secret("a b")), None);
        assert_eq!(passkey_of(&secret("000123")), Some(123));
        assert_eq!(passkey_of(&secret("999999")), Some(999_999));
        assert_eq!(passkey_of(&secret("1234567")), None, "seven digits");
        assert_eq!(passkey_of(&secret("12a")), None);
    }

    #[test]
    fn services_have_friendly_names() {
        assert_eq!(service_name("0000110B-0000-1000-8000-00805f9b34fb"), "audio playback");
        assert_eq!(service_name("00001124-0000-1000-8000-00805f9b34fb"), "input device");
        assert_eq!(
            service_name("12345678-0000-1000-8000-00805f9b34fb"),
            "12345678-0000-1000-8000-00805f9b34fb"
        );
    }

    fn incoming(device: &str, kind: Kind) -> (Incoming, oneshot::Receiver<Decision>) {
        let (reply, answer) = oneshot::channel();
        (
            Incoming {
                device: device.to_owned(),
                kind,
                reply: Some(reply),
            },
            answer,
        )
    }

    fn rejected(mut answer: oneshot::Receiver<Decision>) -> bool {
        matches!(answer.try_recv(), Ok(Decision::Reject))
    }

    #[test]
    fn one_shows_three_wait_and_the_fifth_is_refused() {
        let now = Instant::now();
        let mut queue = Queue::new(Duration::from_secs(55));
        let mut answers = Vec::new();
        for index in 0..4 {
            let (request, answer) = incoming(&format!("/dev{index}"), Kind::Authorize);
            assert!(matches!(queue.add(now, request, false, false), Added::Queued(_)));
            answers.push(answer);
        }
        assert_eq!(queue.len(), 4);
        assert_eq!(queue.shown().unwrap().device, "/dev0");
        let (request, answer) = incoming("/dev4", Kind::Authorize);
        assert_eq!(queue.add(now, request, false, false), Added::Refused);
        assert!(rejected(answer), "the call is answered at once");
        // The shown one is answered, the next shows.
        let id = queue.shown().unwrap().id;
        assert!(queue.decide(id, Decision::Accept { trust: false }));
        assert_eq!(queue.shown().unwrap().device, "/dev1");
        assert!(matches!(
            answers.remove(0).try_recv(),
            Ok(Decision::Accept { trust: false })
        ));
    }

    #[test]
    fn a_newer_request_from_the_same_device_replaces_the_older() {
        let now = Instant::now();
        let mut queue = Queue::new(Duration::from_secs(55));
        let (first, mut first_answer) = incoming("/dev", Kind::Confirm(111111));
        queue.add(now, first, false, false);
        let (second, _second_answer) = incoming("/dev", Kind::Confirm(222222));
        queue.add(now, second, false, false);
        assert_eq!(queue.len(), 1);
        assert!(matches!(queue.shown().unwrap().kind, Kind::Confirm(222222)));
        // The older call's sender was dropped: bluetoothd's call ends cancelled.
        assert!(matches!(
            first_answer.try_recv(),
            Err(oneshot::error::TryRecvError::Closed)
        ));
    }

    #[test]
    fn display_passkey_updates_the_prompt_in_place() {
        let now = Instant::now();
        let mut queue = Queue::new(Duration::from_secs(55));
        let shown = |entered| Incoming {
            device: "/dev".into(),
            kind: Kind::DisplayPasskey {
                passkey: 123456,
                entered,
            },
            reply: None,
        };
        let Added::Queued(id) = queue.add(now, shown(0), true, false) else {
            panic!("the first is queued");
        };
        assert_eq!(queue.add(now, shown(3), true, false), Added::Updated(id));
        assert_eq!(queue.len(), 1);
        let Kind::DisplayPasskey { entered, .. } = queue.get(id).unwrap().kind else {
            panic!("still a passkey display");
        };
        assert_eq!(entered, 3);
        assert_eq!(
            queue.shown().unwrap().kind.wire(),
            BtPromptKind::DisplayPasskey {
                passkey: "123456".into(),
                entered: 3
            }
        );
    }

    #[test]
    fn a_locked_session_refuses_what_it_did_not_start() {
        let now = Instant::now();
        let mut queue = Queue::new(Duration::from_secs(55));
        let (remote, answer) = incoming("/remote", Kind::Authorize);
        assert_eq!(queue.add(now, remote, false, true), Added::Refused);
        assert!(rejected(answer));
        let (ours, _answer) = incoming("/ours", Kind::Confirm(1));
        assert!(
            matches!(queue.add(now, ours, true, true), Added::Queued(_)),
            "a pairing the user started"
        );
        // And locking after the fact rejects the remote ones that were waiting.
        let (remote, answer) = incoming("/remote", Kind::Authorize);
        queue.add(now, remote, false, false);
        assert!(queue.reject_remote());
        assert!(rejected(answer));
        assert_eq!(queue.len(), 1);
        assert_eq!(queue.shown().unwrap().device, "/ours");
    }

    #[test]
    fn a_prompt_nobody_answers_is_rejected_after_its_time() {
        let now = Instant::now();
        let mut queue = Queue::new(Duration::from_secs(55));
        let (request, answer) = incoming("/dev", Kind::Confirm(1));
        queue.add(now, request, false, false);
        assert_eq!(queue.deadline(), Some(now + Duration::from_secs(55)));
        assert!(!queue.expire(now + Duration::from_secs(54)));
        assert!(queue.expire(now + Duration::from_secs(55)));
        assert!(rejected(answer));
        assert!(queue.is_empty() && queue.deadline().is_none());
    }

    #[test]
    fn cancel_withdraws_everything_and_a_late_answer_finds_nothing() {
        let now = Instant::now();
        let mut queue = Queue::new(Duration::from_secs(55));
        let (request, mut answer) = incoming("/dev", Kind::EnterPin);
        let Added::Queued(id) = queue.add(now, request, true, false) else {
            panic!("queued");
        };
        assert!(queue.clear());
        assert!(matches!(answer.try_recv(), Err(oneshot::error::TryRecvError::Closed)));
        let secret = Secret::from_bytes(b"1234").unwrap();
        assert!(!queue.decide(id, Decision::Secret(secret)), "the prompt is gone");
        assert!(!queue.remove_device("/dev"));
    }

    #[test]
    fn the_wire_shape_of_every_kind() {
        assert_eq!(Kind::EnterPin.wire(), BtPromptKind::EnterPin);
        assert_eq!(Kind::Authorize.wire(), BtPromptKind::Authorize);
        assert_eq!(
            Kind::DisplayPin("0000".into()).wire(),
            BtPromptKind::DisplayPin { pin: "0000".into() }
        );
        assert!(Kind::Confirm(1).held() && !Kind::DisplayPin("1".into()).held());
        assert!(Kind::EnterPasskey.wants_secret() && !Kind::Authorize.wants_secret());
    }
}
