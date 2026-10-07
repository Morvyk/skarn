//! NetworkManager on the system bus: calls, the signals the object cache does not carry, and the
//! state one connection to a running daemon keeps ([`State`]).
//!
//! The cache ([`super::super::dbus_objects::ObjectWatcher`]) follows every object and property
//! change from one signal stream; two signals it does not carry are followed here, because the
//! state a property reports can be gone by the time it is read: `Device.StateChanged` (a failed
//! activation is `Failed` for a moment and `Disconnected` again) and `Settings.Connection.Updated`
//! (a saved profile changed and its settings must be read again).

use std::collections::{BTreeMap, HashMap};
use std::time::Duration;

use futures_util::StreamExt;
use futures_util::stream::{BoxStream, select};
use skarn_panel_proto::panel::{
    AgentState, Airplane, ConnState, DeviceKind, DeviceState, Domain, Event, NetFailure, NetworkSettings, Object,
    ObjectRef, WatchSet,
};
use tokio::time::Instant;
use zbus::message::Type as MessageType;
use zbus::zvariant::DynamicType;
use zbus::{Connection, MatchRule, MessageStream};

use super::super::ServiceCx;
use super::super::dbus_objects::{ObjectCache, get};
use super::super::rfkill;
use super::model::{self, Dict, Ids, Input, MANAGER_PATH, Model, Profile, RowKey, WIRELESS};
use super::scan::{SCANNING_PATIENCE, ScanDevice, Scanner};

pub const NAME: &str = "org.freedesktop.NetworkManager";
pub const SETTINGS_PATH: &str = "/org/freedesktop/NetworkManager/Settings";
pub const PROPERTIES: &str = "org.freedesktop.DBus.Properties";
pub const AGENT_MANAGER_PATH: &str = "/org/freedesktop/NetworkManager/AgentManager";

/// How long one call to NetworkManager may take (05 §4.3 says 25 s for the slowest; the calls the
/// panel makes return as soon as the work is accepted).
pub const PATIENCE: Duration = Duration::from_secs(5);

/// Why a call did not give an answer.
#[derive(Debug)]
pub enum CallError {
    Dbus(zbus::Error),
    Timeout,
}

impl std::fmt::Display for CallError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CallError::Dbus(err) => write!(f, "{err}"),
            CallError::Timeout => write!(f, "NetworkManager did not answer within {PATIENCE:?}"),
        }
    }
}

/// One method call on NetworkManager, within [`PATIENCE`].
pub async fn call<B>(
    bus: &Connection,
    path: &str,
    interface: &str,
    method: &str,
    body: &B,
) -> Result<zbus::Message, CallError>
where
    B: serde::Serialize + DynamicType,
{
    match tokio::time::timeout(
        PATIENCE,
        bus.call_method(Some(NAME), path, Some(interface), method, body),
    )
    .await
    {
        Ok(Ok(message)) => Ok(message),
        Ok(Err(err)) => Err(CallError::Dbus(err)),
        Err(_) => Err(CallError::Timeout),
    }
}

// ---------------------------------------------------------------------------------------------
// Signals
// ---------------------------------------------------------------------------------------------

/// The two signals the cache does not carry.
#[derive(Debug, PartialEq, Eq)]
pub enum Signal {
    /// `Device.StateChanged(new, old, reason)`.
    DeviceState {
        path: String,
        new: u32,
        old: u32,
        reason: u32,
    },
    /// `Settings.Connection.Updated`.
    ProfileUpdated { path: String },
}

pub async fn signals(bus: &Connection) -> zbus::Result<BoxStream<'static, Signal>> {
    let device = MatchRule::builder()
        .msg_type(MessageType::Signal)
        .sender(NAME)?
        .interface(model::DEVICE)?
        .member("StateChanged")?
        .path_namespace(MANAGER_PATH)?
        .build();
    let profile = MatchRule::builder()
        .msg_type(MessageType::Signal)
        .sender(NAME)?
        .interface(model::PROFILE)?
        .member("Updated")?
        .path_namespace(SETTINGS_PATH)?
        .build();
    let device = MessageStream::for_match_rule(device, bus, None).await?;
    let profile = MessageStream::for_match_rule(profile, bus, None).await?;
    Ok(select(device, profile)
        .filter_map(|message| async move {
            let message = message.ok()?;
            let header = message.header();
            let path = header.path()?.to_string();
            match header.member()?.as_str() {
                "StateChanged" => {
                    let (new, old, reason): (u32, u32, u32) = message.body().deserialize().ok()?;
                    Some(Signal::DeviceState { path, new, old, reason })
                }
                "Updated" => Some(Signal::ProfileUpdated { path }),
                _ => None,
            }
        })
        .boxed())
}

// ---------------------------------------------------------------------------------------------
// The state of one connection to a running NetworkManager
// ---------------------------------------------------------------------------------------------

/// What the objects published so far are keyed by.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Published {
    Prompt(skarn_panel_proto::panel::PromptId),
    Status,
    Device(skarn_panel_proto::panel::NetDeviceId),
    Row(skarn_panel_proto::panel::NetRowId),
}

/// An activation the service started, tracked until the device settles.
#[derive(Clone, Debug)]
pub struct Attempt {
    pub row: RowKey,
    /// A password of the user's went into it (NET.3): a refused secret is then a wrong one.
    pub supplied: bool,
    /// The profile this attempt created, deleted again if it fails for good.
    pub fresh_profile: Option<String>,
    pub activated: bool,
}

pub struct State<'a> {
    pub cx: &'a ServiceCx,
    pub bus: &'a Connection,
    pub settings: NetworkSettings,
    pub profiles: BTreeMap<String, Profile>,
    pub ids: Ids,
    pub model: Model,
    published: HashMap<Published, Object>,
    snapshot_sent: bool,
    pub failures: HashMap<RowKey, NetFailure>,
    /// Device path -> the activation we started on it.
    pub attempts: HashMap<String, Attempt>,
    /// Device path -> the row that was connecting or connected on it last.
    last_active: HashMap<String, RowKey>,
    pub scanner: Scanner,
    pub scan_wake: Option<Instant>,
    scanning_since: Option<Instant>,
    pub agent: AgentState,
    pub rfkill: Option<Airplane>,
    editor: bool,
    /// The secret requests the user has to answer (NET.3).
    pub queue: super::agent::Queue<super::connect::Pending>,
    /// What the user did with the last prompt of a row.
    pub answers: HashMap<RowKey, super::connect::Answer>,
    /// Where NetworkManager's agent calls arrive.
    pub agent_tx: Option<tokio::sync::mpsc::UnboundedSender<super::agent::AgentMsg>>,
    pub agent_retry: Option<Instant>,
    pub agent_backoff: Duration,
}

impl<'a> State<'a> {
    pub fn new(cx: &'a ServiceCx, bus: &'a Connection, settings: NetworkSettings, ids: Ids) -> State<'a> {
        State {
            cx,
            bus,
            scanner: Scanner::new(settings.scan_seconds),
            agent: super::agent::initial_state(&settings),
            settings,
            profiles: BTreeMap::new(),
            ids,
            model: Model::default(),
            published: HashMap::new(),
            snapshot_sent: false,
            failures: HashMap::new(),
            attempts: HashMap::new(),
            last_active: HashMap::new(),
            scan_wake: None,
            scanning_since: None,
            rfkill: None,
            editor: editor_installed(),
            queue: super::connect::queue(),
            answers: HashMap::new(),
            agent_tx: None,
            agent_retry: None,
            agent_backoff: Duration::from_secs(1),
        }
    }

    /// Gives the ids back to the service (they outlive one connection to the daemon).
    pub fn take_ids(&mut self) -> Ids {
        std::mem::take(&mut self.ids)
    }

    /// Reads the switches of rfkill (the seam in tests).
    pub fn read_rfkill(&mut self) {
        let path = rfkill::path(&self.cx.seams);
        self.rfkill = rfkill::read_state(&path).ok().and_then(|switches| switches.airplane());
    }

    /// Reads every saved profile's settings: `GetSettings` for each, in parallel.
    pub async fn load_profiles(&mut self, cache: &ObjectCache) {
        let paths: Vec<String> = cache
            .with_interface(model::PROFILE)
            .map(|(path, _)| path.to_owned())
            .collect();
        self.profiles.clear();
        let fetched = futures_util::future::join_all(paths.iter().map(|path| fetch_profile(self.bus, path))).await;
        for profile in fetched.into_iter().flatten() {
            self.profiles.insert(profile.path.clone(), profile);
        }
    }

    /// Reads one profile's settings again (it was added or changed).
    pub async fn refresh_profile(&mut self, path: &str) {
        match fetch_profile(self.bus, path).await {
            Some(profile) => {
                self.profiles.insert(path.to_owned(), profile);
            }
            None => {
                self.profiles.remove(path);
            }
        }
    }

    /// Drops the profiles NetworkManager no longer has.
    pub fn forget_missing_profiles(&mut self, cache: &ObjectCache) {
        self.profiles
            .retain(|path, _| cache.interface(path, model::PROFILE).is_some());
    }

    /// Makes the model from the cache and publishes what differs from what Skarn has.
    pub fn republish(&mut self, cache: &ObjectCache) {
        let boottime = rustix::time::clock_gettime(rustix::time::ClockId::Boottime).tv_sec;
        let input = Input {
            cache,
            profiles: &self.profiles,
            boottime_s: boottime,
            failures: &self.failures,
            scanning: self.scanning_since.is_some(),
            agent: self.agent,
            rfkill: self.rfkill,
            editor_available: self.editor,
        };
        let mut built = model::build(&input, &mut self.ids);
        let mut next: HashMap<Published, Object> = HashMap::new();
        for row in &mut built.rows {
            if row.conn == ConnState::Activated && self.failures.remove(&row_key(&built.meta, row.id)).is_some() {
                row.failure = None;
            }
            if let Some(Object::NetRow(published)) = self.published.get(&Published::Row(row.id)) {
                model::damp(published, row);
            }
            if row.conn != ConnState::Idle {
                self.last_active
                    .insert(built.meta[&row.id].device.clone(), built.meta[&row.id].key.clone());
            }
        }
        let live: std::collections::HashSet<RowKey> = built.meta.values().map(|meta| meta.key.clone()).collect();
        self.failures.retain(|key, _| live.contains(key));
        self.attempts
            .retain(|device, _| built.device_paths.values().any(|path| path == device));

        if let Some(status) = built.status.clone() {
            next.insert(Published::Status, Object::NetStatus(status));
        }
        for device in &built.devices {
            next.insert(Published::Device(device.id), Object::NetDevice(device.clone()));
        }
        for row in &built.rows {
            next.insert(Published::Row(row.id), Object::NetRow(row.clone()));
        }
        if let Some(entry) = self.queue.shown() {
            next.insert(
                Published::Prompt(entry.id),
                Object::NetPrompt(entry.item.prompt.clone()),
            );
        }
        self.model = built;

        if !self.snapshot_sent {
            self.cx.publish.snapshot(Domain::Network, next.values().cloned());
            self.snapshot_sent = true;
        } else {
            for (key, object) in &next {
                if self.published.get(key) != Some(object) {
                    self.cx.publish.upsert(object.clone());
                }
            }
            for key in self.published.keys() {
                if !next.contains_key(key) {
                    match key {
                        Published::Device(id) => self.cx.publish.remove(ObjectRef::NetDevice(*id)),
                        Published::Row(id) => self.cx.publish.remove(ObjectRef::NetRow(*id)),
                        Published::Prompt(id) => self.cx.publish.remove(ObjectRef::NetPrompt(*id)),
                        Published::Status => {}
                    }
                }
            }
        }
        self.published = next;
    }

    /// Forgets what was published (the daemon went away: Skarn was sent an empty snapshot).
    pub fn forget_published(&mut self) {
        self.published.clear();
        self.snapshot_sent = false;
    }

    // -- Scans --------------------------------------------------------------------------------

    /// The Wi-Fi devices as the scheduler sees them.
    fn scan_devices(&self, cache: &ObjectCache) -> Vec<ScanDevice> {
        let boot_ms = {
            let now = rustix::time::clock_gettime(rustix::time::ClockId::Boottime);
            now.tv_sec * 1000 + now.tv_nsec / 1_000_000
        };
        let enabled = self.radio_on();
        self.model
            .devices
            .iter()
            .filter(|device| device.kind == DeviceKind::Wifi)
            .filter_map(|device| {
                let path = self.model.device_paths.get(&device.id)?;
                let last: i64 = cache
                    .property(path, WIRELESS, "LastScan")
                    .and_then(|value| i64::try_from(value.try_clone().ok()?).ok())
                    .unwrap_or(-1);
                Some(ScanDevice {
                    path: path.clone(),
                    eligible: enabled && matches!(device.state, DeviceState::Disconnected | DeviceState::Activated),
                    last_scan_age: (last >= 0).then(|| Duration::from_millis((boot_ms - last).max(0) as u64)),
                })
            })
            .collect()
    }

    /// Whether the Wi-Fi radio is on.
    pub fn radio_on(&self) -> bool {
        matches!(
            self.model.status.as_ref().map(|status| status.wifi),
            Some(skarn_panel_proto::panel::WifiRadio::Present {
                enabled: true,
                hardware_enabled: true
            })
        )
    }

    /// Whether the popup wants scans: open, unlocked, radio on.
    fn wants_scans(&self) -> bool {
        self.cx.watch.borrow().contains(WatchSet::NETWORK) && !*self.cx.locked.borrow() && self.radio_on()
    }

    /// Follows the popup opening and closing, the lock and the radio, and sends the scans that
    /// are due. Called after every event; cheap when nothing is due.
    pub async fn scan_round(&mut self, cache: &ObjectCache) {
        let now = Instant::now();
        if self.wants_scans() {
            self.scanner.open(now);
        } else {
            self.scanner.close();
        }
        // The indicator waits for `LastScan` to move, but not for ever.
        if self
            .scanning_since
            .is_some_and(|since| now >= since + SCANNING_PATIENCE)
        {
            self.scanning_since = None;
            self.republish(cache);
        }
        let devices = self.scan_devices(cache);
        let plan = self.scanner.poll(now, &devices);
        for path in plan.request {
            tracing::debug!("network: scan {path}");
            let options: HashMap<&str, zbus::zvariant::Value<'_>> = HashMap::new();
            match call(self.bus, &path, model::WIRELESS, "RequestScan", &(options,)).await {
                Ok(_) => {
                    if self.scanning_since.is_none() {
                        self.scanning_since = Some(now);
                        self.republish(cache);
                    }
                }
                Err(err) => {
                    tracing::debug!("network: RequestScan on {path}: {err}");
                    self.scanner.failed(now, &path);
                }
            }
        }
        self.scan_wake = self
            .scanner
            .wake()
            .into_iter()
            .chain(self.scanning_since.map(|since| since + SCANNING_PATIENCE))
            .min();
    }

    /// What is due besides scans: a registration to retry, a prompt that timed out. Also moves
    /// `scan_wake` to the earliest of everything.
    pub async fn housekeeping(&mut self, cache: &ObjectCache) {
        let now = Instant::now();
        if self.agent_retry.is_some_and(|at| at <= now) {
            self.agent_retry = None;
            self.register_agent().await;
            self.republish(cache);
        }
        self.expire_prompts(cache);
        if *self.cx.locked.borrow() {
            self.withdraw_prompts(cache);
        }
        self.scan_wake = [self.scan_wake, self.agent_retry, self.queue.deadline()]
            .into_iter()
            .flatten()
            .min();
    }

    /// `LastScan` moved: the scan the indicator waited for is done.
    pub fn scan_finished(&mut self) {
        self.scanning_since = None;
    }

    // -- Failures -----------------------------------------------------------------------------

    /// `Device.StateChanged`: bookkeeping for the activation on that device, and the failure
    /// report when it ends `Failed` (05 §2.3).
    pub async fn device_state(&mut self, cache: &ObjectCache, path: &str, new: u32, reason: u32) {
        match new {
            100 => {
                if let Some(attempt) = self.attempts.get_mut(path) {
                    attempt.activated = true;
                }
                if let Some(key) = self.last_active.get(path).cloned() {
                    self.failures.remove(&key);
                    self.answers.remove(&key);
                }
            }
            120 => {
                let attempt = self.attempts.remove(path);
                let key = attempt
                    .as_ref()
                    .map(|attempt| attempt.row.clone())
                    .or_else(|| self.last_active.get(path).cloned());
                let Some(key) = key else { return };
                // A password went in (typed first, or answered to a prompt) and was refused: wrong.
                // The user cancelling a prompt is not.
                let supplied = match self.answers.remove(&key) {
                    Some(super::connect::Answer::Cancelled) => false,
                    Some(super::connect::Answer::Supplied) => true,
                    None => attempt.as_ref().is_some_and(|attempt| attempt.supplied),
                };
                let failure = model::failure_for_reason(reason, supplied);
                tracing::info!("network: activation on {path} failed: reason {reason}");
                let name = self
                    .model
                    .meta
                    .values()
                    .find(|meta| meta.key == key)
                    .map(|meta| meta.name.clone())
                    .unwrap_or_default();
                self.failures.insert(key, failure.clone());
                self.cx.publish.event(Event::NetAttemptFailed {
                    name,
                    failure: failure.clone(),
                });
                // A profile made for an attempt that failed for good never autoconnects and asks
                // for its password for ever: it goes, as KDE does (05 §2.3).
                if let Some(profile) = attempt
                    .filter(|attempt| !attempt.activated)
                    .and_then(|attempt| attempt.fresh_profile)
                    .filter(|_| matches!(failure, NetFailure::WrongPassword | NetFailure::NoSecrets))
                {
                    tracing::debug!("network: deleting the profile of a failed attempt");
                    if let Err(err) = call(self.bus, &profile, model::PROFILE, "Delete", &()).await {
                        tracing::debug!("network: Delete: {err}");
                    }
                }
                self.republish(cache);
            }
            _ => {}
        }
    }
}

fn row_key(
    meta: &HashMap<skarn_panel_proto::panel::NetRowId, model::RowMeta>,
    id: skarn_panel_proto::panel::NetRowId,
) -> RowKey {
    meta[&id].key.clone()
}

/// `GetSettings` of one profile, parsed; `None` when it is gone, unreadable or not a kind v1 lists.
async fn fetch_profile(bus: &Connection, path: &str) -> Option<Profile> {
    let reply = match call(bus, path, model::PROFILE, "GetSettings", &()).await {
        Ok(reply) => reply,
        Err(err) => {
            tracing::debug!("network: GetSettings of {path}: {err}");
            return None;
        }
    };
    let dict: Dict = reply.body().deserialize().ok()?;
    Profile::parse(path, &dict)
}

/// Whether `nm-connection-editor` is on `PATH`.
fn editor_installed() -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::env::var_os("PATH").is_some_and(|path| {
        std::env::split_paths(&path).any(|dir| {
            dir.join("nm-connection-editor")
                .metadata()
                .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
        })
    })
}

/// A property of the manager.
pub fn manager_property<T: TryFrom<zbus::zvariant::OwnedValue>>(cache: &ObjectCache, name: &str) -> Option<T> {
    get(cache.interface(MANAGER_PATH, model::MANAGER)?, name)
}
