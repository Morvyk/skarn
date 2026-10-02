//! Audio (01 §6.3.5, §7.3.6): PipeWire's sinks, sources, streams and cards as the mixer shows
//! them, and the mixer's changes written back the way WirePlumber's own mixer writes them.
//!
//! **Threads.** pipewire-rs objects are not `Send`, so PipeWire runs on a thread of its own,
//! `panel-pw` (01 §7.2), with its main loop; the service's task on the runtime talks to it
//! through a `pipewire::channel` (requests in, each with its [`Responder`]) and a tokio channel
//! ([`FromPw`] out). The thread keeps the whole picture ([`Model`]): after every PipeWire event it
//! rebuilds the domain's objects and sends only those that changed, and the publisher coalesces
//! them to at most 30 Hz ([`crate::publisher::AUDIO_TICK`]).
//!
//! **Ids** are `object.serial`, which PipeWire never reuses, not the global ids it does reuse; a
//! node's `node.name` is the defaults' key.
//!
//! **Volumes** travel on the cubic scale of pavucontrol and wpctl (the linear volume's cube
//! root), the loudest channel's, so that the balance survives: a change scales every channel by
//! one factor. A node backed by a card (`card.profile.device`) is set through its card's `Route`,
//! anything else through its own `Props`, exactly as wireplumber's mixer-api branches
//! (`module-mixer-api.c:192-227, 505-522`).
//!
//! **A stream's application** (contract A29): its pid comes from its client, because a
//! pipewire-pulse client's `pipewire.sec.pid` is the pulse daemon's; see [`stream_pid`].
//!
//! **Without PipeWire** the service is `Unavailable { NoPipeWire }` with an empty domain, and it
//! tries again every [`RECONNECT_DELAY`]; a daemon that goes away (PipeWire restarts with the
//! session) is noticed at once by the connection's `EPIPE`.

pub mod pods;

use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap};
use std::rc::{Rc, Weak};
use std::time::Duration;

use pipewire as pw;
use pw::properties::properties;
use pw::spa::param::ParamType;
use pw::types::ObjectType;
use skarn_panel_proto::common::{Unavailable, bounds};
use skarn_panel_proto::panel::{
    Answer, AudioDefaults, AudioDevice, AudioNode, Availability, DeviceId, Domain, Failure, MAX_VOLUME, NodeId,
    NodeKind, Object, ObjectRef, Profile, Req, Service, ServiceState, StreamApp,
};
use tokio::sync::mpsc;

use self::pods::{ProfileParam, Route, RouteDirection, Volumes};
use super::{Request, ServiceCx, ServiceSpec};

/// How long the service waits before it tries PipeWire again. 01 §7.3.6 says every 5 s; a
/// shorter wait keeps the recovery after a PipeWire restart within the 5 s the package promises
/// (01 §14.2 HLP.6), and a refused connection costs nothing.
pub const RECONNECT_DELAY: Duration = Duration::from_secs(2);

/// How long a connected daemon may take to describe its graph before the connection counts as
/// failed: a hung daemon must not leave the service neither ready nor unavailable.
pub const CONNECT_PATIENCE: Duration = Duration::from_secs(5);

/// The PipeWire thread's name (01 §7.2).
pub const THREAD: &str = "panel-pw";

/// How many ancestors of a stream's process are listed after it (01 §6.3.5).
pub const MAX_ANCESTORS: usize = bounds::PIDS - 1;

/// The `default` metadata's keys: the mixer writes the configured defaults (as `wpctl
/// set-default` does) and reads the effective ones the session manager decides, else the
/// configured ones.
const CONFIGURED_SINK: &str = "default.configured.audio.sink";
const CONFIGURED_SOURCE: &str = "default.configured.audio.source";
const DEFAULT_SINK: &str = "default.audio.sink";
const DEFAULT_SOURCE: &str = "default.audio.source";

/// The audio service on the daemon the environment names (`PIPEWIRE_REMOTE`, else `pipewire-0`
/// in `PIPEWIRE_RUNTIME_DIR` or `XDG_RUNTIME_DIR`, as libpipewire decides).
pub fn spec() -> ServiceSpec {
    spec_for(None)
}

/// The audio service on the daemon `remote` (a socket name in the runtime directory, or an
/// absolute path): the tests' private one.
pub fn spec_for(remote: Option<String>) -> ServiceSpec {
    ServiceSpec::new(Service::Audio, Some(Domain::Audio), move |cx| run(cx, remote.clone()))
}

// ---------------------------------------------------------------------------------------------
// The service's task
// ---------------------------------------------------------------------------------------------

/// What the PipeWire thread tells the service.
#[derive(Debug)]
enum FromPw {
    /// Connected, and the whole domain as it stands.
    Snapshot(Vec<Object>),
    Upsert(Box<Object>),
    Remove(ObjectRef),
    /// The connection failed or was lost, and why; the thread is ending.
    Ended(String),
}

/// What the service tells the PipeWire thread.
enum Command {
    Request(Request),
    Quit,
}

/// How a connection ended.
enum End {
    /// PipeWire could not be reached or went away.
    Lost(String),
    /// The helper is ending.
    Stop,
}

/// Tells the PipeWire thread to end when the service's task ends, however it ends (a panic, the
/// runtime shutting down).
struct QuitOnDrop(pw::channel::Sender<Command>);

impl Drop for QuitOnDrop {
    fn drop(&mut self) {
        let _ = self.0.send(Command::Quit);
    }
}

async fn run(cx: ServiceCx, remote: Option<String>) {
    // Whether `Unavailable` and the empty domain were reported since the last connection, so a
    // PipeWire that stays away costs Skarn one message, not one per attempt.
    let mut reported = false;
    loop {
        match session(&cx, remote.clone(), &mut reported).await {
            End::Stop => return,
            End::Lost(detail) => {
                if !reported {
                    tracing::warn!("audio: {detail}; trying again every {RECONNECT_DELAY:?}");
                    cx.status(ServiceState::Unavailable {
                        reason: Unavailable::NoPipeWire,
                        detail,
                    });
                    cx.publish.snapshot(Domain::Audio, []);
                    reported = true;
                } else {
                    tracing::debug!("audio: {detail}");
                }
            }
        }
        let wait = tokio::time::sleep(RECONNECT_DELAY);
        tokio::pin!(wait);
        loop {
            tokio::select! {
                _ = &mut wait => break,
                request = cx.next_request() => match request {
                    Some(request) => request.reply.send(Err(Failure::Unavailable(Service::Audio))),
                    None => return,
                },
            }
        }
    }
}

/// One connection: starts the PipeWire thread and relays between it and Skarn until it ends.
async fn session(cx: &ServiceCx, remote: Option<String>, reported: &mut bool) -> End {
    let (events_tx, mut events) = mpsc::unbounded_channel();
    let (commands, commands_rx) = pw::channel::channel();
    let thread = crate::spawn_thread(THREAD, move || {
        if let Err(detail) = pw_thread(remote, events_tx.clone(), commands_rx) {
            let _ = events_tx.send(FromPw::Ended(detail));
        }
    });
    if let Err(err) = thread {
        return End::Lost(format!("cannot start the PipeWire thread: {err}"));
    }
    let _quit = QuitOnDrop(commands.clone());
    let mut connected = false;
    let patience = tokio::time::sleep(CONNECT_PATIENCE);
    tokio::pin!(patience);
    loop {
        tokio::select! {
            _ = &mut patience, if !connected => {
                return End::Lost(format!("PipeWire did not describe its graph within {CONNECT_PATIENCE:?}"));
            }
            event = events.recv() => match event {
                Some(FromPw::Snapshot(objects)) => {
                    tracing::info!("audio: connected to PipeWire ({} objects)", objects.len());
                    cx.publish.snapshot(Domain::Audio, objects);
                    cx.status(ServiceState::Ready);
                    connected = true;
                    *reported = false;
                }
                Some(FromPw::Upsert(object)) => cx.publish.upsert(*object),
                Some(FromPw::Remove(reference)) => cx.publish.remove(reference),
                Some(FromPw::Ended(detail)) => return End::Lost(detail),
                None => return End::Lost("the PipeWire thread ended".into()),
            },
            request = cx.next_request() => match request {
                Some(request) if connected => {
                    if let Err(Command::Request(unsent)) = commands.send(Command::Request(request)) {
                        unsent.reply.send(Err(Failure::Unavailable(Service::Audio)));
                    }
                }
                Some(request) => request.reply.send(Err(Failure::Unavailable(Service::Audio))),
                None => return End::Stop,
            },
        }
    }
}

// ---------------------------------------------------------------------------------------------
// The PipeWire thread
// ---------------------------------------------------------------------------------------------

/// The thread's body: connects, keeps the model until the daemon goes away or the service says
/// `Quit`. An error return means the connection could not be made.
fn pw_thread(
    remote: Option<String>,
    events: mpsc::UnboundedSender<FromPw>,
    commands: pw::channel::Receiver<Command>,
) -> Result<(), String> {
    pw::init();
    let mainloop = pw::main_loop::MainLoopRc::new(None).map_err(|err| format!("no PipeWire loop: {err}"))?;
    let context = pw::context::ContextRc::new(&mainloop, None).map_err(|err| format!("no PipeWire context: {err}"))?;
    let remote_props = remote.as_deref().map(|remote| {
        properties! {
            *pw::keys::REMOTE_NAME => remote,
        }
    });
    let core = context
        .connect_rc(remote_props)
        .map_err(|err| format!("cannot connect to PipeWire: {err}"))?;
    let registry = core
        .get_registry_rc()
        .map_err(|err| format!("no PipeWire registry: {err}"))?;
    let model = Rc::new(RefCell::new(Model::new(events.clone(), registry.clone())));

    let _core_listener = core
        .add_listener_local()
        .error({
            let mainloop = mainloop.clone();
            let events = events.clone();
            move |id, _seq, res, message| {
                if id == pw::core::PW_ID_CORE && res == -libc::EPIPE {
                    let _ = events.send(FromPw::Ended("the PipeWire daemon went away".into()));
                    mainloop.quit();
                } else {
                    tracing::warn!("audio: PipeWire reports an error on object {id}: {message} ({res})");
                }
            }
        })
        .done({
            let model = Rc::downgrade(&model);
            let core = core.clone();
            move |id, seq| {
                if id != pw::core::PW_ID_CORE {
                    return;
                }
                with(&model, |model| {
                    if model.sync != Some(seq) {
                        return;
                    }
                    model.sync = None;
                    // The first round trip brought the globals and the binds went out; the
                    // second brings what the binds asked for (infos, params). Then the domain is
                    // whole.
                    if model.round_trips < 1 {
                        model.round_trips += 1;
                        model.sync = core.sync(0).ok();
                    } else {
                        model.go_ready();
                    }
                });
            }
        })
        .register();

    let _registry_listener = registry
        .add_listener_local()
        .global({
            let model = Rc::downgrade(&model);
            move |global| {
                let weak = model.clone();
                with(&model, |model| model.add_global(global, &weak));
            }
        })
        .global_remove({
            let model = Rc::downgrade(&model);
            move |id| with(&model, |model| model.remove_global(id))
        })
        .register();

    model.borrow_mut().sync = Some(core.sync(0).map_err(|err| format!("PipeWire does not answer: {err}"))?);

    let _commands = commands.attach(mainloop.loop_(), {
        let model = Rc::downgrade(&model);
        let mainloop = mainloop.clone();
        move |command| match command {
            Command::Quit => mainloop.quit(),
            Command::Request(request) => with(&model, |model| model.handle(request)),
        }
    });

    mainloop.run();
    // The proxies and their listeners go while the connection they belong to still exists.
    model.borrow_mut().clear();
    Ok(())
}

/// Runs `f` on the model, if it still exists and nothing else holds it.
fn with(model: &Weak<RefCell<Model>>, f: impl FnOnce(&mut Model)) {
    let Some(model) = model.upgrade() else {
        return;
    };
    let Ok(mut model) = model.try_borrow_mut() else {
        tracing::warn!("audio: a PipeWire event arrived while the model was busy; it is dropped");
        return;
    };
    f(&mut model);
}

// ---------------------------------------------------------------------------------------------
// The model
// ---------------------------------------------------------------------------------------------

/// A PipeWire object's properties.
pub type Props = HashMap<String, String>;

fn dict(dict: &pw::spa::utils::dict::DictRef) -> Props {
    dict.iter()
        .map(|(key, value)| (key.to_owned(), value.to_owned()))
        .collect()
}

/// A node the mixer shows.
struct NodeEntry {
    serial: u64,
    kind: NodeKind,
    proxy: pw::node::Node,
    _listener: pw::node::NodeListener,
    /// The registry's properties, then the full ones from the node's info.
    props: Props,
    running: bool,
    volumes: Volumes,
    /// The stream's resolved pid and the list it gave, walked once per pid.
    pids: Option<(u32, Vec<u32>)>,
}

/// A sound card.
struct DeviceEntry {
    serial: u64,
    proxy: pw::device::Device,
    _listener: pw::device::DeviceListener,
    props: Props,
    card: CardParams,
}

/// What a card's params say: `EnumProfile`, `Profile` and `Route` (apart from the proxy, so the
/// tests can feed it the pods PipeWire sends).
#[derive(Default)]
struct CardParams {
    /// `EnumProfile`, by index.
    profiles: BTreeMap<u32, ProfileParam>,
    /// The `Profile`'s index.
    active: Option<u32>,
    /// The active routes (`Route`), by card device.
    routes: BTreeMap<i32, Route>,
}

struct ClientEntry {
    _proxy: pw::client::Client,
    _listener: pw::client::ClientListener,
    props: Props,
}

/// The `default` metadata.
struct MetadataEntry {
    id: u32,
    proxy: pw::metadata::Metadata,
    _listener: pw::metadata::MetadataListener,
}

/// What the domain holds, by the key its objects are replaced under.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Key {
    Node(u64),
    Device(u64),
    Defaults,
}

impl Key {
    fn reference(self) -> Option<ObjectRef> {
        match self {
            Key::Node(serial) => Some(ObjectRef::AudioNode(NodeId(serial))),
            Key::Device(serial) => Some(ObjectRef::AudioDevice(DeviceId(serial))),
            Key::Defaults => None,
        }
    }
}

/// Everything the PipeWire thread knows, by global id, and what it last sent.
struct Model {
    events: mpsc::UnboundedSender<FromPw>,
    registry: pw::registry::RegistryRc,
    /// The round trip awaited before the snapshot, and how many were done.
    sync: Option<pw::spa::utils::result::AsyncSeq>,
    round_trips: u8,
    /// The snapshot went out: changes go out as they happen.
    ready: bool,
    nodes: HashMap<u32, NodeEntry>,
    devices: HashMap<u32, DeviceEntry>,
    clients: HashMap<u32, ClientEntry>,
    /// Links: output node, input node (global ids).
    links: HashMap<u32, (u32, u32)>,
    metadata: Option<MetadataEntry>,
    /// The `default` metadata's keys (subject 0) and the node names they hold.
    defaults: HashMap<String, String>,
    sent: BTreeMap<Key, Object>,
}

impl Model {
    fn new(events: mpsc::UnboundedSender<FromPw>, registry: pw::registry::RegistryRc) -> Model {
        Model {
            events,
            registry,
            sync: None,
            round_trips: 0,
            ready: false,
            nodes: HashMap::new(),
            devices: HashMap::new(),
            clients: HashMap::new(),
            links: HashMap::new(),
            metadata: None,
            defaults: HashMap::new(),
            sent: BTreeMap::new(),
        }
    }

    /// Drops every proxy and listener.
    fn clear(&mut self) {
        self.nodes.clear();
        self.devices.clear();
        self.clients.clear();
        self.metadata = None;
    }

    fn add_global(
        &mut self,
        global: &pw::registry::GlobalObject<&pw::spa::utils::dict::DictRef>,
        me: &Weak<RefCell<Model>>,
    ) {
        let props = global.props.map(dict).unwrap_or_default();
        let serial = props
            .get(*pw::keys::OBJECT_SERIAL)
            .and_then(|serial| serial.parse().ok())
            .unwrap_or(u64::from(global.id));
        let id = global.id;
        match global.type_ {
            ObjectType::Node => {
                let Some(kind) = props.get(*pw::keys::MEDIA_CLASS).and_then(|class| node_kind(class)) else {
                    return;
                };
                let proxy: pw::node::Node = match self.registry.bind(global) {
                    Ok(proxy) => proxy,
                    Err(err) => return tracing::warn!("audio: cannot bind node {id}: {err}"),
                };
                let listener = proxy
                    .add_listener_local()
                    .info({
                        let me = me.clone();
                        move |info| {
                            with(&me, |model| {
                                if let Some(node) = model.nodes.get_mut(&id) {
                                    // An info carries the properties only when they changed.
                                    let changed = info.change_mask().contains(pw::node::NodeChangeMask::PROPS);
                                    if let Some(props) = info.props().filter(|_| changed) {
                                        node.props = dict(props);
                                    }
                                    node.running = matches!(info.state(), pw::node::NodeState::Running);
                                }
                                model.flush();
                            })
                        }
                    })
                    .param({
                        let me = me.clone();
                        move |_seq, param, _index, _next, pod| {
                            if param != ParamType::Props {
                                return;
                            }
                            with(&me, |model| {
                                if let (Some(node), Some(volumes)) =
                                    (model.nodes.get_mut(&id), pod.and_then(pods::parse_props))
                                {
                                    node.volumes.merge(volumes);
                                }
                                model.flush();
                            })
                        }
                    })
                    .register();
                proxy.subscribe_params(&[ParamType::Props]);
                self.nodes.insert(
                    id,
                    NodeEntry {
                        serial,
                        kind,
                        proxy,
                        _listener: listener,
                        props,
                        running: false,
                        volumes: Volumes::default(),
                        pids: None,
                    },
                );
            }
            ObjectType::Device => {
                if props.get(*pw::keys::MEDIA_CLASS).map(String::as_str) != Some("Audio/Device") {
                    return;
                }
                let proxy: pw::device::Device = match self.registry.bind(global) {
                    Ok(proxy) => proxy,
                    Err(err) => return tracing::warn!("audio: cannot bind device {id}: {err}"),
                };
                let listener = proxy
                    .add_listener_local()
                    .info({
                        let me = me.clone();
                        move |info| {
                            with(&me, |model| {
                                let changed = info.change_mask().contains(pw::device::DeviceChangeMask::PROPS);
                                let props = info.props().filter(|_| changed);
                                if let (Some(device), Some(props)) = (model.devices.get_mut(&id), props) {
                                    device.props = dict(props);
                                }
                                model.flush();
                            })
                        }
                    })
                    .param({
                        let me = me.clone();
                        move |_seq, param, _index, _next, pod| {
                            with(&me, |model| {
                                if let (Some(device), Some(pod)) = (model.devices.get_mut(&id), pod) {
                                    device.card.param(param, pod);
                                }
                                model.flush();
                            })
                        }
                    })
                    .register();
                proxy.subscribe_params(&[ParamType::EnumProfile, ParamType::Profile, ParamType::Route]);
                self.devices.insert(
                    id,
                    DeviceEntry {
                        serial,
                        proxy,
                        _listener: listener,
                        props,
                        card: CardParams::default(),
                    },
                );
            }
            ObjectType::Client => {
                let proxy: pw::client::Client = match self.registry.bind(global) {
                    Ok(proxy) => proxy,
                    Err(err) => return tracing::warn!("audio: cannot bind client {id}: {err}"),
                };
                let listener = proxy
                    .add_listener_local()
                    .info({
                        let me = me.clone();
                        move |info| {
                            with(&me, |model| {
                                let changed = info.change_mask().contains(pw::client::ClientChangeMask::PROPS);
                                let props = info.props().filter(|_| changed);
                                if let (Some(client), Some(props)) = (model.clients.get_mut(&id), props) {
                                    client.props = dict(props);
                                }
                                model.flush();
                            })
                        }
                    })
                    .register();
                self.clients.insert(
                    id,
                    ClientEntry {
                        _proxy: proxy,
                        _listener: listener,
                        props,
                    },
                );
            }
            ObjectType::Link => {
                let node = |key: &str| props.get(key).and_then(|node| node.parse().ok());
                if let (Some(output), Some(input)) = (node("link.output.node"), node("link.input.node")) {
                    self.links.insert(id, (output, input));
                    self.flush();
                }
            }
            ObjectType::Metadata => {
                if props.get("metadata.name").map(String::as_str) != Some("default") {
                    return;
                }
                let proxy: pw::metadata::Metadata = match self.registry.bind(global) {
                    Ok(proxy) => proxy,
                    Err(err) => return tracing::warn!("audio: cannot bind the default metadata: {err}"),
                };
                let listener = proxy
                    .add_listener_local()
                    .property({
                        let me = me.clone();
                        move |subject, key, _type, value| {
                            with(&me, |model| {
                                model.metadata_property(subject, key, value);
                                model.flush();
                            });
                            0
                        }
                    })
                    .register();
                self.defaults.clear();
                self.metadata = Some(MetadataEntry {
                    id,
                    proxy,
                    _listener: listener,
                });
            }
            _ => {}
        }
    }

    fn remove_global(&mut self, id: u32) {
        self.nodes.remove(&id);
        self.devices.remove(&id);
        self.clients.remove(&id);
        self.links.remove(&id);
        if self.metadata.as_ref().is_some_and(|metadata| metadata.id == id) {
            self.metadata = None;
            self.defaults.clear();
        }
        self.flush();
    }

    /// One property of the `default` metadata changed: a `None` key clears them all, a `None`
    /// value removes the key.
    fn metadata_property(&mut self, subject: u32, key: Option<&str>, value: Option<&str>) {
        if subject != pw::core::PW_ID_CORE {
            return;
        }
        match (key, value) {
            (None, _) => self.defaults.clear(),
            (Some(key), None) => {
                self.defaults.remove(key);
            }
            (Some(key), Some(value)) => match default_name(value) {
                Some(name) => {
                    self.defaults.insert(key.to_owned(), name);
                }
                None => {
                    self.defaults.remove(key);
                }
            },
        }
    }

    /// The first snapshot, once the connection's first two round trips are over.
    fn go_ready(&mut self) {
        self.ready = true;
        self.sent = self.objects();
        let _ = self
            .events
            .send(FromPw::Snapshot(self.sent.values().cloned().collect()));
    }

    /// Sends what changed since the last time.
    fn flush(&mut self) {
        if !self.ready {
            return;
        }
        let now = self.objects();
        for (key, object) in &now {
            if self.sent.get(key) != Some(object) {
                let _ = self.events.send(FromPw::Upsert(Box::new(object.clone())));
            }
        }
        for key in self.sent.keys().filter(|key| !now.contains_key(key)) {
            if let Some(reference) = key.reference() {
                let _ = self.events.send(FromPw::Remove(reference));
            }
        }
        self.sent = now;
    }

    /// The domain as it stands.
    fn objects(&mut self) -> BTreeMap<Key, Object> {
        self.walk_pids();
        let mut objects = BTreeMap::new();
        let mut nodes: Vec<(&u32, &NodeEntry)> = self.nodes.iter().filter(|(_, node)| shown(node)).collect();
        nodes.sort_by_key(|(_, node)| node.serial);
        for (&id, node) in nodes.into_iter().take(bounds::AUDIO_NODES) {
            objects.insert(Key::Node(node.serial), Object::AudioNode(self.audio_node(id, node)));
        }
        let mut devices: Vec<&DeviceEntry> = self.devices.values().collect();
        devices.sort_by_key(|device| device.serial);
        for device in devices.into_iter().take(bounds::AUDIO_DEVICES) {
            objects.insert(Key::Device(device.serial), Object::AudioDevice(device.audio_device()));
        }
        let defaults = |effective: &str, configured: &str, kind: NodeKind| {
            let name = self.defaults.get(effective).or_else(|| self.defaults.get(configured))?;
            self.nodes
                .values()
                .filter(|node| node.kind == kind && shown(node))
                .find(|node| node.props.get(*pw::keys::NODE_NAME) == Some(name))
                .map(|node| NodeId(node.serial))
        };
        objects.insert(
            Key::Defaults,
            Object::AudioDefaults(AudioDefaults {
                sink: defaults(DEFAULT_SINK, CONFIGURED_SINK, NodeKind::Sink),
                source: defaults(DEFAULT_SOURCE, CONFIGURED_SOURCE, NodeKind::Source),
            }),
        );
        objects
    }

    /// Resolves each stream's pid (contract A29) and walks its ancestors when the pid is new.
    fn walk_pids(&mut self) {
        for node in self.nodes.values_mut() {
            if !matches!(node.kind, NodeKind::Playback | NodeKind::Capture) {
                continue;
            }
            let client = client_of(&node.props).and_then(|client| self.clients.get(&client));
            let pid = stream_pid(client.map(|client| &client.props), &node.props);
            match pid {
                Some(pid) if node.pids.as_ref().is_none_or(|(known, _)| *known != pid) => {
                    node.pids = Some((pid, with_ancestors(pid, parent_pid)));
                }
                Some(_) => {}
                None => node.pids = None,
            }
        }
    }

    fn audio_node(&self, id: u32, node: &NodeEntry) -> AudioNode {
        let props = &node.props;
        let client = client_of(props)
            .and_then(|client| self.clients.get(&client))
            .map(|client| &client.props);
        let get = |key: &str| props.get(key).filter(|value| !value.is_empty()).map(String::as_str);
        let from_client = |key: &str| {
            get(key).or_else(|| {
                client
                    .and_then(|client| client.get(key))
                    .filter(|value| !value.is_empty())
                    .map(String::as_str)
            })
        };
        let name = get(*pw::keys::NODE_NAME).map_or_else(|| format!("node-{}", node.serial), clip);
        let stream = matches!(node.kind, NodeKind::Playback | NodeKind::Capture);
        let device = self.device_of(node);
        let description = get(*pw::keys::NODE_DESCRIPTION)
            .or_else(|| get(*pw::keys::NODE_NICK))
            .or_else(|| stream.then(|| from_client(*pw::keys::APP_NAME)).flatten())
            .map_or_else(|| name.clone(), clip);
        let icon_name = get("device.icon-name")
            .or_else(|| device.and_then(|(device, _)| device.props.get("device.icon-name").map(String::as_str)))
            .or_else(|| from_client("application.icon-name"))
            .map(clip);
        let volumes = self.volumes_of(node);
        let linear = volumes.linear();
        let loudest = linear
            .iter()
            .copied()
            .fold(None, |max: Option<f32>, v| Some(max.map_or(v, |max| max.max(v))));
        let target = match node.kind {
            NodeKind::Playback => self
                .links
                .values()
                .find(|(output, _)| *output == id)
                .map(|(_, input)| *input),
            NodeKind::Capture => self
                .links
                .values()
                .find(|(_, input)| *input == id)
                .map(|(output, _)| *output),
            NodeKind::Sink | NodeKind::Source => None,
        }
        .and_then(|other| self.nodes.get(&other))
        .map(|other| NodeId(other.serial));
        let app = stream.then(|| StreamApp {
            name: from_client(*pw::keys::APP_NAME).map_or_else(|| description.clone(), clip),
            binary: from_client(*pw::keys::APP_PROCESS_BINARY).map(clip),
            pids: node.pids.as_ref().map(|(_, pids)| pids.clone()).unwrap_or_default(),
            app_id: client
                .and_then(|client| client.get("pipewire.access.portal.app_id"))
                .filter(|id| !id.is_empty())
                .map(String::as_str)
                .or_else(|| from_client("application.id"))
                .map(clip),
            media_name: get(*pw::keys::MEDIA_NAME).map(clip),
        });
        AudioNode {
            id: NodeId(node.serial),
            kind: node.kind,
            name,
            description,
            icon_name,
            // PipeWire's own default until the node's `Props` arrive.
            volume: loudest.map_or(1.0, to_cubic),
            mute: volumes.mute.unwrap_or(false),
            device: device.map(|(device, _)| DeviceId(device.serial)),
            target,
            running: node.running,
            app,
        }
    }

    /// The card a sink or source is backed by, and its card device (`card.profile.device`).
    fn device_of(&self, node: &NodeEntry) -> Option<(&DeviceEntry, Option<i32>)> {
        if !matches!(node.kind, NodeKind::Sink | NodeKind::Source) {
            return None;
        }
        let device = node.props.get(*pw::keys::DEVICE_ID)?.parse::<u32>().ok()?;
        let device = self.devices.get(&device)?;
        let card_device = node
            .props
            .get("card.profile.device")
            .and_then(|index| index.parse().ok());
        Some((device, card_device))
    }

    /// The route a card-backed node's volume lives in: its card device's active route in the
    /// node's direction.
    fn route_of(&self, node: &NodeEntry) -> Option<(&DeviceEntry, &Route, i32)> {
        let (device, card_device) = self.device_of(node)?;
        let card_device = card_device?;
        let route = device.card.routes.get(&card_device)?;
        let direction = match node.kind {
            NodeKind::Sink => RouteDirection::Output,
            _ => RouteDirection::Input,
        };
        route
            .direction
            .is_none_or(|other| other == direction)
            .then_some((device, route, card_device))
    }

    /// What the node's volume is: its route's for a card-backed node, else its own `Props`.
    fn volumes_of<'a>(&'a self, node: &'a NodeEntry) -> &'a Volumes {
        preferred_volumes(
            self.route_of(node).and_then(|(_, route, _)| route.volumes.as_ref()),
            &node.volumes,
        )
    }

    fn node_by_serial(&self, serial: NodeId) -> Option<&NodeEntry> {
        self.nodes.values().find(|node| node.serial == serial.0 && shown(node))
    }

    // -----------------------------------------------------------------------------------------
    // Requests
    // -----------------------------------------------------------------------------------------

    fn handle(&mut self, request: Request) {
        let Request { body, reply } = request;
        let (what, result) = match body {
            Req::SetVolume { node, volume } => ("volume", self.set_volume(node, volume)),
            Req::SetMute { node, mute } => ("mute", self.set_mute(node, mute)),
            Req::SetDefault { node } => ("default", self.set_default(node)),
            Req::SetProfile { device, index } => ("profile", self.set_profile(device, index)),
            other => (
                "request",
                Err(Failure::Invalid(format!("not an audio request: {other:?}"))),
            ),
        };
        // Skarn only hears that it failed, and nobody waits for the answer of most of them: the
        // helper's own log is where a refused volume or profile shows.
        if let Err(failure) = &result {
            tracing::info!("audio: the {what} request failed: {failure:?}");
        }
        reply.send(result);
    }

    fn set_volume(&self, id: NodeId, volume: f32) -> Result<Answer, Failure> {
        let node = self.node_by_serial(id).ok_or(Failure::Gone)?;
        let channels = volume_write(&self.volumes_of(node).linear(), volume)
            .ok_or_else(|| Failure::Failed("the node has no volume to set yet".into()))?;
        tracing::debug!("audio: volume of node {} to {volume:.3} (channels {channels:?})", id.0);
        match self.route_of(node) {
            Some((device, route, card_device)) => device.proxy.set_param(
                ParamType::Route,
                0,
                pods::route(route.index, card_device, Some(&channels), None).pod(),
            ),
            None => node
                .proxy
                .set_param(ParamType::Props, 0, pods::props(Some(&channels), None).pod()),
        }
        Ok(Answer::Ok)
    }

    fn set_mute(&self, id: NodeId, mute: bool) -> Result<Answer, Failure> {
        let node = self.node_by_serial(id).ok_or(Failure::Gone)?;
        match self.route_of(node) {
            Some((device, route, card_device)) => device.proxy.set_param(
                ParamType::Route,
                0,
                pods::route(route.index, card_device, None, Some(mute)).pod(),
            ),
            None => node
                .proxy
                .set_param(ParamType::Props, 0, pods::props(None, Some(mute)).pod()),
        }
        Ok(Answer::Ok)
    }

    /// Writes the configured default, as `wpctl set-default` does; the session manager then
    /// makes it the effective one (`default.audio.*`).
    fn set_default(&self, id: NodeId) -> Result<Answer, Failure> {
        let node = self.node_by_serial(id).ok_or(Failure::Gone)?;
        let key = match node.kind {
            NodeKind::Sink => CONFIGURED_SINK,
            NodeKind::Source => CONFIGURED_SOURCE,
            NodeKind::Playback | NodeKind::Capture => {
                return Err(Failure::Invalid("a stream cannot be the default".into()));
            }
        };
        let name = node
            .props
            .get(*pw::keys::NODE_NAME)
            .ok_or_else(|| Failure::Failed("the node has no name".into()))?;
        let metadata = self
            .metadata
            .as_ref()
            .ok_or_else(|| Failure::Failed("PipeWire has no default metadata".into()))?;
        let value = serde_json::json!({ "name": name }).to_string();
        metadata
            .proxy
            .set_property(pw::core::PW_ID_CORE, key, Some("Spa:String:JSON"), Some(&value));
        Ok(Answer::Ok)
    }

    fn set_profile(&self, id: DeviceId, index: u32) -> Result<Answer, Failure> {
        let device = self
            .devices
            .values()
            .find(|device| device.serial == id.0)
            .ok_or(Failure::Gone)?;
        if let Some(reason) = device.card.refusal(index) {
            return Err(Failure::Invalid(reason));
        }
        // PipeWire answers a bad `set_param` only with an error event (logged by the core
        // listener); the card's `Profile` param coming back is what confirms it.
        tracing::debug!("audio: card {} to profile {index}", id.0);
        device
            .proxy
            .set_param(ParamType::Profile, 0, pods::profile(index).pod());
        // Ask for what the card is on now, rather than wait for the subscription to say: the
        // card row shows the new profile as soon as PipeWire has switched.
        device.proxy.enum_params(0, Some(ParamType::Profile), 0, u32::MAX);
        Ok(Answer::Ok)
    }
}

impl CardParams {
    fn param(&mut self, param: ParamType, pod: &pw::spa::pod::Pod) {
        if param == ParamType::EnumProfile {
            if let Some(profile) = pods::parse_profile(pod) {
                self.profiles.insert(profile.index, profile);
            }
        } else if param == ParamType::Profile {
            if let Some(profile) = pods::parse_profile(pod) {
                self.active = Some(profile.index);
            }
        } else if param == ParamType::Route {
            if let Some(mut route) = pods::parse_route(pod) {
                if let Some(card_device) = route.device {
                    route.keep_volumes_of(self.routes.get(&card_device));
                    self.routes.insert(card_device, route);
                }
            }
        }
    }

    /// Why profile `index` cannot be chosen, when it cannot: the card has no such profile, or it
    /// is one PipeWire says cannot be used (its port is unplugged; the mixer does not list it
    /// either, 03 §6.7.3). Off and the profile the card is on are always fine.
    fn refusal(&self, index: u32) -> Option<String> {
        if self.profiles.is_empty() {
            return None;
        }
        let Some(profile) = self.profiles.get(&index) else {
            return Some(format!("the card has no profile {index}"));
        };
        let usable = profile.available != Availability::No || profile.name == "off" || self.active == Some(index);
        (!usable).then(|| format!("profile {index} ({}) is not available", profile.name))
    }
}

impl DeviceEntry {
    fn audio_device(&self) -> AudioDevice {
        let get = |key: &str| {
            self.props
                .get(key)
                .filter(|value| !value.is_empty())
                .map(String::as_str)
        };
        let name = get(*pw::keys::DEVICE_NAME).map_or_else(|| format!("device-{}", self.serial), clip);
        let description = get(*pw::keys::DEVICE_DESCRIPTION)
            .or_else(|| get(*pw::keys::DEVICE_NICK))
            .map_or_else(|| name.clone(), clip);
        AudioDevice {
            id: DeviceId(self.serial),
            name,
            description,
            icon_name: get("device.icon-name").map(clip),
            profiles: ordered_profiles(self.card.profiles.values()),
            active: self.card.active.unwrap_or(0),
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Pure rules
// ---------------------------------------------------------------------------------------------

/// The kind of node a `media.class` is, or `None` for one the mixer does not show (video, MIDI,
/// a filter's internal nodes).
pub fn node_kind(class: &str) -> Option<NodeKind> {
    match class {
        "Audio/Sink" | "Audio/Duplex" => Some(NodeKind::Sink),
        "Audio/Source" | "Audio/Source/Virtual" => Some(NodeKind::Source),
        "Stream/Output/Audio" => Some(NodeKind::Playback),
        "Stream/Input/Audio" => Some(NodeKind::Capture),
        _ => None,
    }
}

/// Whether the mixer shows the node: not a level meter's monitor stream (pavucontrol's peaks).
fn shown(node: &NodeEntry) -> bool {
    node.props.get(*pw::keys::STREAM_MONITOR).map(String::as_str) != Some("true")
}

/// The client a node belongs to (`client.id`).
fn client_of(props: &Props) -> Option<u32> {
    props.get(*pw::keys::CLIENT_ID)?.parse().ok()
}

/// The pid of a stream's application (contract A29), from its client's properties first: a
/// pipewire-pulse client's `application.process.id` (its `pipewire.sec.pid` is the pulse
/// daemon's), a native client's `pipewire.sec.pid` (set by the server from the socket's
/// credentials, so unforgeable) with `application.process.id` as the fallback; the node's own
/// `application.process.id` is the last resort.
pub fn stream_pid(client: Option<&Props>, node: &Props) -> Option<u32> {
    let pid = |props: &Props, key: &str| {
        props
            .get(key)
            .and_then(|pid| pid.trim().parse::<u32>().ok())
            .filter(|pid| *pid > 0)
    };
    let from_client = client.and_then(|client| {
        if client.get("client.api").map(String::as_str) == Some("pipewire-pulse") {
            pid(client, *pw::keys::APP_PROCESS_ID)
        } else {
            pid(client, *pw::keys::SEC_PID).or_else(|| pid(client, *pw::keys::APP_PROCESS_ID))
        }
    });
    from_client.or_else(|| pid(node, *pw::keys::APP_PROCESS_ID))
}

/// `pid`, then its ancestors up to [`MAX_ANCESTORS`] (Chromium and Electron play from a child of
/// the process that owns the window), stopping at init or a loop.
pub fn with_ancestors(pid: u32, parent: impl Fn(u32) -> Option<u32>) -> Vec<u32> {
    let mut pids = vec![pid];
    let mut current = pid;
    while pids.len() <= MAX_ANCESTORS {
        match parent(current) {
            Some(next) if next > 1 && !pids.contains(&next) => {
                pids.push(next);
                current = next;
            }
            _ => break,
        }
    }
    pids
}

/// A process's parent, from `/proc/<pid>/stat` (the field after the command, which may itself
/// hold spaces and parentheses).
fn parent_pid(pid: u32) -> Option<u32> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let (_, rest) = stat.rsplit_once(')')?;
    rest.split_whitespace().nth(1)?.parse().ok()
}

/// The node name a `default` metadata value holds: `{"name": "<node.name>"}`.
fn default_name(value: &str) -> Option<String> {
    let value: serde_json::Value = serde_json::from_str(value).ok()?;
    Some(value.get("name")?.as_str()?.to_owned())
}

/// The volumes a node has: the newer of its route's and its own `Props` that say any. A card
/// backed node hears both, and PipeWire does not always repeat a write in both (the card's `Route`
/// may not come back at all): the source heard last is the one a write reached, so a slider that
/// was let go at 11 % reads 11 %, not the value the route last said. (A route event without
/// channel volumes is no reason to fall back to the mono `volume`, which is the master's 1.0:
/// that would show 100 %.)
fn preferred_volumes<'a>(route: Option<&'a Volumes>, node: &'a Volumes) -> &'a Volumes {
    match route.filter(|volumes| !volumes.linear().is_empty()) {
        Some(route) if node.linear().is_empty() || route.heard >= node.heard || node.channels.is_none() => route,
        _ => node,
    }
}

/// The cubic UI volume of a linear one, capped at [`MAX_VOLUME`].
pub fn to_cubic(linear: f32) -> f32 {
    linear.max(0.0).cbrt().min(MAX_VOLUME)
}

/// The linear volume of a cubic UI one.
pub fn from_cubic(cubic: f32) -> f32 {
    let cubic = cubic.max(0.0);
    cubic * cubic * cubic
}

/// The linear channel volumes that make a node sound at `volume` on the cubic UI scale (what
/// `wpctl`, pavucontrol and KDE show), the balance of `current` kept; `None` when there is no
/// volume to scale yet. Reading is [`to_cubic`] of the loudest channel, so what is written reads
/// back as itself, at every step from 0 to [`MAX_VOLUME`].
pub fn volume_write(current: &[f32], volume: f32) -> Option<Vec<f32>> {
    if current.is_empty() {
        return None;
    }
    let volume = if volume.is_finite() { volume } else { 0.0 };
    Some(scaled(current, from_cubic(volume.clamp(0.0, MAX_VOLUME))))
}

/// `channels` scaled by one factor so that the loudest becomes `loudest` (the balance is kept);
/// all of them `loudest` when every channel is silent.
pub fn scaled(channels: &[f32], loudest: f32) -> Vec<f32> {
    let max = channels.iter().copied().fold(0.0f32, f32::max);
    if max > 0.0 {
        channels.iter().map(|channel| channel / max * loudest).collect()
    } else {
        vec![loudest; channels.len()]
    }
}

/// A card's profiles by priority, highest first, "off" last, at most [`bounds::AUDIO_PROFILES`].
fn ordered_profiles<'a>(profiles: impl Iterator<Item = &'a ProfileParam>) -> Vec<Profile> {
    let mut profiles: Vec<&ProfileParam> = profiles.collect();
    profiles.sort_by(|a, b| {
        (a.name == "off")
            .cmp(&(b.name == "off"))
            .then(b.priority.cmp(&a.priority))
            .then(a.index.cmp(&b.index))
    });
    profiles
        .into_iter()
        .take(bounds::AUDIO_PROFILES)
        .map(|profile| Profile {
            index: profile.index,
            name: clip(&profile.name),
            description: clip(&profile.description),
            priority: profile.priority,
            available: profile.available,
        })
        .collect()
}

/// `text` cut to the protocol's string bound, on a character boundary: PipeWire's properties are
/// other programs' text, and one too long must not break the link.
fn clip(text: &str) -> String {
    if text.len() <= bounds::STRING {
        return text.to_owned();
    }
    let mut end = bounds::STRING;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    text[..end].to_owned()
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::collections::{BTreeMap, HashMap};
    use std::path::Path;
    use std::rc::Rc;
    use std::thread::JoinHandle;
    use std::time::{Duration, Instant};

    use pipewire as pw;
    use pw::properties::properties;
    use skarn_panel_proto::BUILD_ID;
    use skarn_panel_proto::panel::{ImageSizes, PanelHelperConfig, ReqId, SkarnHello, ToHelper, ToSkarn, WatchSet};
    use skarn_panel_proto::testing::{Peer, PeerError};
    use skarn_testkit::pipewire::{DEFAULT_NAME, MIC, SINK_A, SINK_B};
    use skarn_testkit::{PrivatePipeWire, TestStream};

    use super::*;
    use crate::{BusAddresses, Dirs, Environment, Exit, Seams, serve};

    fn props(pairs: &[(&str, &str)]) -> Props {
        pairs
            .iter()
            .map(|(key, value)| (key.to_string(), value.to_string()))
            .collect()
    }

    // -----------------------------------------------------------------------------------------
    // A stream's pid (contract A29)
    // -----------------------------------------------------------------------------------------

    /// A pipewire-pulse client as `pw-dump` shows it (kded6 through libcanberra, the numbers of
    /// contract A29): its `pipewire.sec.pid` is the pulse daemon's.
    fn pulse_client() -> Props {
        props(&[
            ("pipewire.protocol", "protocol-native"),
            ("pipewire.sec.pid", "42082"),
            ("pipewire.sec.uid", "1000"),
            ("pipewire.sec.gid", "1000"),
            ("pipewire.sec.label", "unconfined"),
            ("module.id", "3"),
            ("object.id", "118"),
            ("object.serial", "118"),
            ("client.api", "pipewire-pulse"),
            ("pulse.server.type", "unix"),
            ("application.name", "kded6"),
            ("application.process.id", "1636731"),
            ("application.process.user", "morvyk"),
            ("application.process.binary", "kded6"),
            ("application.language", "en_US.UTF-8"),
            ("window.x11.display", ":0"),
            ("config.name", "pipewire-pulse.conf"),
        ])
    }

    /// A native client (a pw-stream player): the server sets `pipewire.sec.pid` from the socket.
    fn native_client(sec_pid: Option<&str>, app_pid: &str) -> Props {
        let mut client = props(&[
            ("pipewire.protocol", "protocol-native"),
            ("pipewire.sec.uid", "1000"),
            ("pipewire.sec.gid", "1000"),
            ("module.id", "2"),
            ("object.id", "77"),
            ("object.serial", "412"),
            ("application.name", "mpv"),
            ("application.process.id", app_pid),
            ("application.process.binary", "mpv"),
            ("core.version", "1.6.9"),
        ]);
        if let Some(pid) = sec_pid {
            client.insert("pipewire.sec.pid".into(), pid.into());
        }
        client
    }

    /// A stream node as a client creates it.
    fn stream_node(app_pid: Option<&str>) -> Props {
        let mut node = props(&[
            ("media.class", "Stream/Output/Audio"),
            ("node.name", "kded6"),
            ("media.name", "event"),
            ("client.id", "118"),
            ("application.name", "kded6"),
        ]);
        if let Some(pid) = app_pid {
            node.insert("application.process.id".into(), pid.into());
        }
        node
    }

    #[test]
    fn a_pulse_clients_pid_is_its_application_not_the_pulse_daemon() {
        assert_eq!(stream_pid(Some(&pulse_client()), &stream_node(None)), Some(1636731));
        // Even when the node says otherwise: the client is asked first.
        assert_eq!(
            stream_pid(Some(&pulse_client()), &stream_node(Some("5"))),
            Some(1636731)
        );
        // A pulse client that names no application: the daemon's pid is never used.
        let mut anonymous = pulse_client();
        anonymous.remove("application.process.id");
        assert_eq!(stream_pid(Some(&anonymous), &stream_node(Some("777"))), Some(777));
        assert_eq!(stream_pid(Some(&anonymous), &stream_node(None)), None);
    }

    #[test]
    fn a_native_clients_pid_is_the_servers_then_its_own_claim() {
        // The server's pid wins over what the client claims.
        assert_eq!(
            stream_pid(Some(&native_client(Some("5555"), "6666")), &stream_node(Some("7777"))),
            Some(5555)
        );
        // Without one (an old server, a portal-mediated socket), the client's claim.
        assert_eq!(
            stream_pid(Some(&native_client(None, "6666")), &stream_node(Some("7777"))),
            Some(6666)
        );
        // No client known yet: the node's own claim is the last resort.
        assert_eq!(stream_pid(None, &stream_node(Some("7777"))), Some(7777));
        assert_eq!(
            stream_pid(Some(&native_client(Some("0"), "not a pid")), &stream_node(None)),
            None
        );
    }

    #[test]
    fn ancestors_follow_the_pid_up_to_eight_and_stop_at_init_or_a_loop() {
        let chain = |pid: u32| (pid > 2).then(|| pid - 1);
        assert_eq!(with_ancestors(5, chain), vec![5, 4, 3, 2]);
        assert_eq!(with_ancestors(100, chain), vec![100, 99, 98, 97, 96, 95, 94, 93, 92]);
        assert_eq!(with_ancestors(100, chain).len(), bounds::PIDS);
        assert_eq!(with_ancestors(9, |_| Some(1)), vec![9], "init is not an ancestor");
        assert_eq!(with_ancestors(9, |pid| Some(if pid == 9 { 8 } else { 9 })), vec![9, 8]);
        // The real walk: this process's parent comes next.
        let ours = with_ancestors(std::process::id(), parent_pid);
        assert_eq!(ours[0], std::process::id());
        let parent = rustix::process::getppid().map(|pid| pid.as_raw_nonzero().get() as u32);
        assert_eq!(ours.get(1).copied(), parent.filter(|pid| *pid > 1));
    }

    // -----------------------------------------------------------------------------------------
    // Volumes, profiles and names
    // -----------------------------------------------------------------------------------------

    #[test]
    fn volumes_are_cubic_and_keep_the_balance() {
        assert_eq!(to_cubic(1.0), 1.0);
        assert!((to_cubic(0.125) - 0.5).abs() < 1e-6);
        assert!((from_cubic(0.5) - 0.125).abs() < 1e-6);
        assert_eq!(to_cubic(100.0), MAX_VOLUME, "capped");
        assert_eq!(to_cubic(-1.0), 0.0);
        assert_eq!(scaled(&[0.5, 0.25], 0.125), vec![0.125, 0.0625]);
        assert_eq!(scaled(&[0.0, 0.0], 0.3), vec![0.3, 0.3]);
        assert!(scaled(&[], 0.3).is_empty());
    }

    /// What a write reads back as, from 100 % to 0: every step is the one asked for (to a
    /// hundredth of a percent), the balance stays, and nothing rises.
    #[test]
    fn a_written_volume_reads_back_as_itself_all_the_way_down() {
        let mut current = vec![1.0, 0.5];
        let mut last = 1.0f32;
        for percent in (0..=100).rev() {
            let asked = percent as f32 / 100.0;
            let written = volume_write(&current, asked).unwrap();
            let read = to_cubic(written.iter().copied().fold(0.0, f32::max));
            assert!((read - asked).abs() < 1e-4, "{asked} read back as {read}");
            assert!(read <= last + 1e-4, "{read} after {last}");
            if percent > 0 {
                assert!((written[1] / written[0] - 0.5).abs() < 1e-4, "{written:?}");
            }
            last = read;
            current = written;
        }
        assert_eq!(current, [0.0, 0.0]);
        // From silence every channel comes back together; nonsense is clamped; no volume, no write.
        assert_eq!(volume_write(&current, 0.5), Some(vec![0.125, 0.125]));
        assert_eq!(volume_write(&[1.0], f32::NAN), Some(vec![0.0]));
        assert_eq!(volume_write(&[1.0], 9.0), Some(vec![MAX_VOLUME.powi(3)]));
        assert_eq!(volume_write(&[], 0.5), None);
    }

    // -----------------------------------------------------------------------------------------
    // The user's real graph (S2.FIX.6): pods as PipeWire sends them for the ADI-2 DAC's sink
    // (card 36, sink 62, `wpctl` says 0.64) and the GB202's HDMI card
    // -----------------------------------------------------------------------------------------

    /// What the mixer shows of a node whose `Props` came in `pods` (in that order) and whose
    /// route, if any, is `route`: the cubic volume of the loudest channel, as `audio_node` does.
    fn shown_volume(pods: &[&pods::PodBuf], route: Option<&pods::PodBuf>) -> f32 {
        let mut node = Volumes::default();
        for pod in pods {
            node.merge(pods::parse_props(pod.pod()).expect("a Props object"));
        }
        let mut card = CardParams::default();
        if let Some(route) = route {
            card.param(ParamType::Route, route.pod());
        }
        let route = card.routes.get(&4).and_then(|route| route.volumes.as_ref());
        let volumes = preferred_volumes(route, &node);
        volumes
            .linear()
            .iter()
            .copied()
            .fold(None, |max: Option<f32>, v| Some(max.map_or(v, |max| max.max(v))))
            .map_or(1.0, to_cubic)
    }

    #[test]
    fn the_real_sink_reads_64_percent_whatever_the_params_order() {
        let linear = 0.262_143;
        let first = pods::dump::adapter_props(&[linear, linear]);
        let second = pods::dump::second_props();
        let master = pods::dump::master_only();
        let empty = pods::dump::no_channels();
        let route = pods::dump::route(Some(pods::dump::route_props(&[linear, linear])));
        let bare_route = pods::dump::route(None);
        let near = |volume: f32| (volume - 0.64).abs() < 1e-4;
        // The node's own Props, in every order, with the second (volume-less) object, one that
        // carries only the master's 1.0 after the channel volumes, and one with an empty array.
        for order in [
            vec![&first],
            vec![&first, &second],
            vec![&second, &first],
            vec![&first, &second, &master],
            vec![&second, &first, &master, &master],
            vec![&first, &empty],
            vec![&first, &master, &second, &empty],
        ] {
            assert!(near(shown_volume(&order, None)), "Props alone");
            assert!(near(shown_volume(&order, Some(&route))), "with the route");
            // A route that reports no props: the node's own are read.
            assert!(near(shown_volume(&order, Some(&bare_route))), "a bare route");
        }
        // The route alone says it as well, and the real values are the ones the dump lists.
        assert!(near(shown_volume(&[], Some(&route))), "the route alone");
    }

    #[test]
    fn a_route_event_that_leaves_the_volumes_out_keeps_them() {
        let linear = 0.262_143;
        let mut card = CardParams::default();
        let volume = |card: &CardParams| {
            let volumes = card.routes[&4].volumes.clone().expect("the route's volumes");
            to_cubic(volumes.linear().into_iter().fold(0.0, f32::max))
        };
        card.param(
            ParamType::Route,
            pods::dump::route(Some(pods::dump::route_props(&[linear, linear]))).pod(),
        );
        assert!((volume(&card) - 0.64).abs() < 1e-4);
        // A mute only, the master volume only (1.0: what a mono reading would call 100 %), an
        // empty array, and no props at all: none of them moves the volume.
        for props in [
            Some(pods::dump::route_props_mute_only()),
            Some(pods::dump::route_props_master_only()),
            None,
        ] {
            card.param(ParamType::Route, pods::dump::route(props).pod());
            assert!((volume(&card) - 0.64).abs() < 1e-4, "{:?}", card.routes[&4].volumes);
        }
        // A new value is taken.
        card.param(
            ParamType::Route,
            pods::dump::route(Some(pods::dump::route_props(&[0.125, 0.125]))).pod(),
        );
        assert!((volume(&card) - 0.5).abs() < 1e-4);
    }

    /// What the real sink does after a write (S2.FIX.7): every write goes out as channel volumes,
    /// and PipeWire echoes it as a `Props` of the node (with the master's 1.0 beside it), the card's
    /// `Route`, the second empty `Props` and a route that says only the mute, in any order. Whatever
    /// the order, what the mixer shows follows the write (its cube root) and never returns to the
    /// master's 1.0 or to the value before the drag.
    #[test]
    fn a_write_and_its_echo_leave_the_shown_volume_at_the_write() {
        let start = 0.262_143f32;
        let node_echo = |linear: f32| pods::dump::adapter_props(&[linear, linear]);
        let route_echo = |linear: f32| pods::dump::route(Some(pods::dump::route_props(&[linear, linear])));
        let second = pods::dump::second_props();
        let master = pods::dump::master_only();
        let empty = pods::dump::no_channels();
        let mute_route = pods::dump::route(Some(pods::dump::route_props_mute_only()));
        let bare_route = pods::dump::route(None);
        // Which of the echoes arrive after each write, and in which order.
        let orders: [&[usize]; 7] = [
            &[0, 1],
            &[1, 0],
            &[0],
            &[1],
            &[0, 2, 1, 3],
            &[3, 1, 4, 0, 5],
            &[5, 4, 1],
        ];
        for order in orders {
            let mut node = Volumes::default();
            node.merge(pods::parse_props(pods::dump::adapter_props(&[start, start]).pod()).unwrap());
            let mut card = CardParams::default();
            card.param(ParamType::Route, route_echo(start).pod());
            // The user's drag, 100 % to 11 % by hundredths, each write computed from what the
            // helper knows, then echoed in the order under test.
            for percent in (11..=100).rev() {
                let asked = percent as f32 / 100.0;
                let route = card.routes.get(&4).and_then(|route| route.volumes.as_ref());
                let written = volume_write(&preferred_volumes(route, &node).linear(), asked).unwrap();
                let linear = written[0];
                for echo in order {
                    match echo {
                        0 => node.merge(pods::parse_props(node_echo(linear).pod()).unwrap()),
                        1 => card.param(ParamType::Route, route_echo(linear).pod()),
                        2 => node.merge(pods::parse_props(second.pod()).unwrap()),
                        3 => card.param(ParamType::Route, mute_route.pod()),
                        4 => node.merge(pods::parse_props(master.pod()).unwrap()),
                        _ => {
                            node.merge(pods::parse_props(empty.pod()).unwrap());
                            card.param(ParamType::Route, bare_route.pod());
                        }
                    }
                }
                let route = card.routes.get(&4).and_then(|route| route.volumes.as_ref());
                let read = to_cubic(preferred_volumes(route, &node).linear().into_iter().fold(0.0, f32::max));
                let heard = order.iter().any(|echo| matches!(echo, 0 | 1));
                if heard {
                    assert!((read - asked).abs() < 1e-3, "{order:?}: wrote {asked}, shown {read}");
                }
                assert!(read < 0.999 || percent == 100, "{order:?}: {asked} read as {read}");
            }
        }
    }

    /// The GB202's HDMI card as `pw-dump` lists it: the profiles (only `hdmi-stereo` and Off are
    /// available, Pro Audio is unknown, the rest are unplugged outputs), Off active.
    fn gb202() -> CardParams {
        use skarn_panel_proto::panel::Availability::{No, Unknown, Yes};
        let mut card = CardParams::default();
        let listed = [
            (0, "off", "Off", 0, Yes),
            (1, "output:hdmi-stereo", "Digital Stereo (HDMI) Output", 5900, Yes),
            (
                2,
                "output:hdmi-stereo-extra1",
                "Digital Stereo (HDMI 2) Output",
                5700,
                No,
            ),
            (
                3,
                "output:hdmi-stereo-extra2",
                "Digital Stereo (HDMI 3) Output",
                5700,
                No,
            ),
            (
                4,
                "output:hdmi-stereo-extra3",
                "Digital Stereo (HDMI 4) Output",
                5700,
                No,
            ),
            (
                5,
                "output:hdmi-surround-extra1",
                "Digital Surround 5.1 (HDMI 2) Output",
                600,
                No,
            ),
            (11, "pro-audio", "Pro Audio", 1, Unknown),
        ];
        for (index, name, description, priority, available) in listed {
            card.param(
                ParamType::EnumProfile,
                pods::dump::profile_param(index, name, description, priority, available).pod(),
            );
        }
        card.param(
            ParamType::Profile,
            pods::dump::profile_param(0, "off", "Off", 0, Yes).pod(),
        );
        card
    }

    #[test]
    fn a_cards_profile_click_shows_in_what_the_helper_publishes() {
        let mut card = gb202();
        let published = |card: &CardParams| {
            (
                ordered_profiles(card.profiles.values())
                    .iter()
                    .map(|profile| profile.index)
                    .collect::<Vec<_>>(),
                card.active.unwrap_or(0),
            )
        };
        // By priority with Off last, and Off active.
        assert_eq!(published(&card), (vec![1, 2, 3, 4, 5, 11, 0], 0));
        // The clicks of the user's log: 1, then 11, then 0. Each `Profile` coming back is what
        // the card row shows.
        for (index, name, description, available) in [
            (
                1u32,
                "output:hdmi-stereo",
                "Digital Stereo (HDMI) Output",
                skarn_panel_proto::panel::Availability::Yes,
            ),
            (
                11,
                "pro-audio",
                "Pro Audio",
                skarn_panel_proto::panel::Availability::Unknown,
            ),
            (0, "off", "Off", skarn_panel_proto::panel::Availability::Yes),
        ] {
            assert_eq!(card.refusal(index), None, "{name} can be chosen");
            card.param(
                ParamType::Profile,
                pods::dump::profile_param(index as i32, name, description, 0, available).pod(),
            );
            assert_eq!(card.active, Some(index));
        }
        // Not a profile the card has, and a profile PipeWire says is unavailable: refused, with
        // the reason for the log; Off and the one the card is on never are.
        assert!(card.refusal(99).is_some_and(|reason| reason.contains("no profile 99")));
        assert!(card.refusal(2).is_some_and(|reason| reason.contains("not available")));
        assert_eq!(card.refusal(0), None);
        card.param(
            ParamType::Profile,
            pods::dump::profile_param(
                2,
                "output:hdmi-stereo-extra1",
                "x",
                0,
                skarn_panel_proto::panel::Availability::No,
            )
            .pod(),
        );
        assert_eq!(card.refusal(2), None, "it is the one the card is on");
        // A card that listed nothing yet leaves the choice to PipeWire.
        assert_eq!(CardParams::default().refusal(3), None);
    }

    #[test]
    fn profiles_go_by_priority_with_off_last() {
        let profile = |index, name: &str, priority| ProfileParam {
            index,
            name: name.into(),
            description: name.into(),
            priority,
            available: skarn_panel_proto::panel::Availability::Yes,
        };
        let ordered = ordered_profiles(
            [
                profile(0, "off", 0),
                profile(1, "output:analog-stereo", 6500),
                profile(2, "output:hdmi-stereo", 5900),
                profile(3, "pro-audio", 1),
            ]
            .iter(),
        );
        let names: Vec<&str> = ordered.iter().map(|profile| profile.name.as_str()).collect();
        assert_eq!(
            names,
            ["output:analog-stereo", "output:hdmi-stereo", "pro-audio", "off"]
        );
    }

    #[test]
    fn node_classes_and_default_values() {
        assert_eq!(node_kind("Audio/Sink"), Some(NodeKind::Sink));
        assert_eq!(node_kind("Audio/Source/Virtual"), Some(NodeKind::Source));
        assert_eq!(node_kind("Stream/Output/Audio"), Some(NodeKind::Playback));
        assert_eq!(node_kind("Stream/Input/Audio"), Some(NodeKind::Capture));
        assert_eq!(node_kind("Video/Source"), None);
        assert_eq!(node_kind("Midi/Bridge"), None);
        assert_eq!(
            default_name(r#"{ "name": "test-sink-a" }"#).as_deref(),
            Some("test-sink-a")
        );
        assert_eq!(default_name("test-sink-a"), None);
        assert_eq!(default_name(r#"{"name": 3}"#), None);
        let long = "é".repeat(bounds::STRING);
        let clipped = clip(&long);
        assert!(clipped.len() <= bounds::STRING && clipped.chars().all(|c| c == 'é'));
        assert_eq!(clip("short"), "short");
    }

    // -----------------------------------------------------------------------------------------
    // Against a private PipeWire, through the whole helper core and its link
    // -----------------------------------------------------------------------------------------

    fn config(dir: &Path) -> PanelHelperConfig {
        PanelHelperConfig {
            favourites_file: dir.join("favourites.json"),
            calculator: Default::default(),
            currency_rates: false,
            weather: None,
            notifications: None,
            clipboard: None,
            wallpaper_folder: dir.join("wallpapers"),
            tray: false,
            gpu: Default::default(),
            sandbox: false,
            icon_theme: "breeze".into(),
            lock_on_sleep: false,
            lock_on_logind_request: false,
            network: None,
            bluetooth: None,
        }
    }

    /// The audio domain as Skarn's replica would hold it, from the messages seen so far.
    #[derive(Debug, Default)]
    struct Replica {
        state: Option<ServiceState>,
        nodes: BTreeMap<NodeId, AudioNode>,
        defaults: AudioDefaults,
        replies: HashMap<ReqId, Result<Answer, Failure>>,
    }

    impl Replica {
        fn apply(&mut self, message: ToSkarn) {
            match message {
                ToSkarn::Status {
                    service: Service::Audio,
                    state,
                } => self.state = Some(state),
                ToSkarn::Snapshot { domain: Domain::Audio } => {
                    self.nodes.clear();
                    self.defaults = AudioDefaults::default();
                }
                ToSkarn::Upsert(Object::AudioNode(node)) => {
                    self.nodes.insert(node.id, node);
                }
                ToSkarn::Upsert(Object::AudioDefaults(defaults)) => self.defaults = defaults,
                ToSkarn::Remove(ObjectRef::AudioNode(id)) => {
                    self.nodes.remove(&id);
                }
                ToSkarn::Reply { req, result } => {
                    self.replies.insert(req, result);
                }
                _ => {}
            }
        }

        fn node(&self, name: &str) -> Option<&AudioNode> {
            self.nodes.values().find(|node| node.name == name)
        }

        fn ready(&self) -> bool {
            self.state == Some(ServiceState::Ready)
        }

        fn unavailable(&self) -> bool {
            matches!(
                self.state,
                Some(ServiceState::Unavailable {
                    reason: Unavailable::NoPipeWire,
                    ..
                })
            )
        }
    }

    /// The helper's core serving only the audio service on `remote`, and a fake Skarn.
    struct Helper {
        peer: Peer,
        replica: Replica,
        next_req: u32,
        thread: Option<JoinHandle<Exit>>,
        _dir: tempfile::TempDir,
    }

    impl Helper {
        fn start(remote: &Path) -> Helper {
            let dir = tempfile::tempdir().unwrap();
            let (mut peer, theirs) = Peer::pair().unwrap();
            peer.set_timeout(Duration::from_millis(100));
            let root = dir.path().to_owned();
            let env = Environment {
                seams: Seams::default().into(),
                dirs: Dirs {
                    state_root: root.join("state/skarn"),
                    state: root.join("state/skarn/panel"),
                    cache_root: root.join("cache/skarn"),
                    cache: root.join("cache/skarn/panel"),
                    thumbnails: root.join("cache/thumbnails"),
                    qalculate: root.join("data/qalculate"),
                }
                .into(),
                buses: BusAddresses::default(),
            };
            let hello = SkarnHello {
                build: BUILD_ID,
                skarn_pid: std::process::id(),
                config: config(dir.path()),
                sizes: ImageSizes::default(),
                held_images: Vec::new(),
                locked: false,
                watch: WatchSet::empty(),
            };
            let specs = vec![spec_for(Some(remote.display().to_string()))];
            let thread = std::thread::spawn(move || {
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .unwrap();
                runtime.block_on(serve(theirs, hello, env, specs, std::future::pending()))
            });
            Helper {
                peer,
                replica: Replica::default(),
                next_req: 1,
                thread: Some(thread),
                _dir: dir,
            }
        }

        /// Reads until `done` holds of the replica, within `within`.
        fn wait(&mut self, what: &str, within: Duration, done: impl Fn(&Replica) -> bool) {
            let deadline = Instant::now() + within;
            while !done(&self.replica) {
                assert!(
                    Instant::now() < deadline,
                    "{what}: not within {within:?}; the replica: {:#?}",
                    self.replica
                );
                match self.peer.recv::<ToSkarn>() {
                    Ok((message, _)) => self.replica.apply(message),
                    Err(PeerError::Timeout) => {}
                    Err(err) => panic!("{what}: the link failed: {err}"),
                }
            }
        }

        /// Sends `body` and waits for its answer.
        fn request(&mut self, body: Req) -> Result<Answer, Failure> {
            let req = ReqId(self.next_req);
            self.next_req += 1;
            self.peer.send(&ToHelper::Request { req, body }, Vec::new()).unwrap();
            self.wait("the reply", Duration::from_secs(5), |replica| {
                replica.replies.contains_key(&req)
            });
            self.replica.replies.remove(&req).unwrap()
        }

        fn finish(mut self) {
            self.peer.send(&ToHelper::Shutdown, Vec::new()).unwrap();
            assert_eq!(self.thread.take().unwrap().join().unwrap(), Exit::Normal);
        }
    }

    /// What an independent client reads on the daemon: each audio node's serial and `Props`, and
    /// the `default` metadata.
    #[derive(Debug, Default)]
    struct Probe {
        nodes: HashMap<String, (u64, Volumes)>,
        metadata: HashMap<String, String>,
    }

    fn probe(pipewire: &PrivatePipeWire) -> Probe {
        pw::init();
        let mainloop = pw::main_loop::MainLoopRc::new(None).unwrap();
        let context = pw::context::ContextRc::new(&mainloop, None).unwrap();
        let core = context
            .connect_rc(Some(properties! {
                *pw::keys::REMOTE_NAME => pipewire.socket().display().to_string(),
            }))
            .unwrap();
        let registry = core.get_registry_rc().unwrap();
        let seen = Rc::new(RefCell::new(Probe::default()));
        let bound: Rc<RefCell<Vec<Box<dyn std::any::Any>>>> = Rc::default();
        let _registry_listener = registry
            .add_listener_local()
            .global({
                let seen = seen.clone();
                let bound = bound.clone();
                let registry = registry.clone();
                move |global| {
                    let props = global.props.map(dict).unwrap_or_default();
                    let audio = props
                        .get("media.class")
                        .is_some_and(|class| class.starts_with("Audio/") || class.starts_with("Stream/"));
                    let default = props.get("metadata.name").map(String::as_str) == Some("default");
                    match global.type_ {
                        ObjectType::Node if audio => {
                            let name = props["node.name"].clone();
                            let serial = props["object.serial"].parse().unwrap();
                            seen.borrow_mut()
                                .nodes
                                .insert(name.clone(), (serial, Volumes::default()));
                            let node: pw::node::Node = registry.bind(global).unwrap();
                            let seen = seen.clone();
                            let listener = node
                                .add_listener_local()
                                .param(move |_, _, _, _, pod| {
                                    if let Some(volumes) = pod.and_then(pods::parse_props) {
                                        seen.borrow_mut().nodes.get_mut(&name).unwrap().1.merge(volumes);
                                    }
                                })
                                .register();
                            node.enum_params(0, Some(ParamType::Props), 0, u32::MAX);
                            bound.borrow_mut().push(Box::new((node, listener)));
                        }
                        ObjectType::Metadata if default => {
                            let metadata: pw::metadata::Metadata = registry.bind(global).unwrap();
                            let seen = seen.clone();
                            let listener = metadata
                                .add_listener_local()
                                .property(move |_, key, _, value| {
                                    if let (Some(key), Some(value)) = (key, value) {
                                        seen.borrow_mut().metadata.insert(key.to_owned(), value.to_owned());
                                    }
                                    0
                                })
                                .register();
                            bound.borrow_mut().push(Box::new((metadata, listener)));
                        }
                        _ => {}
                    }
                }
            })
            .register();
        for _ in 0..2 {
            let pending = core.sync(0).unwrap();
            let done = Rc::new(RefCell::new(false));
            let _core_listener = core
                .add_listener_local()
                .done({
                    let done = done.clone();
                    let mainloop = mainloop.clone();
                    move |id, seq| {
                        if id == pw::core::PW_ID_CORE && seq == pending {
                            *done.borrow_mut() = true;
                            mainloop.quit();
                        }
                    }
                })
                .register();
            while !*done.borrow() {
                mainloop.run();
            }
        }
        bound.borrow_mut().clear();
        std::mem::take(&mut *seen.borrow_mut())
    }

    /// Probes until `done` holds, within the testkit's patience.
    fn probe_until(pipewire: &PrivatePipeWire, what: &str, done: impl Fn(&Probe) -> bool) -> Probe {
        let deadline = Instant::now() + skarn_testkit::PATIENCE;
        loop {
            let probe = probe(pipewire);
            if done(&probe) {
                return probe;
            }
            assert!(Instant::now() < deadline, "{what}: {probe:#?}");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn close(a: f32, b: f32) -> bool {
        (a - b).abs() < 1e-3
    }

    fn all_close(volumes: &Volumes, value: f32) -> bool {
        volumes
            .channels
            .as_ref()
            .is_some_and(|channels| !channels.is_empty() && channels.iter().all(|channel| close(*channel, value)))
    }

    /// 01 §14.2 HLP.6: the null sinks and the virtual source appear under their `object.serial`,
    /// with the default sink the metadata names; `SetVolume` and `SetMute` change the node's
    /// `Props` (read back by another client), keeping the balance; `SetDefault` writes the
    /// configured default; a stream shows its application, its pid from its client (A29) and
    /// the sink it is linked to.
    #[test]
    fn the_mixer_reads_and_writes_a_private_pipewire() {
        let Ok(pipewire) = PrivatePipeWire::start() else {
            return;
        };
        let mut helper = Helper::start(&pipewire.socket());
        helper.wait("the audio domain", Duration::from_secs(5), |replica| {
            // The defaults are the batch's last object.
            replica.ready()
                && [SINK_A, SINK_B, MIC].iter().all(|name| replica.node(name).is_some())
                && replica.defaults.sink.is_some()
        });
        let truth = probe(&pipewire);
        for name in [SINK_A, SINK_B, MIC] {
            let node = helper.replica.node(name).unwrap().clone();
            assert_eq!(
                node.id,
                NodeId(truth.nodes[name].0),
                "{name} is known by its object.serial"
            );
            let kind = if name == MIC { NodeKind::Source } else { NodeKind::Sink };
            assert_eq!(node.kind, kind);
            assert_eq!(node.device, None, "{name} has no card");
            assert!(node.app.is_none());
        }
        let sink_a = helper.replica.node(SINK_A).unwrap().clone();
        assert_eq!(sink_a.description, "Test Sink A");
        assert_eq!(helper.replica.defaults.sink, Some(sink_a.id));
        assert_eq!(helper.replica.defaults.source, None);

        // The volume, on the cubic scale: 0.5 is 0.125 linear on every channel.
        let set_volume = Req::SetVolume {
            node: sink_a.id,
            volume: 0.5,
        };
        assert_eq!(helper.request(set_volume), Ok(Answer::Ok));
        let read = probe_until(&pipewire, "the sink's channel volumes", |probe| {
            all_close(&probe.nodes[SINK_A].1, 0.125)
        });
        assert_eq!(read.nodes[SINK_A].1.channels.as_ref().map(Vec::len), Some(2));
        assert_eq!(read.nodes[SINK_A].1.mute, Some(false));
        helper.wait("the new volume", Duration::from_secs(5), |replica| {
            replica.node(SINK_A).is_some_and(|node| close(node.volume, 0.5))
        });

        // The mute, alone: the volumes stay.
        let set_mute = Req::SetMute {
            node: sink_a.id,
            mute: true,
        };
        assert_eq!(helper.request(set_mute), Ok(Answer::Ok));
        let read = probe_until(&pipewire, "the sink's mute", |probe| {
            probe.nodes[SINK_A].1.mute == Some(true)
        });
        assert!(all_close(&read.nodes[SINK_A].1, 0.125));
        helper.wait("the mute", Duration::from_secs(5), |replica| {
            replica
                .node(SINK_A)
                .is_some_and(|node| node.mute && close(node.volume, 0.5))
        });

        // The default, written as the configured one.
        let sink_b = helper.replica.node(SINK_B).unwrap().id;
        assert_eq!(helper.request(Req::SetDefault { node: sink_b }), Ok(Answer::Ok));
        let read = probe_until(&pipewire, "the configured default", |probe| {
            probe.metadata.contains_key(CONFIGURED_SINK)
        });
        assert_eq!(default_name(&read.metadata[CONFIGURED_SINK]).as_deref(), Some(SINK_B));

        // Requests for what does not exist.
        let gone = Req::SetVolume {
            node: NodeId(u64::MAX),
            volume: 1.0,
        };
        assert_eq!(helper.request(gone), Err(Failure::Gone));
        let gone = Req::SetProfile {
            device: DeviceId(u64::MAX),
            index: 1,
        };
        assert_eq!(helper.request(gone), Err(Failure::Gone));

        // A stream: its application, its pid from its client (a native client: the server's
        // pid, this process, not the 4242 it claims), its target, and its own volume.
        let mut stream = TestStream::play(&pipewire, "Fixture Player", 4242, SINK_B);
        stream.wait_linked();
        helper.wait("the stream", Duration::from_secs(5), |replica| {
            replica
                .nodes
                .values()
                .any(|node| node.kind == NodeKind::Playback && node.target.is_some())
        });
        let playback = helper
            .replica
            .nodes
            .values()
            .find(|node| node.kind == NodeKind::Playback)
            .unwrap()
            .clone();
        assert_eq!(playback.target, Some(sink_b));
        let app = playback.app.clone().expect("a stream has an application");
        assert_eq!(app.name, "Fixture Player");
        assert_eq!(app.pids.first(), Some(&std::process::id()), "{app:?}");
        assert!(app.pids.len() <= bounds::PIDS);
        assert_eq!(
            helper.request(Req::SetDefault { node: playback.id }),
            Err(Failure::Invalid("a stream cannot be the default".into()))
        );
        let set_stream = Req::SetVolume {
            node: playback.id,
            volume: 0.5,
        };
        assert_eq!(helper.request(set_stream), Ok(Answer::Ok));
        probe_until(&pipewire, "the stream's channel volumes", |probe| {
            probe
                .nodes
                .get(&playback.name)
                .is_some_and(|(_, volumes)| all_close(volumes, 0.125))
        });
        drop(stream);
        helper.wait("the stream gone", Duration::from_secs(5), |replica| {
            !replica.nodes.contains_key(&playback.id)
        });
        helper.finish();
    }

    /// 01 §14.2 HLP.6: without a daemon the service is `Unavailable { NoPipeWire }`, and a
    /// daemon that appears, or comes back after a crash, is used within 5 s.
    #[test]
    fn without_pipewire_the_mixer_is_unavailable_and_recovers() {
        let dir = tempfile::Builder::new().prefix("skarn-pw").tempdir_in("/tmp").unwrap();
        let socket = dir.path().join(DEFAULT_NAME);
        let mut helper = Helper::start(&socket);
        helper.wait("Unavailable", Duration::from_secs(5), Replica::unavailable);
        assert!(helper.replica.nodes.is_empty());
        let mute = Req::SetMute {
            node: NodeId(1),
            mute: true,
        };
        assert_eq!(helper.request(mute), Err(Failure::Unavailable(Service::Audio)));

        let Ok(mut pipewire) = PrivatePipeWire::start_in(dir.path(), DEFAULT_NAME) else {
            return;
        };
        let started = Instant::now();
        helper.wait("recovery", Duration::from_secs(5), |replica| {
            replica.ready() && replica.node(SINK_A).is_some()
        });
        eprintln!("recovered {:?} after the daemon started", started.elapsed());

        // A crash: the domain empties at once, and the new daemon is used within 5 s.
        pipewire.restart();
        helper.wait("Unavailable after the crash", Duration::from_secs(5), |replica| {
            replica.unavailable() && replica.nodes.is_empty()
        });
        let restarted = Instant::now();
        helper.wait("recovery after the crash", Duration::from_secs(5), |replica| {
            replica.ready() && replica.node(SINK_A).is_some() && replica.defaults.sink.is_some()
        });
        eprintln!("recovered {:?} after the restart", restarted.elapsed());
        helper.finish();
    }
}
