//! The Bluetooth service (05 §2.4): BlueZ's client on the system bus.
//!
//! * **Presence** is read, never forced: `NameHasOwner("org.bluez")` and the activatable names
//!   ([`dbus_objects::presence`]), then `NameOwnerChanged`. The helper never starts bluetoothd.
//!   Without it the domain holds only a [`BtStatus`] (the sysfs says whether an adapter exists), and
//!   the state is `Unavailable { NotInstalled | NotRunning }`. When it comes back, or restarts, the
//!   cache is loaded again; a load that fails is retried with a back-off (1, 2, 4 ... 30 s).
//! * **The model** ([`model`]) turns the shared object cache into [`BtAdapter`]s and [`BtDevice`]s;
//!   only paired and connected devices, and unpaired ones heard of within [`FRESH`] while a scan of
//!   ours runs, are published. A device is published again for an RSSI change only when it moved
//!   by [`RSSI_STEP`] dB.
//! * **Discovery** ([`discovery`]) runs only while the popup is open, on the first powered adapter,
//!   and is tied to our D-Bus connection, so a crashed helper leaves nothing running.
//! * **Requests** ([`requests`]) are answered `Ok` when accepted and run as tasks; their outcome is
//!   the device's `op` and `failure`, and one `Event::BtAttemptFailed` per failed attempt.
//!
//! The pairing agent is [`agent`] (package BT.3).

pub mod agent;
pub mod bluez;
pub mod discovery;
pub mod hardware;
pub mod model;
pub mod requests;

use std::collections::{BTreeMap, HashMap};
use std::time::Duration;

use futures_util::StreamExt;
use skarn_panel_proto::common::Unavailable;
use skarn_panel_proto::config::BluetoothSettings;
use skarn_panel_proto::panel::{
    AgentState, Answer, BtAdapter, BtAdapterId, BtDevice, BtDeviceId, BtFailure, BtOp, BtPrompt, BtStatus, Domain,
    Event, Failure, Object, ObjectRef, PromptRef, Req, Service, ServiceState, WatchSet,
};
use tokio::sync::mpsc;
use tokio::time::Instant;
use zbus::Connection;

use self::discovery::{Action, Discovery, FRESH, GRACE, Inputs, Seen};
use self::hardware::Radio;
use self::model::{AdapterInfo, DeviceInfo};
use self::requests::Done;
use super::dbus_objects::{self, Change, ObjectCache, ObjectWatcher, Presence};
use super::{Notice, Request, ServiceCx, ServiceSpec};

/// The least an RSSI must move to publish a device again (05 §2.6.2).
pub const RSSI_STEP: i16 = 5;

/// The times the service works to; tests shorten them.
#[derive(Clone, Copy, Debug)]
pub struct Timing {
    /// How long a closed popup keeps its scan.
    pub grace: Duration,
    /// How long an unpaired device stays listed without a sign of life.
    pub fresh: Duration,
    /// The first wait before loading BlueZ's objects again after a failure; it doubles up to 30 s.
    pub retry: Duration,
    /// Replaces `scan_timeout_seconds` (a test cannot wait 30 s).
    pub cap: Option<Duration>,
    /// How long a held pairing request waits for the user before it is rejected.
    pub prompt: Duration,
}

impl Default for Timing {
    fn default() -> Timing {
        Timing {
            grace: GRACE,
            fresh: FRESH,
            retry: Duration::from_secs(1),
            cap: None,
            prompt: Duration::from_secs(u64::from(agent::PROMPT_TIMEOUT_S)),
        }
    }
}

/// The Bluetooth service, registered after the network service (`registry()`).
pub fn spec() -> ServiceSpec {
    spec_with(Timing::default())
}

/// The service with its own times.
pub fn spec_with(timing: Timing) -> ServiceSpec {
    ServiceSpec::new(Service::Bluetooth, Some(Domain::Bluetooth), move |cx| run(cx, timing))
}

const NAME: &str = "org.bluez";

/// Why a wait for bluetoothd ended.
enum Wake {
    Config,
    Event,
    End,
}

/// How a pass over the daemon ended.
enum Pass {
    /// The configuration changed: start over.
    Config,
    /// The helper is ending.
    End,
    /// bluetoothd went away or came back: load again.
    Gone,
}

/// The channels the loop waits on, kept apart from the state so that a branch may borrow one while
/// another handler changes the other.
struct Inbox {
    config: tokio::sync::watch::Receiver<std::sync::Arc<skarn_panel_proto::panel::PanelHelperConfig>>,
    watch: tokio::sync::watch::Receiver<WatchSet>,
    locked: tokio::sync::watch::Receiver<bool>,
    rfkill: hardware::Watch,
    done: mpsc::UnboundedReceiver<Done>,
    agent: mpsc::UnboundedReceiver<agent::AgentEvent>,
}

#[derive(Clone, Debug, Default)]
struct OpState {
    op: Option<BtOp>,
    failure: Option<BtFailure>,
}

/// Object ids: a counter per path, never reused (05 §2.2).
#[derive(Default)]
struct Ids {
    next: u64,
    by_path: HashMap<String, u64>,
    by_id: HashMap<u64, String>,
}

impl Ids {
    fn of(&mut self, path: &str) -> u64 {
        if let Some(id) = self.by_path.get(path) {
            return *id;
        }
        self.next += 1;
        self.by_path.insert(path.to_owned(), self.next);
        self.by_id.insert(self.next, path.to_owned());
        self.next
    }

    fn path(&self, id: u64) -> Option<&str> {
        self.by_id.get(&id).map(String::as_str)
    }
}

/// What has been published, to send only what changed.
#[derive(Default)]
struct Published {
    status: Option<BtStatus>,
    adapters: BTreeMap<u64, BtAdapter>,
    devices: BTreeMap<u64, (String, BtDevice)>,
    prompt: Option<BtPrompt>,
}

struct Svc {
    cx: ServiceCx,
    timing: Timing,
    settings: BluetoothSettings,
    ids: Ids,
    ops: HashMap<String, OpState>,
    seen: Seen,
    discovery: Discovery,
    published: Published,
    radio: Radio,
    sysfs: bool,
    agent: AgentState,
    done_tx: mpsc::UnboundedSender<Done>,
    actions: Option<mpsc::UnboundedSender<Action>>,
    queue: agent::Queue,
    agent_events: mpsc::UnboundedSender<agent::AgentEvent>,
    /// The unique name of bluetoothd, the only caller the agent serves.
    agent_owner: std::sync::Arc<std::sync::Mutex<Option<String>>>,
    registrar: Option<tokio::task::JoinHandle<()>>,
    /// Whether the session was locked at the last look.
    was_locked: bool,
}

async fn run(cx: ServiceCx, timing: Timing) {
    let (done_tx, done) = mpsc::unbounded_channel();
    let (agent_events, agent_rx) = mpsc::unbounded_channel();
    let mut inbox = Inbox {
        config: cx.config.clone(),
        watch: cx.watch.clone(),
        locked: cx.locked.clone(),
        rfkill: hardware::Watch::start(&cx.seams),
        done,
        agent: agent_rx,
    };
    let settings = BluetoothSettings {
        agent: true,
        scan_timeout_seconds: 600,
    };
    let mut svc = Svc {
        discovery: Discovery::new(timing.grace, None),
        agent: agent::initial_state(&settings),
        settings,
        cx,
        timing,
        ids: Ids::default(),
        ops: HashMap::new(),
        seen: Seen::default(),
        published: Published::default(),
        radio: Radio::UNKNOWN,
        sysfs: false,
        done_tx,
        actions: None,
        queue: agent::Queue::new(timing.prompt),
        agent_events,
        agent_owner: Default::default(),
        registrar: None,
        was_locked: false,
    };
    svc.main(&mut inbox).await;
}

impl Svc {
    async fn main(&mut self, inbox: &mut Inbox) {
        loop {
            let config = inbox.config.borrow_and_update().bluetooth;
            let Some(settings) = config else {
                self.cx.status(ServiceState::Disabled);
                self.cx.publish.snapshot(Domain::Bluetooth, []);
                self.published = Published::default();
                if self.idle(inbox).await {
                    return;
                }
                continue;
            };
            self.settings = settings;
            self.agent = agent::initial_state(&settings);
            if let Some(bus) = self.cx.buses.system.clone() {
                self.export_agent(&bus, settings.agent).await;
            }
            let cap = self.timing.cap.or_else(|| {
                (settings.scan_timeout_seconds != 0).then(|| Duration::from_secs(settings.scan_timeout_seconds.into()))
            });
            self.discovery.set_cap(cap);
            let Some(bus) = self.cx.buses.system.clone() else {
                self.unavailable(Unavailable::NoSystemBus, "no system bus");
                if self.idle(inbox).await {
                    return;
                }
                continue;
            };
            match self.with_bus(&bus, inbox).await {
                Pass::Config | Pass::Gone => {}
                Pass::End => return,
            }
        }
    }

    /// Waits for a new configuration, answering requests `Unavailable`. `true`: the helper ends.
    async fn idle(&mut self, inbox: &mut Inbox) -> bool {
        let cx = self.cx.clone();
        loop {
            tokio::select! {
                changed = inbox.config.changed() => return changed.is_err(),
                request = cx.next_request() => match request {
                    Some(request) => request.reply.send(Err(Failure::Unavailable(Service::Bluetooth))),
                    None => return true,
                },
                notice = cx.next_notice() => if notice.is_none() {
                    return true;
                },
                _ = inbox.rfkill.changed() => {
                    self.radio = hardware::read_radio(&cx.seams);
                    self.sysfs = hardware::has_adapter(&cx.seams);
                    self.publish_status_only();
                }
            }
        }
    }

    /// Exports `org.bluez.Agent1` on the bus, or takes it away (and the registration with it).
    async fn export_agent(&mut self, bus: &Connection, on: bool) {
        let server = bus.object_server();
        if on {
            let object = agent::AgentObject::new(self.agent_events.clone(), self.agent_owner.clone());
            if let Err(err) = server.at(agent::PATH, object).await {
                tracing::warn!("cannot export the pairing agent: {err}");
            }
        } else if server
            .remove::<agent::AgentObject, _>(agent::PATH)
            .await
            .unwrap_or(false)
            || self.registrar.is_some()
        {
            agent::unregister(bus).await;
        }
    }

    fn status(&self, adapters: &[AdapterInfo]) -> BtStatus {
        BtStatus {
            rfkill: self.radio.rfkill,
            hardware: self.sysfs || !adapters.is_empty(),
            agent: self.agent,
            discovering: self.discovery.held(),
            scan_capped: self.discovery.capped(),
            airplane: self.radio.airplane,
        }
    }

    /// The domain with only the status: no daemon, so no adapters or devices.
    fn publish_status_only(&mut self) {
        let status = self.status(&[]);
        self.cx
            .publish
            .snapshot(Domain::Bluetooth, [Object::BtStatus(status.clone())]);
        self.published = Published {
            status: Some(status),
            ..Published::default()
        };
    }

    fn unavailable(&mut self, reason: Unavailable, detail: &str) {
        self.radio = hardware::read_radio(&self.cx.seams);
        self.sysfs = hardware::has_adapter(&self.cx.seams);
        self.cx.status(ServiceState::Unavailable {
            reason,
            detail: detail.to_owned(),
        });
        self.publish_status_only();
    }

    async fn with_bus(&mut self, bus: &Connection, inbox: &mut Inbox) -> Pass {
        let mut owner = match dbus_objects::owner_changes(bus, NAME).await {
            Ok(owner) => owner,
            Err(err) => {
                self.unavailable(Unavailable::Failed, &format!("cannot watch the bus: {err}"));
                return if self.idle(inbox).await {
                    Pass::End
                } else {
                    Pass::Config
                };
            }
        };
        loop {
            match dbus_objects::presence(bus, NAME).await {
                Ok(Presence::Running) => match self.daemon(bus, inbox, &mut owner).await {
                    Pass::Gone => continue,
                    other => return other,
                },
                Ok(absent) => {
                    let reason = absent.unavailable().unwrap_or(Unavailable::Failed);
                    self.unavailable(reason, "");
                    match self.waiting(inbox, &mut owner, None).await {
                        Wake::Config => return Pass::Config,
                        Wake::End => return Pass::End,
                        Wake::Event => {}
                    }
                }
                Err(err) => {
                    self.unavailable(Unavailable::Failed, &format!("cannot ask the bus: {err}"));
                    match self.waiting(inbox, &mut owner, Some(self.timing.retry)).await {
                        Wake::Config => return Pass::Config,
                        Wake::End => return Pass::End,
                        Wake::Event => {}
                    }
                }
            }
        }
    }

    /// While bluetoothd is not there: waits for it to appear (or `retry` to pass), a new
    /// configuration, or rfkill; answers requests `Unavailable`.
    async fn waiting(
        &mut self,
        inbox: &mut Inbox,
        owner: &mut futures_util::stream::BoxStream<'static, bool>,
        retry: Option<Duration>,
    ) -> Wake {
        let cx = self.cx.clone();
        let deadline = retry.map(|retry| Instant::now() + retry);
        loop {
            tokio::select! {
                changed = inbox.config.changed() => return if changed.is_ok() { Wake::Config } else { Wake::End },
                up = owner.next() => if up != Some(false) {
                    return Wake::Event;
                },
                request = cx.next_request() => match request {
                    Some(request) => request.reply.send(Err(Failure::Unavailable(Service::Bluetooth))),
                    None => return Wake::End,
                },
                notice = cx.next_notice() => if notice.is_none() {
                    return Wake::End;
                },
                _ = inbox.rfkill.changed() => {
                    self.radio = hardware::read_radio(&cx.seams);
                    self.publish_status_only();
                }
                _ = async { match deadline { Some(at) => tokio::time::sleep_until(at).await, None => std::future::pending().await } } => return Wake::Event,
            }
        }
    }

    /// bluetoothd is on the bus: load its objects and serve until it goes or the configuration
    /// changes.
    async fn daemon(
        &mut self,
        bus: &Connection,
        inbox: &mut Inbox,
        owner: &mut futures_util::stream::BoxStream<'static, bool>,
    ) -> Pass {
        let cx = self.cx.clone();
        let mut delay = self.timing.retry;
        let mut watcher = loop {
            match ObjectWatcher::start(bus, NAME, "/", "/org/bluez").await {
                Ok(watcher) => break watcher,
                Err(err) => {
                    tracing::warn!("cannot load BlueZ's objects: {err}");
                    self.unavailable(Unavailable::Failed, "cannot load BlueZ's objects");
                    tokio::select! {
                        _ = tokio::time::sleep(delay) => {}
                        _ = inbox.config.changed() => return Pass::Config,
                        up = owner.next() => if up == Some(false) { return Pass::Gone; },
                        request = cx.next_request() => match request {
                            Some(request) => request.reply.send(Err(Failure::Unavailable(Service::Bluetooth))),
                            None => return Pass::End,
                        },
                    }
                    delay = (delay * 2).min(Duration::from_secs(30));
                }
            }
        };
        self.ops.clear();
        self.seen.clear();
        self.queue.clear();
        *self.agent_owner.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = name_owner(bus).await;
        if self.settings.agent {
            self.registrar = Some(tokio::spawn(agent::registrar(
                bus.clone(),
                self.done_tx.clone(),
                self.timing.retry,
            )));
        }
        self.radio = hardware::read_radio(&cx.seams);
        self.sysfs = hardware::has_adapter(&cx.seams);
        self.discovery.lost();
        let (actions_tx, actions_rx) = mpsc::unbounded_channel();
        tokio::spawn(requests::discovery_actor(bus.clone(), actions_rx, self.done_tx.clone()));
        self.actions = Some(actions_tx);
        self.cx.status(ServiceState::Ready);
        self.reconcile(watcher.cache(), true);

        let pass = loop {
            let deadline = self.deadline();
            tokio::select! {
                change = watcher.next() => match change {
                    Some(change) => self.on_change(&change),
                    None => break Pass::Gone,
                },
                up = owner.next() => match up {
                    Some(_) => break Pass::Gone,
                    None => break if self.idle(inbox).await { Pass::End } else { Pass::Config },
                },
                request = cx.next_request() => match request {
                    Some(request) => self.request(bus, watcher.cache(), request),
                    None => break Pass::End,
                },
                notice = cx.next_notice() => match notice {
                    Some(notice) => self.on_notice(notice),
                    None => break Pass::End,
                },
                event = inbox.agent.recv() => if let Some(event) = event {
                    self.on_agent(event, watcher.cache());
                },
                done = inbox.done.recv() => if let Some(done) = done {
                    self.on_done(done);
                },
                _ = inbox.watch.changed() => {}
                _ = inbox.locked.changed() => {}
                changed = inbox.config.changed() => {
                    if changed.is_err() {
                        break Pass::End;
                    }
                    break Pass::Config;
                }
                _ = inbox.rfkill.changed() => {
                    self.radio = hardware::read_radio(&cx.seams);
                    self.sysfs = hardware::has_adapter(&cx.seams);
                }
                _ = async { match deadline { Some(at) => tokio::time::sleep_until(at).await, None => std::future::pending().await } } => {}
            }
            self.reconcile(watcher.cache(), false);
        };
        // Leaving: end our own scan and forget the daemon's objects.
        if let Some(adapter) = self.discovery.adapter().map(str::to_owned) {
            self.send(Action::Stop(adapter));
            self.discovery.lost();
        }
        self.actions = None;
        if let Some(registrar) = self.registrar.take() {
            registrar.abort();
        }
        self.queue.clear();
        self.agent = agent::initial_state(&self.settings);
        *self.agent_owner.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
        if matches!(pass, Pass::Gone) {
            self.unavailable(Unavailable::NotRunning, "");
        }
        pass
    }

    fn send(&self, action: Action) {
        if let Some(actions) = &self.actions {
            let _ = actions.send(action);
        }
    }

    /// Notes what a change says about when a device was last heard of.
    fn on_change(&mut self, change: &Change) {
        let path = change.path().as_str();
        let device = match change {
            Change::Added { interfaces, .. } => interfaces.contains_key(model::DEVICE),
            Change::Properties { interface, .. } => interface == model::DEVICE,
            Change::Removed { .. } => false,
        };
        if device {
            self.seen.touch(path, Instant::now());
        }
        if let Change::Removed { interfaces, .. } = change
            && interfaces.iter().any(|name| name == model::DEVICE)
        {
            self.seen.forget(path);
            self.ops.remove(path);
        }
    }

    fn on_done(&mut self, done: Done) {
        match done {
            Done::Stage { path, op } => {
                self.ops.entry(path).or_default().op = Some(op);
            }
            Done::Finished { path, failed } => {
                // The pairing is over: so is whatever bluetoothd was asking about it.
                self.queue.remove_device(&path);
                let state = self.ops.entry(path.clone()).or_default();
                state.op = None;
                state.failure = failed.as_ref().map(|(_, failure)| failure.clone());
                if let Some((op, failure)) = failed {
                    let name = self
                        .published
                        .devices
                        .values()
                        .find(|(other, _)| *other == path)
                        .map(|(_, device)| device.name.clone())
                        .unwrap_or_else(|| path.clone());
                    self.cx.publish.event(Event::BtAttemptFailed { name, op, failure });
                }
            }
            Done::DiscoveryRefused => self.discovery.start_failed(),
            Done::Agent(state) => self.agent = state,
            Done::PowerFailed(text) => {
                self.cx.publish.event(Event::BtAttemptFailed {
                    name: "Bluetooth".into(),
                    op: BtOp::Idle,
                    failure: BtFailure::Other(text),
                });
            }
        }
    }

    /// The next instant something happens by itself: the grace period or the cap of a scan, a
    /// listed device going stale.
    fn deadline(&self) -> Option<Instant> {
        let stale = self
            .published
            .devices
            .values()
            .filter(|(_, device)| !device.paired && !device.connected)
            .filter_map(|(path, _)| self.seen.expires(path, self.timing.fresh))
            .min();
        [self.discovery.deadline(), stale, self.queue.deadline()]
            .into_iter()
            .flatten()
            .min()
    }

    fn pairing(&self) -> bool {
        self.ops.values().any(|state| state.op == Some(BtOp::Pairing))
    }

    /// Brings discovery and what is published in line with the cache and everything the loop
    /// knows. `snapshot`: send the whole domain (the first time after a load).
    fn reconcile(&mut self, cache: &ObjectCache, snapshot: bool) {
        let now = Instant::now();
        let adapters = model::adapters(cache);
        let devices = model::devices(cache);
        // Prompts nobody answered are rejected; the ones a lock leaves are the user's own.
        self.queue.expire(now);
        let locked = *self.cx.locked.borrow();
        if locked && !self.was_locked {
            self.queue.reject_remote();
        }
        self.was_locked = locked;

        let first_powered = adapters
            .iter()
            .find(|adapter| adapter.powered)
            .map(|adapter| adapter.path.clone());
        let inputs = Inputs {
            watching: self.cx.watch.borrow().contains(WatchSet::BLUETOOTH),
            locked: *self.cx.locked.borrow(),
            adapter: first_powered,
            pairing: self.pairing(),
        };
        for action in self.discovery.step(now, &inputs) {
            if matches!(action, Action::Start(_)) {
                // What BlueZ still believes is in range counts as heard of now.
                for device in devices.iter().filter(|device| device.rssi.is_some()) {
                    self.seen.touch(&device.path, now);
                }
            }
            self.send(action);
        }

        let status = self.status(&adapters);
        let scanning = self.discovery.held();
        let mut next_adapters = BTreeMap::new();
        for adapter in &adapters {
            let id = self.ids.of(&adapter.path);
            next_adapters.insert(id, adapter_object(BtAdapterId(id), adapter));
        }
        let mut next_devices: BTreeMap<u64, (String, BtDevice)> = BTreeMap::new();
        for info in &devices {
            let busy = self
                .ops
                .get(&info.path)
                .is_some_and(|state| state.op.is_some_and(|op| op != BtOp::Idle));
            let listed = info.paired
                || info.connected
                || busy
                || self.queue.has_device(&info.path)
                || (scanning && !info.blocked && self.seen.fresh(&info.path, now, self.timing.fresh));
            if !listed {
                continue;
            }
            let id = self.ids.of(&info.path);
            let adapter = BtAdapterId(self.ids.of(&info.adapter));
            let mut device = self.device_object(BtDeviceId(id), adapter, info);
            if let Some((_, old)) = self.published.devices.get(&id) {
                device = throttle(old, device);
            }
            next_devices.insert(id, (info.path.clone(), device));
        }

        let prompt = self.prompt_object(&devices);
        if snapshot {
            let objects = std::iter::once(Object::BtStatus(status.clone()))
                .chain(prompt.clone().map(Object::BtPrompt))
                .chain(next_adapters.values().cloned().map(Object::BtAdapter))
                .chain(
                    next_devices
                        .values()
                        .map(|(_, device)| Object::BtDevice(device.clone())),
                );
            self.cx.publish.snapshot(Domain::Bluetooth, objects);
        } else {
            if self.published.status.as_ref() != Some(&status) {
                self.cx.publish.upsert(Object::BtStatus(status.clone()));
            }
            for (id, adapter) in &next_adapters {
                if self.published.adapters.get(id) != Some(adapter) {
                    self.cx.publish.upsert(Object::BtAdapter(adapter.clone()));
                }
            }
            for id in self
                .published
                .adapters
                .keys()
                .filter(|id| !next_adapters.contains_key(id))
            {
                self.cx.publish.remove(ObjectRef::BtAdapter(BtAdapterId(*id)));
            }
            for (id, (_, device)) in &next_devices {
                if self.published.devices.get(id).map(|(_, old)| old) != Some(device) {
                    self.cx.publish.upsert(Object::BtDevice(device.clone()));
                }
            }
            for id in self
                .published
                .devices
                .keys()
                .filter(|id| !next_devices.contains_key(id))
            {
                self.cx.publish.remove(ObjectRef::BtDevice(BtDeviceId(*id)));
            }
            if self.published.prompt != prompt {
                if let Some(old) = self
                    .published
                    .prompt
                    .as_ref()
                    .filter(|old| prompt.as_ref().is_none_or(|new| new.id != old.id))
                {
                    self.cx.publish.remove(ObjectRef::BtPrompt(old.id));
                }
                if let Some(new) = &prompt {
                    self.cx.publish.upsert(Object::BtPrompt(new.clone()));
                }
            }
        }
        self.published = Published {
            status: Some(status),
            adapters: next_adapters,
            devices: next_devices,
            prompt,
        };
    }

    /// The prompt that shows, as it is replicated.
    fn prompt_object(&mut self, devices: &[DeviceInfo]) -> Option<BtPrompt> {
        let entry = self.queue.shown()?;
        let device = devices.iter().find(|device| device.path == entry.device);
        let name = device.map_or_else(
            || entry.device.rsplit('/').next().unwrap_or_default().to_owned(),
            |device| device.name.clone(),
        );
        Some(BtPrompt {
            id: entry.id,
            device: BtDeviceId(self.ids.of(&entry.device)),
            name,
            kind: entry.kind.wire(),
            local: entry.local,
            expires_in_s: u16::try_from(self.timing.prompt.as_secs()).unwrap_or(u16::MAX),
        })
    }

    /// A request, a cancellation or a release from bluetoothd.
    fn on_agent(&mut self, event: agent::AgentEvent, cache: &ObjectCache) {
        match event {
            agent::AgentEvent::Incoming(incoming) => {
                let local = self
                    .ops
                    .get(&incoming.device)
                    .is_some_and(|state| state.op == Some(BtOp::Pairing));
                // Unknown to the cache: BlueZ has not announced the device yet; the prompt shows
                // under its path until it does.
                let _ = cache;
                let locked = *self.cx.locked.borrow();
                self.queue.add(Instant::now(), incoming, local, locked);
            }
            agent::AgentEvent::Cancel => {
                self.queue.clear();
            }
            agent::AgentEvent::Released => {
                self.queue.clear();
                self.agent = AgentState::NotRegistered(skarn_panel_proto::panel::AgentWhy::Refused);
            }
        }
    }

    /// A typed PIN or passkey (05 §4.2): it goes into the one reply of the call that waits for it,
    /// or is dropped (and its page zeroed) when that call is gone.
    fn on_notice(&mut self, notice: Notice) {
        if let Notice::PromptSecret {
            prompt: PromptRef::Bt(id),
            secret,
        } = notice
        {
            let wanted = self.queue.get(id).is_some_and(|entry| entry.kind.wants_secret());
            if wanted {
                self.queue.decide(id, agent::Decision::Secret(secret));
            } else {
                // Said without its content (05 §4.2); the page is zeroed as `secret` drops.
                tracing::debug!("a typed secret for a Bluetooth prompt that is gone is dropped");
            }
        }
    }

    fn device_object(&self, id: BtDeviceId, adapter: BtAdapterId, info: &DeviceInfo) -> BtDevice {
        let state = self.ops.get(&info.path).cloned().unwrap_or_default();
        BtDevice {
            id,
            adapter,
            address: info.address.clone(),
            name: info.name.clone(),
            named: info.named,
            kind: info.kind,
            paired: info.paired,
            trusted: info.trusted,
            blocked: info.blocked,
            connected: info.connected,
            rssi: info.rssi,
            battery: info.battery,
            profiles: info.profiles,
            op: state.op.unwrap_or(BtOp::Idle),
            // A device that connected has no failure to show.
            failure: if info.connected { None } else { state.failure },
        }
    }

    fn request(&mut self, bus: &Connection, cache: &ObjectCache, request: Request) {
        let Request { body, reply } = request;
        let ok = |reply: super::Responder| reply.send(Ok(Answer::Ok));
        match body {
            Req::BtSetPowered { on } => {
                let adapters: Vec<String> = model::adapters(cache).into_iter().map(|adapter| adapter.path).collect();
                if adapters.is_empty() {
                    return reply.send(Err(Failure::Gone));
                }
                if on && self.radio.rfkill == skarn_panel_proto::panel::BtRfkill::HardBlocked {
                    return reply.send(Err(Failure::Denied));
                }
                ok(reply);
                tokio::spawn(requests::power(
                    bus.clone(),
                    self.done_tx.clone(),
                    super::rfkill::path(&self.cx.seams),
                    adapters,
                    on,
                ));
            }
            Req::BtScan { on } => {
                ok(reply);
                if on {
                    self.discovery.rescan();
                } else if let Some(action) = self.discovery.pause() {
                    self.send(action);
                }
            }
            Req::BtConnect { device } | Req::BtPair { device } => {
                let pair_request = matches!(body, Req::BtPair { .. });
                let Some(info) = self.lookup(cache, device.0) else {
                    return reply.send(Err(Failure::Gone));
                };
                if self.busy(&info.path) {
                    return reply.send(Err(Failure::Busy));
                }
                let needs_pairing = !info.paired;
                if needs_pairing && *self.cx.locked.borrow() {
                    // No pairing on a locked screen (05 §2.5).
                    return reply.send(Err(Failure::Denied));
                }
                if pair_request && info.paired && info.connected {
                    return ok(reply);
                }
                let op = if needs_pairing { BtOp::Pairing } else { BtOp::Connecting };
                self.begin(&info.path, op);
                ok(reply);
                tokio::spawn(requests::pair_connect(
                    bus.clone(),
                    self.done_tx.clone(),
                    info.path,
                    needs_pairing,
                    true,
                ));
            }
            Req::BtDisconnect { device } => {
                let Some(info) = self.lookup(cache, device.0) else {
                    return reply.send(Err(Failure::Gone));
                };
                if self.busy(&info.path) {
                    return reply.send(Err(Failure::Busy));
                }
                self.begin(&info.path, BtOp::Disconnecting);
                ok(reply);
                tokio::spawn(requests::disconnect(bus.clone(), self.done_tx.clone(), info.path));
            }
            Req::BtForget { device } => {
                let Some(info) = self.lookup(cache, device.0) else {
                    return reply.send(Err(Failure::Gone));
                };
                if self.busy(&info.path) {
                    return reply.send(Err(Failure::Busy));
                }
                self.begin(&info.path, BtOp::Forgetting);
                ok(reply);
                tokio::spawn(requests::forget(
                    bus.clone(),
                    self.done_tx.clone(),
                    info.adapter,
                    info.path,
                ));
            }
            Req::BtSetTrusted { device, trusted } => {
                let Some(info) = self.lookup(cache, device.0) else {
                    return reply.send(Err(Failure::Gone));
                };
                ok(reply);
                tokio::spawn(requests::set_trusted(bus.clone(), info.path, trusted));
            }
            Req::BtCancelPairing { device } => {
                let Some(info) = self.lookup(cache, device.0) else {
                    return reply.send(Err(Failure::Gone));
                };
                ok(reply);
                tokio::spawn(requests::cancel_pairing(bus.clone(), info.path));
            }
            Req::PromptDecision {
                prompt: PromptRef::Bt(id),
                accept,
                trust,
            } => {
                let Some(entry) = self.queue.get(id) else {
                    return reply.send(Err(Failure::Gone));
                };
                let device = entry.device.clone();
                let (held, wants_secret) = (entry.kind.held(), entry.kind.wants_secret());
                if wants_secret && accept {
                    // The PIN or the passkey comes as a secret, never as a decision.
                    return reply.send(Err(Failure::Invalid("this prompt wants typed text".into())));
                }
                ok(reply);
                if held {
                    let decision = if accept && !wants_secret {
                        agent::Decision::Accept { trust }
                    } else {
                        agent::Decision::Reject
                    };
                    self.queue.decide(id, decision);
                } else {
                    // A code the user was shown: closing it cancels the pairing it belongs to.
                    self.queue.remove(id);
                    if !accept {
                        tokio::spawn(requests::cancel_pairing(bus.clone(), device));
                    }
                }
            }
            Req::PromptDecision { .. } => reply.send(Err(Failure::Gone)),
            _ => reply.send(Err(Failure::Unavailable(Service::Bluetooth))),
        }
    }

    fn lookup(&self, cache: &ObjectCache, id: u64) -> Option<DeviceInfo> {
        let path = self.ids.path(id)?;
        model::devices(cache).into_iter().find(|device| device.path == path)
    }

    fn busy(&self, path: &str) -> bool {
        self.ops.get(path).is_some_and(|state| state.op.is_some())
    }

    /// Starts an operation: the failure of the one before is forgotten.
    fn begin(&mut self, path: &str, op: BtOp) {
        let state = self.ops.entry(path.to_owned()).or_default();
        state.op = Some(op);
        state.failure = None;
    }
}

fn adapter_object(id: BtAdapterId, adapter: &AdapterInfo) -> BtAdapter {
    BtAdapter {
        id,
        name: adapter.name.clone(),
        address: adapter.address.clone(),
        hci: adapter.hci.clone(),
        powered: adapter.powered,
        discovering: adapter.discovering,
        pairable: adapter.pairable,
        discoverable: adapter.discoverable,
    }
}

/// The device to publish: `new`, unless only its RSSI moved, and by less than [`RSSI_STEP`].
pub fn throttle(old: &BtDevice, new: BtDevice) -> BtDevice {
    let (Some(before), Some(after)) = (old.rssi, new.rssi) else {
        return new;
    };
    if (before - after).abs() >= RSSI_STEP {
        return new;
    }
    let mut same = new.clone();
    same.rssi = old.rssi;
    if same == *old { old.clone() } else { new }
}

/// The unique name of the current owner of `org.bluez`.
async fn name_owner(bus: &Connection) -> Option<String> {
    let dbus = zbus::fdo::DBusProxy::new(bus).await.ok()?;
    let name = zbus::names::BusName::try_from(NAME).ok()?;
    dbus.get_name_owner(name).await.ok().map(|owner| owner.to_string())
}

#[cfg(test)]
mod tests {
    use skarn_panel_proto::panel::{BtKind, BtProfiles};

    use super::*;

    fn device(rssi: Option<i16>) -> BtDevice {
        BtDevice {
            id: BtDeviceId(1),
            adapter: BtAdapterId(1),
            address: "AA:BB:CC:DD:EE:FF".into(),
            name: "Speaker".into(),
            named: true,
            kind: BtKind::AudioVideo,
            paired: false,
            trusted: false,
            blocked: false,
            connected: false,
            rssi,
            battery: None,
            profiles: BtProfiles::empty(),
            op: BtOp::Idle,
            failure: None,
        }
    }

    #[test]
    fn an_rssi_that_barely_moves_is_not_published_again() {
        let old = device(Some(-60));
        assert_eq!(throttle(&old, device(Some(-63))), old);
        assert_eq!(throttle(&old, device(Some(-56))), old);
        assert_eq!(throttle(&old, device(Some(-65))).rssi, Some(-65), "5 dB is a move");
        assert_eq!(throttle(&old, device(Some(-55))).rssi, Some(-55));
        // Coming into and going out of range always counts.
        assert_eq!(throttle(&old, device(None)).rssi, None);
        assert_eq!(throttle(&device(None), device(Some(-60))).rssi, Some(-60));
    }

    #[test]
    fn another_change_is_published_with_the_new_rssi() {
        let old = device(Some(-60));
        let mut new = device(Some(-61));
        new.connected = true;
        assert_eq!(throttle(&old, new.clone()), new);
    }

    #[test]
    fn ids_are_stable_and_never_reused() {
        let mut ids = Ids::default();
        let (a, b) = (ids.of("/a"), ids.of("/b"));
        assert_ne!(a, b);
        assert_eq!(ids.of("/a"), a);
        assert_eq!(ids.path(b), Some("/b"));
        assert_eq!(ids.path(99), None);
    }
}
