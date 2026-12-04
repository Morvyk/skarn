//! The event stream (02 §10): the model the subscribers were last told about, the diff that turns
//! the compositor's state into deltas once per loop turn, and what each subscribed connection is
//! owed.
//!
//! Nothing here knows Skarn. Once per loop turn the host (Skarn, or a fake in the tests) builds the
//! objects the event sites marked as possibly changed into an [`Update`]; [`Publisher::apply`]
//! compares each with the version it published last and makes one [`Batch`] of whole-object deltas
//! in the order of 02 §10.3, closed by `done`; [`Publisher::fan_out`] writes it to every
//! subscriber. A topic is only kept (and its objects only built) while some connection is
//! subscribed to it: the first subscriber of a topic has it built in full at the end of that turn,
//! without deltas, and gets it as its snapshot.
//!
//! # Subscribing
//!
//! `subscribe` is answered at the end of the loop turn it was read in, after that turn's batch, like
//! `sync`: the connection reads nothing more until then. So the snapshot is one consistent cut of
//! the state that the next batch's deltas continue, and every reference in it resolves.
//!
//! # A reader that falls behind (02 §10.5)
//!
//! A connection with [`EVENT_SOFT_LIMIT`] of output unwritten stops getting batches: their deltas
//! are merged into a pending set keyed by object (the table of 02 §10.5), notifications go into a
//! FIFO of [`TRANSIENT_FIFO`] entries that drops its oldest. Once its output drained below
//! [`EVENT_LOW_WATER`], the pending set is written from the current model, then the FIFO, then
//! `events-lost`, then `done`. The client may miss intermediate states, but never an object's
//! final state, never the removal of an object it has seen, and never gets a removal of one it has
//! not seen. The design's table forgets, for an object removed and added again (an output), that
//! the client had seen it: a pending entry here also remembers whether the client knows the object,
//! so a second removal is still sent.

use std::{
    collections::{BTreeMap, HashMap, VecDeque},
    time::{Duration, Instant},
};

use serde::Serialize;
use skarn_ipc::{
    event::{ClipboardChange, Event, Topic, TopicSet},
    model::{
        Bind, CaptureSession, ClipboardEntry, ConfigInfo, Cursor, Focus, InputDevice, Keyboard, Layer, Output,
        SessionState, Window, Workspace,
    },
    request::{SubscribeReply, UnsubscribeReply},
    wire::{to_line, Reply},
    RequestId, WindowId,
};

use super::{conn::Connection, ConnId, EVENT_LOW_WATER, EVENT_SOFT_LIMIT, GEOMETRY_INTERVAL, TRANSIENT_FIFO};

/// Where the publisher writes a connection's lines: its [`Connection`], or a buffer in the tests.
pub trait Sink {
    /// Bytes queued and not written yet.
    fn out_bytes(&self) -> usize;
    /// Queues a line: a reply (`reply`) or an event.
    fn push(&mut self, line: Vec<u8>, reply: bool, now: Instant);
}

impl Sink for Connection {
    fn out_bytes(&self) -> usize {
        Connection::out_bytes(self)
    }

    fn push(&mut self, line: Vec<u8>, reply: bool, now: Instant) {
        self.queue(line, reply, now);
    }
}

/// The objects of one loop turn, as the host built them (02 §10.4). A topic's field is `Some` when
/// its objects were built this turn (a mark said they may have changed, or the topic has a new
/// subscriber); `None` changes nothing.
#[derive(Clone, Debug, Default)]
pub struct Update {
    pub windows: Option<Windows>,
    /// The window an interactive move or resize is running on: its geometry is throttled.
    pub interactive: Option<WindowId>,
    pub workspaces: Option<Vec<Workspace>>,
    pub outputs: Option<Vec<Output>>,
    pub layers: Option<Vec<Layer>>,
    pub binds: Option<Vec<Bind>>,
    pub focus: Option<Focus>,
    pub keyboard: Option<Keyboard>,
    pub cursor: Option<Cursor>,
    pub config: Option<ConfigInfo>,
    pub capture: Option<Vec<CaptureSession>>,
    pub session: Option<SessionState>,
    pub input: Option<Vec<InputDevice>>,
    /// The clipboard history's entries, newest first, without their contents.
    pub clipboard: Option<Vec<ClipboardEntry>>,
}

/// The windows of an [`Update`].
#[derive(Clone, Debug)]
pub enum Windows {
    /// Every listed window, in `created_seq` order: one missing from it closed.
    All(Vec<Window>),
    /// Only these windows (still listed) were built again.
    Some(Vec<Window>),
}

/// What the subscribers were told last, per topic, while some connection keeps the topic.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Model {
    /// The topics this model holds.
    installed: TopicSet,
    /// In `created_seq` order.
    pub windows: Vec<Window>,
    pub workspaces: Vec<Workspace>,
    pub outputs: Vec<Output>,
    pub layers: Vec<Layer>,
    pub binds: Vec<Bind>,
    pub focus: Option<Focus>,
    pub keyboard: Option<Keyboard>,
    pub cursor: Option<Cursor>,
    pub config: Option<ConfigInfo>,
    pub capture: Vec<CaptureSession>,
    pub session: Option<SessionState>,
    pub input: Vec<InputDevice>,
    pub clipboard: Vec<ClipboardEntry>,
}

impl Model {
    /// Drops what the model holds of `topics`.
    fn uninstall(&mut self, topics: TopicSet) {
        for topic in topics.iter() {
            match topic {
                Topic::Windows => self.windows.clear(),
                Topic::Workspaces => self.workspaces.clear(),
                Topic::Outputs => self.outputs.clear(),
                Topic::Layers => self.layers.clear(),
                Topic::Binds => self.binds.clear(),
                Topic::Focus => self.focus = None,
                Topic::Keyboard => self.keyboard = None,
                Topic::Cursor => self.cursor = None,
                Topic::Config => self.config = None,
                Topic::Capture => self.capture.clear(),
                Topic::Session => self.session = None,
                Topic::Input => self.input.clear(),
                Topic::Clipboard => self.clipboard.clear(),
                Topic::Custom => {}
            }
        }
        self.installed = self.installed.difference(topics);
    }
}

/// An object's key in a pending set.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Key {
    Name(String),
    Layer(u64),
    Clip(u64),
}

/// The names of the fields of an object that differ (02 §10.3's `changed`).
pub trait Fields {
    fn changed_fields(old: &Self, new: &Self) -> Vec<&'static str>;
}

/// `Fields` for a struct, listing every field. The pattern has no `..`, so a field added to the
/// type does not compile here until it is listed.
macro_rules! fields {
    ($ty:ident; $($field:ident),+ $(,)?) => {
        impl Fields for $ty {
            fn changed_fields(old: &$ty, new: &$ty) -> Vec<&'static str> {
                let $ty { $($field: _),+ } = old;
                let mut changed = Vec::new();
                $(
                    if old.$field != new.$field {
                        changed.push(stringify!($field));
                    }
                )+
                changed
            }
        }
    };
}

fields!(Window; id, created_seq, title, app_id, initial_title, initial_app_id, pid, pid_source, program,
    xwayland, x11, sandbox, workspace, output, geometry, frame, min_size, max_size, stack, focused, focus_seq,
    last_focused_ms, minimized, maximized, fullscreen, urgent, visible, floating, decorations, transient_for,
    modal, idle_inhibiting, captured, no_screencast, always_on_top, pinned, tags, icon, effects);
fields!(Workspace; id, number, name, label, special, output, home_output, active, focused, urgent, persistent,
    windows, has_fullscreen, last_window);
fields!(Output; name, description, make, model, serial, pnp_id, physical_size_mm, logical, scale, transform,
    mode, modes, focused, power, vrr, hdr, brightness, zoom, work_area, active_workspace, special_workspace, workspaces,
    overridden);
fields!(Layer; id, namespace, output, layer, geometry, anchor, exclusive_zone, keyboard_interactivity, focused,
    pid, program, effects);
fields!(ClipboardEntry; id, kind, mime, bytes, width, height, count, app_id, copied_unix_ms, preview, files);
fields!(Bind; id, chord, description, source, action, owner, app_id, on, origin, value, default_value);

/// An object of a keyed topic.
pub trait Object: Clone + PartialEq + Fields {
    const TOPIC: Topic;
    fn key(&self) -> Key;
    fn is(&self, key: &Key) -> bool;
    fn added(&self) -> Event;
    fn changed(&self, changed: Vec<String>) -> Event;
    fn removed(key: &Key) -> Event;
}

fn name(key: &Key) -> String {
    match key {
        Key::Name(name) => name.clone(),
        Key::Layer(id) | Key::Clip(id) => id.to_string(),
    }
}

impl Object for Window {
    const TOPIC: Topic = Topic::Windows;
    fn key(&self) -> Key {
        Key::Name(self.id.clone())
    }
    fn is(&self, key: &Key) -> bool {
        matches!(key, Key::Name(id) if *id == self.id)
    }
    fn added(&self) -> Event {
        Event::WindowOpened { window: self.clone() }
    }
    fn changed(&self, changed: Vec<String>) -> Event {
        Event::WindowChanged {
            window: self.clone(),
            changed,
        }
    }
    fn removed(key: &Key) -> Event {
        Event::WindowClosed { id: name(key) }
    }
}

impl Object for Workspace {
    const TOPIC: Topic = Topic::Workspaces;
    fn key(&self) -> Key {
        Key::Name(self.id.clone())
    }
    fn is(&self, key: &Key) -> bool {
        matches!(key, Key::Name(id) if *id == self.id)
    }
    fn added(&self) -> Event {
        Event::WorkspaceCreated {
            workspace: self.clone(),
        }
    }
    fn changed(&self, changed: Vec<String>) -> Event {
        Event::WorkspaceChanged {
            workspace: self.clone(),
            changed,
        }
    }
    fn removed(key: &Key) -> Event {
        Event::WorkspaceRemoved { id: name(key) }
    }
}

impl Object for Output {
    const TOPIC: Topic = Topic::Outputs;
    fn key(&self) -> Key {
        Key::Name(self.name.clone())
    }
    fn is(&self, key: &Key) -> bool {
        matches!(key, Key::Name(name) if *name == self.name)
    }
    fn added(&self) -> Event {
        Event::OutputAdded { output: self.clone() }
    }
    fn changed(&self, changed: Vec<String>) -> Event {
        Event::OutputChanged {
            output: self.clone(),
            changed,
        }
    }
    fn removed(key: &Key) -> Event {
        Event::OutputRemoved { name: name(key) }
    }
}

impl Object for Layer {
    const TOPIC: Topic = Topic::Layers;
    fn key(&self) -> Key {
        Key::Layer(self.id)
    }
    fn is(&self, key: &Key) -> bool {
        *key == Key::Layer(self.id)
    }
    fn added(&self) -> Event {
        Event::LayerAdded { layer: self.clone() }
    }
    fn changed(&self, changed: Vec<String>) -> Event {
        Event::LayerChanged {
            layer: self.clone(),
            changed,
        }
    }
    fn removed(key: &Key) -> Event {
        Event::LayerRemoved {
            id: match key {
                Key::Layer(id) | Key::Clip(id) => *id,
                Key::Name(name) => name.parse().unwrap_or_default(),
            },
        }
    }
}

/// Binds have no `bind-changed`: a changed bind is sent again with `bind-added`, which replaces it.
impl Object for Bind {
    const TOPIC: Topic = Topic::Binds;
    fn key(&self) -> Key {
        Key::Name(self.id.clone())
    }
    fn is(&self, key: &Key) -> bool {
        matches!(key, Key::Name(id) if *id == self.id)
    }
    fn added(&self) -> Event {
        Event::BindAdded { bind: self.clone() }
    }
    fn changed(&self, _changed: Vec<String>) -> Event {
        self.added()
    }
    fn removed(key: &Key) -> Event {
        Event::BindRemoved { id: name(key) }
    }
}

/// Entries of the clipboard history never change under their id: a changed one is sent again.
impl Object for ClipboardEntry {
    const TOPIC: Topic = Topic::Clipboard;
    fn key(&self) -> Key {
        Key::Clip(self.id)
    }
    fn is(&self, key: &Key) -> bool {
        *key == Key::Clip(self.id)
    }
    fn added(&self) -> Event {
        Event::ClipboardChanged {
            change: ClipboardChange::Added,
            id: self.id,
            entry: Some(self.clone()),
        }
    }
    fn changed(&self, _changed: Vec<String>) -> Event {
        self.added()
    }
    fn removed(key: &Key) -> Event {
        Event::ClipboardChanged {
            change: ClipboardChange::Removed,
            id: match key {
                Key::Layer(id) | Key::Clip(id) => *id,
                Key::Name(name) => name.parse().unwrap_or_default(),
            },
            entry: None,
        }
    }
}

/// What a delta did to its object, for the pending sets.
#[derive(Clone, Debug)]
enum Change {
    Upsert {
        key: Key,
        new: bool,
        fields: Vec<&'static str>,
    },
    Remove(Key),
    /// A singleton topic's new value.
    Whole,
}

/// One delta of a batch, serialised once for every subscriber.
#[derive(Clone, Debug)]
struct Delta {
    topic: Topic,
    change: Change,
    line: Vec<u8>,
    /// `window-icon-changed`, after a `window-changed` naming `"icon"`.
    icon: Option<Vec<u8>>,
}

/// One loop turn's events (02 §10.3).
#[derive(Clone, Debug)]
pub struct Batch {
    /// In the order of 02 §10.3, items 1–6.
    deltas: Vec<Delta>,
    /// Item 7, in the order they happened.
    notifications: Vec<(Topic, Vec<u8>)>,
    done: Vec<u8>,
}

impl Batch {
    /// The topics the batch has events of.
    fn topics(&self) -> TopicSet {
        self.deltas
            .iter()
            .map(|delta| delta.topic)
            .chain(self.notifications.iter().map(|(topic, _)| *topic))
            .collect()
    }
}

/// A pending entry (02 §10.5).
#[derive(Clone, Debug, PartialEq, Eq)]
enum Entry {
    /// Send the object as it is in the model: added (`new`) or changed (`fields`). `known`: the
    /// client has seen a version of it (so its removal must be sent).
    Upsert {
        new: bool,
        known: bool,
        fields: Vec<&'static str>,
    },
    /// Send its removal.
    Remove,
}

/// What a connection in pending mode is owed.
#[derive(Clone, Debug, Default)]
struct Pending {
    entries: BTreeMap<(Topic, Key), Entry>,
    /// Singleton topics to send again.
    dirty: TopicSet,
    fifo: VecDeque<Vec<u8>>,
    lost: u64,
}

impl Pending {
    /// Merges the events of `batch` a connection subscribed to `topics` would get.
    fn merge(&mut self, batch: &Batch, topics: TopicSet) {
        for delta in batch.deltas.iter().filter(|delta| topics.contains(delta.topic)) {
            match &delta.change {
                Change::Whole => self.dirty.insert(delta.topic),
                Change::Upsert { key, new, fields } => {
                    let slot = (delta.topic, key.clone());
                    match self.entries.get_mut(&slot) {
                        None => {
                            let entry = Entry::Upsert {
                                new: *new,
                                known: !*new,
                                fields: fields.clone(),
                            };
                            self.entries.insert(slot, entry);
                        }
                        Some(Entry::Upsert { fields: pending, .. }) => {
                            for field in fields {
                                if !pending.contains(field) {
                                    pending.push(field);
                                }
                            }
                        }
                        // It came back: the client has the old one, and gets the new one whole.
                        Some(entry @ Entry::Remove) => {
                            *entry = Entry::Upsert {
                                new: true,
                                known: true,
                                fields: Vec::new(),
                            };
                        }
                    }
                }
                Change::Remove(key) => {
                    let slot = (delta.topic, key.clone());
                    match self.entries.get(&slot) {
                        Some(Entry::Upsert { known: false, .. }) => {
                            // The client never saw it.
                            self.entries.remove(&slot);
                        }
                        _ => {
                            self.entries.insert(slot, Entry::Remove);
                        }
                    }
                }
            }
        }
        for (topic, line) in &batch.notifications {
            if topics.contains(*topic) {
                if self.fifo.len() >= TRANSIENT_FIFO {
                    self.fifo.pop_front();
                    self.lost += 1;
                }
                self.fifo.push_back(line.clone());
            }
        }
    }

    /// Drops what is pending of `topics`.
    fn forget(&mut self, topics: TopicSet) {
        self.entries.retain(|(topic, _), _| !topics.contains(*topic));
        self.dirty = self.dirty.difference(topics);
    }
}

/// A `subscribe` answered at the end of the turn.
#[derive(Clone, Debug)]
struct Awaiting {
    id: Option<RequestId>,
    topics: TopicSet,
    snapshot: bool,
}

/// A connection that subscribed (or asked to).
#[derive(Clone, Debug, Default)]
struct Subscriber {
    topics: TopicSet,
    pending: Option<Pending>,
    awaiting: Option<Awaiting>,
}

/// The fields of a window whose change alone is throttled during an interactive move or resize.
const GEOMETRY_FIELDS: [&str; 3] = ["geometry", "frame", "stack"];

/// The event stream's state in [`super::IpcState`].
#[derive(Debug, Default)]
pub struct Publisher {
    model: Model,
    seq: u64,
    subscribers: BTreeMap<ConnId, Subscriber>,
    /// Notifications since the last batch.
    notifications: Vec<(Topic, Vec<u8>)>,
    /// When a window's geometry was last published, for the throttle.
    geometry_at: HashMap<WindowId, Instant>,
    /// Windows whose geometry change waits for the throttle, and until when.
    deferred: BTreeMap<WindowId, Instant>,
    /// When each topic last had a delta (the cursor and activity throttles).
    topic_at: [Option<Instant>; Topic::ALL.len()],
    /// A throttle the host applied wants a turn at this time.
    wake: Option<Instant>,
}

impl Publisher {
    /// The sequence number of the last batch (`sync` reports it).
    pub fn seq(&self) -> u64 {
        self.seq
    }

    /// The model as last published.
    pub fn model(&self) -> &Model {
        &self.model
    }

    /// The topics some connection is subscribed to, or is subscribing to this turn: the topics
    /// whose objects the host builds.
    pub fn wanted(&self) -> TopicSet {
        self.subscribers.values().fold(TopicSet::NONE, |set, sub| {
            let set = set.union(sub.topics);
            match &sub.awaiting {
                Some(awaiting) => set.union(awaiting.topics),
                None => set,
            }
        })
    }

    /// The wanted topics the model does not hold yet: the host builds them in full.
    pub fn uninstalled(&self) -> TopicSet {
        self.wanted().difference(self.model.installed)
    }

    /// Nothing to do at the end of a turn.
    pub fn idle(&self) -> bool {
        self.subscribers.is_empty() && self.notifications.is_empty()
    }

    /// `conn` waits for its `subscribe` to be answered (it reads nothing more meanwhile).
    pub fn awaits(&self, conn: ConnId) -> bool {
        self.subscribers.get(&conn).is_some_and(|sub| sub.awaiting.is_some())
    }

    /// `conn` fell behind and its deltas are being merged (its `sync` waits).
    pub fn in_pending(&self, conn: ConnId) -> bool {
        self.subscribers.get(&conn).is_some_and(|sub| sub.pending.is_some())
    }

    /// `subscribe`: answered at the end of this turn by [`Publisher::answer_subscribes`].
    pub fn subscribe(&mut self, conn: ConnId, id: Option<RequestId>, topics: TopicSet, snapshot: bool) {
        self.subscribers.entry(conn).or_default().awaiting = Some(Awaiting { id, topics, snapshot });
    }

    /// `unsubscribe`: `topics` are dropped with what is pending of them; the topics left.
    pub fn unsubscribe(&mut self, conn: ConnId, topics: TopicSet) -> TopicSet {
        let left = match self.subscribers.get_mut(&conn) {
            Some(sub) => {
                sub.topics = sub.topics.difference(topics);
                if let Some(pending) = &mut sub.pending {
                    pending.forget(topics);
                }
                sub.topics
            }
            None => TopicSet::NONE,
        };
        self.forget_unwanted();
        left
    }

    /// Every subscribed connection with its topics.
    pub fn subscriptions(&self) -> impl Iterator<Item = (ConnId, TopicSet)> + '_ {
        self.subscribers.iter().map(|(conn, sub)| (*conn, sub.topics))
    }

    /// `conn` closed.
    pub fn remove(&mut self, conn: ConnId) {
        if self.subscribers.remove(&conn).is_some() {
            self.forget_unwanted();
        }
    }

    /// Topics nobody wants any more are not kept.
    fn forget_unwanted(&mut self) {
        let unwanted = self.model.installed.difference(self.wanted());
        if unwanted.contains(Topic::Windows) {
            self.geometry_at.clear();
            self.deferred.clear();
        }
        self.model.uninstall(unwanted);
        let wanted = self.wanted();
        self.notifications.retain(|(topic, _)| wanted.contains(*topic));
    }

    /// A notification (`bind-triggered`, `screenshot-taken`, `custom`) for the next batch.
    pub fn notify(&mut self, event: &Event) {
        let Some(topic) = event.topic() else {
            return;
        };
        if self.subscribers.values().any(|sub| sub.topics.contains(topic)) {
            self.notifications.push((topic, to_line(event)));
        }
    }

    /// When `topic` may have its next delta if deltas of it come at most every `interval`;
    /// `None`: now. The host throttles the cursor and the activity clock with it.
    pub fn throttled(&self, topic: Topic, interval: Duration, now: Instant) -> Option<Instant> {
        let due = self.topic_at[topic as usize]? + interval;
        (due > now).then_some(due)
    }

    /// The host wants a turn at `at` (a throttled change).
    pub fn wake_at(&mut self, at: Instant) {
        self.wake = Some(self.wake.map_or(at, |wake| wake.min(at)));
    }

    /// The next time a throttled change is due, cleared as it is read.
    pub fn take_wake(&mut self) -> Option<Instant> {
        let deferred = self.deferred.values().min().copied();
        match (self.wake.take(), deferred) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        }
    }

    /// Windows whose throttled geometry is due: the host builds them again.
    pub fn take_due_windows(&mut self, now: Instant) -> Vec<WindowId> {
        let due: Vec<WindowId> = self
            .deferred
            .iter()
            .filter(|(_, at)| **at <= now)
            .map(|(id, _)| id.clone())
            .collect();
        for id in &due {
            self.deferred.remove(id);
        }
        due
    }

    /// Compares `update` with the model: the model takes the new objects, and what changed is
    /// the turn's batch (`None` when nothing did). Topics nobody had kept so far are taken in
    /// whole without deltas, for the snapshots of their new subscribers.
    pub fn apply(&mut self, mut update: Update, now: Instant, time_ms: u64) -> Option<Batch> {
        let wanted = self.wanted();
        for topic in wanted.difference(self.model.installed).iter() {
            self.install(topic, &mut update);
        }

        let mut ups = Vec::new();
        let mut singles = Vec::new();
        let mut removes = Vec::new();
        if let Some(outputs) = update.outputs.take() {
            diff_all(&mut self.model.outputs, outputs, &mut ups, &mut removes, |_, _, _| {
                false
            });
        }
        if let Some(workspaces) = update.workspaces.take() {
            diff_all(
                &mut self.model.workspaces,
                workspaces,
                &mut ups,
                &mut removes,
                |_, _, _| false,
            );
        }
        let mut window_removes = Vec::new();
        if let Some(windows) = update.windows.take() {
            let interactive = update.interactive.as_deref();
            let (geometry_at, deferred) = (&mut self.geometry_at, &mut self.deferred);
            let mut throttle = |old: &Window, _new: &Window, fields: &[&'static str]| -> bool {
                let geometry = fields.iter().any(|field| GEOMETRY_FIELDS.contains(field));
                if !geometry {
                    return false;
                }
                let only_geometry = fields.iter().all(|field| GEOMETRY_FIELDS.contains(field));
                let last = geometry_at.get(&old.id).copied();
                if only_geometry && interactive == Some(old.id.as_str()) {
                    if let Some(due) = last.map(|last| last + GEOMETRY_INTERVAL).filter(|due| *due > now) {
                        deferred.insert(old.id.clone(), due);
                        return true;
                    }
                }
                geometry_at.insert(old.id.clone(), now);
                deferred.remove(&old.id);
                false
            };
            match windows {
                Windows::All(windows) => diff_all(
                    &mut self.model.windows,
                    windows,
                    &mut ups,
                    &mut window_removes,
                    throttle,
                ),
                Windows::Some(windows) => diff_some(&mut self.model.windows, windows, &mut ups, &mut throttle),
            }
            for delta in &window_removes {
                if let Change::Remove(Key::Name(id)) = &delta.change {
                    self.geometry_at.remove(id);
                    self.deferred.remove(id);
                }
            }
        }
        if let Some(layers) = update.layers.take() {
            diff_all(&mut self.model.layers, layers, &mut ups, &mut removes, |_, _, _| false);
        }
        if let Some(binds) = update.binds.take() {
            diff_all(&mut self.model.binds, binds, &mut ups, &mut removes, |_, _, _| false);
        }
        let clipboard_before = self.model.clipboard.len();
        let mut clipboard_cleared = false;
        if let Some(entries) = update.clipboard.take() {
            clipboard_cleared = clipboard_before > 1 && entries.is_empty();
            diff_all(&mut self.model.clipboard, entries, &mut ups, &mut removes, |_, _, _| false);
        }
        diff_one(
            &mut self.model.focus,
            update.focus.take(),
            &mut singles,
            Topic::Focus,
            |focus| Event::FocusChanged { focus },
        );
        diff_one(
            &mut self.model.keyboard,
            update.keyboard.take(),
            &mut singles,
            Topic::Keyboard,
            |keyboard| Event::KeyboardChanged { keyboard },
        );
        diff_one(
            &mut self.model.cursor,
            update.cursor.take(),
            &mut singles,
            Topic::Cursor,
            |cursor| Event::CursorChanged { cursor },
        );
        diff_one(
            &mut self.model.config,
            update.config.take(),
            &mut singles,
            Topic::Config,
            |config| Event::ConfigChanged { config },
        );
        diff_list(
            &mut self.model.capture,
            update.capture.take(),
            &mut singles,
            Topic::Capture,
            |sessions| Event::CaptureChanged { sessions },
        );
        diff_one(
            &mut self.model.session,
            update.session.take(),
            &mut singles,
            Topic::Session,
            |session| Event::SessionChanged { session },
        );
        diff_list(
            &mut self.model.input,
            update.input.take(),
            &mut singles,
            Topic::Input,
            |devices| Event::InputDevicesChanged { devices },
        );

        // 02 §10.3: additions and changes (outputs, workspaces, windows, layers, binds), the
        // singletons, then removals (windows, layers, binds, workspaces, outputs).
        ups.sort_by_key(|delta: &Delta| rank(delta.topic));
        removes.sort_by_key(|delta: &Delta| removal_rank(delta.topic));
        let mut deltas = ups;
        deltas.append(&mut singles);
        deltas.append(&mut window_removes);
        deltas.append(&mut removes);
        if clipboard_cleared && self.subscribers.values().any(|sub| sub.topics.contains(Topic::Clipboard)) {
            self.notifications.push((
                Topic::Clipboard,
                line(&Event::ClipboardChanged {
                    change: ClipboardChange::Cleared,
                    id: 0,
                    entry: None,
                }),
            ));
        }
        let notifications = std::mem::take(&mut self.notifications);
        if deltas.is_empty() && notifications.is_empty() {
            return None;
        }
        for delta in &deltas {
            self.topic_at[delta.topic as usize] = Some(now);
        }
        self.seq += 1;
        Some(Batch {
            deltas,
            notifications,
            done: to_line(&Event::Done {
                seq: self.seq,
                snapshot: false,
                time_ms,
            }),
        })
    }

    /// Takes `topic` in whole from `update` (or empty, when the host did not build it).
    fn install(&mut self, topic: Topic, update: &mut Update) {
        let model = &mut self.model;
        match topic {
            Topic::Windows => {
                model.windows = match update.windows.take() {
                    Some(Windows::All(windows) | Windows::Some(windows)) => windows,
                    None => Vec::new(),
                };
                model.windows.sort_by_key(|window| window.created_seq);
            }
            Topic::Workspaces => model.workspaces = update.workspaces.take().unwrap_or_default(),
            Topic::Outputs => model.outputs = update.outputs.take().unwrap_or_default(),
            Topic::Layers => model.layers = update.layers.take().unwrap_or_default(),
            Topic::Binds => model.binds = update.binds.take().unwrap_or_default(),
            Topic::Focus => model.focus = update.focus.take(),
            Topic::Keyboard => model.keyboard = update.keyboard.take(),
            Topic::Cursor => model.cursor = update.cursor.take(),
            Topic::Config => model.config = update.config.take(),
            Topic::Capture => model.capture = update.capture.take().unwrap_or_default(),
            Topic::Session => model.session = update.session.take(),
            Topic::Input => model.input = update.input.take().unwrap_or_default(),
            Topic::Clipboard => model.clipboard = update.clipboard.take().unwrap_or_default(),
            Topic::Custom => {}
        }
        model.installed.insert(topic);
    }

    /// Writes `batch` to every subscriber that has events in it: whole, or, for a connection
    /// that has fallen behind, into its pending set.
    pub fn fan_out<S: Sink>(&mut self, batch: &Batch, sinks: &mut BTreeMap<ConnId, S>, now: Instant) {
        let topics = batch.topics();
        for (conn, sub) in &mut self.subscribers {
            let wanted = sub.topics.intersection(topics);
            if wanted.is_empty() {
                continue;
            }
            let Some(sink) = sinks.get_mut(conn) else {
                continue;
            };
            if sub.pending.is_none() && sink.out_bytes() >= EVENT_SOFT_LIMIT {
                sub.pending = Some(Pending::default());
            }
            if let Some(pending) = &mut sub.pending {
                pending.merge(batch, sub.topics);
                continue;
            }
            for delta in batch.deltas.iter().filter(|delta| sub.topics.contains(delta.topic)) {
                sink.push(delta.line.clone(), false, now);
                if let Some(icon) = &delta.icon {
                    sink.push(icon.clone(), false, now);
                }
            }
            for (topic, line) in &batch.notifications {
                if sub.topics.contains(*topic) {
                    sink.push(line.clone(), false, now);
                }
            }
            sink.push(batch.done.clone(), false, now);
        }
    }

    /// Writes the pending sets of connections whose output drained below [`EVENT_LOW_WATER`];
    /// returns them.
    pub fn flush_drained<S: Sink>(
        &mut self,
        sinks: &mut BTreeMap<ConnId, S>,
        now: Instant,
        time_ms: u64,
    ) -> Vec<ConnId> {
        let mut flushed = Vec::new();
        for (conn, sub) in &mut self.subscribers {
            let Some(sink) = sinks.get_mut(conn) else {
                continue;
            };
            if sub.pending.is_some() && sink.out_bytes() < EVENT_LOW_WATER {
                let pending = sub.pending.take().unwrap_or_default();
                flush(&self.model, self.seq, time_ms, sub.topics, pending, sink, now);
                flushed.push(*conn);
            }
        }
        flushed
    }

    /// Answers the turn's `subscribe`s: a connection behind first gets its pending set (whatever
    /// its output), then the reply, then the snapshot of its new topics and `done {snapshot:
    /// true}`. Returns the connections answered.
    pub fn answer_subscribes<S: Sink>(
        &mut self,
        sinks: &mut BTreeMap<ConnId, S>,
        now: Instant,
        time_ms: u64,
    ) -> Vec<ConnId> {
        let mut answered = Vec::new();
        for (conn, sub) in &mut self.subscribers {
            let Some(awaiting) = sub.awaiting.take() else {
                continue;
            };
            answered.push(*conn);
            let Some(sink) = sinks.get_mut(conn) else {
                continue;
            };
            if let Some(pending) = sub.pending.take() {
                flush(&self.model, self.seq, time_ms, sub.topics, pending, sink, now);
            }
            let new = awaiting.topics.difference(sub.topics);
            sub.topics = sub.topics.union(awaiting.topics);
            let reply = SubscribeReply {
                topics: sub.topics.iter().collect(),
                seq: self.seq,
            };
            sink.push(to_line(&Reply::ok(awaiting.id, &reply)), true, now);
            if awaiting.snapshot {
                for line in snapshot(&self.model, new) {
                    sink.push(line, false, now);
                }
                let done = Event::Done {
                    seq: self.seq,
                    snapshot: true,
                    time_ms,
                };
                sink.push(to_line(&done), false, now);
            }
        }
        answered
    }
}

/// The reply of `unsubscribe`.
pub fn unsubscribe_reply(left: TopicSet) -> UnsubscribeReply {
    UnsubscribeReply {
        topics: left.iter().collect(),
    }
}

/// The order of additions and changes in items 1–4 of 02 §10.3.
fn rank(topic: Topic) -> u8 {
    match topic {
        Topic::Outputs => 0,
        Topic::Workspaces => 1,
        Topic::Windows => 2,
        Topic::Layers => 3,
        Topic::Binds => 4,
        _ => 5,
    }
}

/// The removal order of 02 §10.3 item 6 among the topics `removes` holds (windows are kept
/// apart and come first): layers, binds, workspaces, outputs.
fn removal_rank(topic: Topic) -> u8 {
    match topic {
        Topic::Layers => 0,
        Topic::Binds => 1,
        Topic::Workspaces => 2,
        Topic::Outputs => 3,
        _ => 4,
    }
}

fn line<T: Serialize>(event: &T) -> Vec<u8> {
    to_line(event)
}

/// The deltas of an object that is new, or differs in `fields`.
fn upsert<T: Object>(object: &T, new: bool, fields: Vec<&'static str>) -> Delta {
    let (line, icon) = if new {
        (line(&object.added()), None)
    } else {
        let names: Vec<String> = fields.iter().map(|field| (*field).to_owned()).collect();
        let event = object.changed(names);
        // 02 §10.3: an icon change also gets the dedicated event, for icon caches.
        let icon = match (&event, fields.contains(&"icon")) {
            (Event::WindowChanged { window, .. }, true) => Some(line(&Event::WindowIconChanged {
                id: window.id.clone(),
                icon: window.icon.clone(),
            })),
            _ => None,
        };
        (line(&event), icon)
    };
    Delta {
        topic: T::TOPIC,
        change: Change::Upsert {
            key: object.key(),
            new,
            fields,
        },
        line,
        icon,
    }
}

fn remove<T: Object>(key: Key) -> Delta {
    Delta {
        topic: T::TOPIC,
        line: line(&T::removed(&key)),
        change: Change::Remove(key),
        icon: None,
    }
}

/// Compares a whole new list with the model's. `keep_old` may keep an object's old version (the
/// geometry throttle): no delta then.
fn diff_all<T: Object>(
    model: &mut Vec<T>,
    new: Vec<T>,
    ups: &mut Vec<Delta>,
    removes: &mut Vec<Delta>,
    mut keep_old: impl FnMut(&T, &T, &[&'static str]) -> bool,
) {
    let old = std::mem::take(model);
    let mut seen = vec![false; old.len()];
    for object in new {
        let key = object.key();
        let found = old
            .iter()
            .enumerate()
            .find(|(index, prev)| !seen[*index] && prev.is(&key));
        match found {
            None => {
                ups.push(upsert(&object, true, Vec::new()));
                model.push(object);
            }
            Some((index, prev)) => {
                seen[index] = true;
                if *prev == object {
                    model.push(object);
                    continue;
                }
                let fields = T::changed_fields(prev, &object);
                if keep_old(prev, &object, &fields) {
                    model.push(prev.clone());
                } else {
                    ups.push(upsert(&object, false, fields));
                    model.push(object);
                }
            }
        }
    }
    for (index, prev) in old.into_iter().enumerate() {
        if !seen[index] {
            removes.push(remove::<T>(prev.key()));
        }
    }
}

/// Compares some new windows with the model's; a window the model does not have is new, and goes
/// in `created_seq` order.
fn diff_some(
    model: &mut Vec<Window>,
    new: Vec<Window>,
    ups: &mut Vec<Delta>,
    keep_old: &mut impl FnMut(&Window, &Window, &[&'static str]) -> bool,
) {
    for window in new {
        match model.iter().position(|prev| prev.id == window.id) {
            None => {
                ups.push(upsert(&window, true, Vec::new()));
                let at = model.partition_point(|prev| prev.created_seq <= window.created_seq);
                model.insert(at, window);
            }
            Some(index) => {
                let prev = &model[index];
                if *prev == window {
                    continue;
                }
                let fields = Window::changed_fields(prev, &window);
                if !keep_old(prev, &window, &fields) {
                    ups.push(upsert(&window, false, fields));
                    model[index] = window;
                }
            }
        }
    }
}

/// A singleton topic's new value.
fn diff_one<T: Clone + PartialEq>(
    slot: &mut Option<T>,
    new: Option<T>,
    singles: &mut Vec<Delta>,
    topic: Topic,
    event: impl FnOnce(T) -> Event,
) {
    let Some(new) = new else {
        return;
    };
    if slot.as_ref() == Some(&new) {
        return;
    }
    *slot = Some(new.clone());
    singles.push(Delta {
        topic,
        change: Change::Whole,
        line: line(&event(new)),
        icon: None,
    });
}

/// A topic that is one small list sent whole (capture sessions, input devices).
fn diff_list<T: Clone + PartialEq>(
    slot: &mut Vec<T>,
    new: Option<Vec<T>>,
    singles: &mut Vec<Delta>,
    topic: Topic,
    event: impl FnOnce(Vec<T>) -> Event,
) {
    let Some(new) = new else {
        return;
    };
    if *slot == new {
        return;
    }
    *slot = new.clone();
    singles.push(Delta {
        topic,
        change: Change::Whole,
        line: line(&event(new)),
        icon: None,
    });
}

/// The snapshot events of `topics` from `model` (02 §10.2), in the order of 02 §10.3.
fn snapshot(model: &Model, topics: TopicSet) -> Vec<Vec<u8>> {
    let mut lines = Vec::new();
    let mut push = |topic: Topic, event: Option<Event>| {
        if let Some(event) = event.filter(|_| topics.contains(topic)) {
            lines.push(line(&event));
        }
    };
    push(
        Topic::Outputs,
        Some(Event::OutputsSnapshot {
            outputs: model.outputs.clone(),
        }),
    );
    push(
        Topic::Workspaces,
        Some(Event::WorkspacesSnapshot {
            workspaces: model.workspaces.clone(),
        }),
    );
    push(
        Topic::Windows,
        Some(Event::WindowsSnapshot {
            windows: model.windows.clone(),
        }),
    );
    push(
        Topic::Layers,
        Some(Event::LayersSnapshot {
            layers: model.layers.clone(),
        }),
    );
    push(
        Topic::Binds,
        Some(Event::BindsSnapshot {
            binds: model.binds.clone(),
        }),
    );
    push(
        Topic::Focus,
        model.focus.clone().map(|focus| Event::FocusChanged { focus }),
    );
    push(
        Topic::Keyboard,
        model
            .keyboard
            .clone()
            .map(|keyboard| Event::KeyboardChanged { keyboard }),
    );
    push(
        Topic::Cursor,
        model.cursor.clone().map(|cursor| Event::CursorChanged { cursor }),
    );
    push(
        Topic::Config,
        model.config.clone().map(|config| Event::ConfigChanged { config }),
    );
    push(
        Topic::Capture,
        Some(Event::CaptureChanged {
            sessions: model.capture.clone(),
        }),
    );
    push(
        Topic::Session,
        model.session.clone().map(|session| Event::SessionChanged { session }),
    );
    push(
        Topic::Input,
        Some(Event::InputDevicesChanged {
            devices: model.input.clone(),
        }),
    );
    push(
        Topic::Clipboard,
        Some(Event::ClipboardSnapshot {
            entries: model.clipboard.clone(),
        }),
    );
    lines
}

/// The line of a pending entry's object as the model has it now.
fn pending_line<T: Object>(list: &[T], key: &Key, new: bool, fields: &[&'static str]) -> Option<Delta> {
    let object = list.iter().find(|object| object.is(key))?;
    Some(upsert(object, new, fields.to_vec()))
}

/// Writes a pending set from the current model (02 §10.5): its objects in the order of 02 §10.3,
/// the notifications, `events-lost`, then `done`.
fn flush<S: Sink>(
    model: &Model,
    seq: u64,
    time_ms: u64,
    topics: TopicSet,
    pending: Pending,
    sink: &mut S,
    now: Instant,
) {
    let Pending {
        entries,
        dirty,
        fifo,
        lost,
    } = pending;
    let upserts = [
        Topic::Outputs,
        Topic::Workspaces,
        Topic::Windows,
        Topic::Layers,
        Topic::Binds,
        Topic::Clipboard,
    ];
    for topic in upserts {
        for ((_, key), entry) in entries.iter().filter(|((of, _), _)| *of == topic) {
            let Entry::Upsert { new, fields, .. } = entry else {
                continue;
            };
            let delta = match topic {
                Topic::Outputs => pending_line(&model.outputs, key, *new, fields),
                Topic::Workspaces => pending_line(&model.workspaces, key, *new, fields),
                Topic::Windows => pending_line(&model.windows, key, *new, fields),
                Topic::Layers => pending_line(&model.layers, key, *new, fields),
                Topic::Clipboard => pending_line(&model.clipboard, key, *new, fields),
                _ => pending_line(&model.binds, key, *new, fields),
            };
            if let Some(delta) = delta {
                sink.push(delta.line, false, now);
                if let Some(icon) = delta.icon {
                    sink.push(icon, false, now);
                }
            }
        }
    }
    let singles = [
        (
            Topic::Focus,
            model.focus.clone().map(|focus| Event::FocusChanged { focus }),
        ),
        (
            Topic::Keyboard,
            model
                .keyboard
                .clone()
                .map(|keyboard| Event::KeyboardChanged { keyboard }),
        ),
        (
            Topic::Cursor,
            model.cursor.clone().map(|cursor| Event::CursorChanged { cursor }),
        ),
        (
            Topic::Config,
            model.config.clone().map(|config| Event::ConfigChanged { config }),
        ),
        (
            Topic::Capture,
            Some(Event::CaptureChanged {
                sessions: model.capture.clone(),
            }),
        ),
        (
            Topic::Session,
            model.session.clone().map(|session| Event::SessionChanged { session }),
        ),
        (
            Topic::Input,
            Some(Event::InputDevicesChanged {
                devices: model.input.clone(),
            }),
        ),
    ];
    for (topic, event) in singles {
        if let Some(event) = event.filter(|_| dirty.contains(topic) && topics.contains(topic)) {
            sink.push(line(&event), false, now);
        }
    }
    let removals = [
        Topic::Windows,
        Topic::Layers,
        Topic::Binds,
        Topic::Workspaces,
        Topic::Outputs,
        Topic::Clipboard,
    ];
    for topic in removals {
        for ((_, key), entry) in entries.iter().filter(|((of, _), _)| *of == topic) {
            if *entry == Entry::Remove {
                let event = match topic {
                    Topic::Windows => Window::removed(key),
                    Topic::Layers => Layer::removed(key),
                    Topic::Binds => Bind::removed(key),
                    Topic::Workspaces => Workspace::removed(key),
                    Topic::Clipboard => ClipboardEntry::removed(key),
                    _ => Output::removed(key),
                };
                sink.push(line(&event), false, now);
            }
        }
    }
    for notification in fifo {
        sink.push(notification, false, now);
    }
    if lost > 0 {
        sink.push(line(&Event::EventsLost { count: lost }), false, now);
    }
    let done = Event::Done {
        seq,
        snapshot: false,
        time_ms,
    };
    sink.push(line(&done), false, now);
}

#[cfg(test)]
mod tests;
