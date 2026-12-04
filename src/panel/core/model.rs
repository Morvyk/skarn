//! The replicas of the panel helper's domains (01 §5.2): what the drawing areas read.
//!
//! The helper publishes each domain as a snapshot and then deltas, closed by `Done`. Nothing the
//! helper sends changes what the UI sees until its `Done`: the link's callback only stages, and
//! [`PanelModel::apply_done`] applies everything staged since the previous `Done` at once, from
//! `panel_refresh`, so a batch is atomic and the UI hears of it once. A `Snapshot` replaces its
//! domain at that `Done`: the objects it did not upsert are gone then, not before, so a domain
//! that was stale (its helper died) keeps showing until its fresh copy replaces it, without an
//! empty state in between.
//!
//! The property the tests check (as `ipc/tests/replica.rs` does for the IPC): a replica fed a
//! snapshot and every delta after it equals one fed a fresh snapshot.

use std::collections::BTreeMap;

use skarn_panel_proto::{
    common::DomainSet,
    panel::{
        App, AppId, AudioDefaults, AudioDevice, AudioNode, Batteries, BtAdapter, BtAdapterId, BtDevice, BtDeviceId,
        BtPrompt, BtStatus, ClipEntry, ClipId, DeviceId, Domain, Event, Favourites, ItemId, NetDevice, NetDeviceId, NetPrompt,
        NetRow, NetRowId, NetStatus, NodeId, NotifId, Notification, Object, ObjectRef, Player, PlayerId, PowerCaps,
        Prefs, PromptId, Stats, TrayItem, WallpaperFolder, WallpaperId, WallpaperItem, Weather,
    },
};

/// The most operations staged before a `Done`: more than the largest snapshot the bounds allow
/// (20 000 wallpapers), and a helper that never closes its batches cannot grow Skarn's memory
/// without limit.
pub const MAX_STAGED: usize = 32 * 1024;

/// An object's identity in its domain: the id of a listed object, the kind of a singleton.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ObjectKey {
    App(AppId),
    Favourites,
    TrayItem(ItemId),
    Notification(NotifId),
    Prefs,
    AudioNode(NodeId),
    AudioDevice(DeviceId),
    AudioDefaults,
    Player(PlayerId),
    Stats,
    Weather,
    ClipEntry(ClipId),
    WallpaperFolder,
    Wallpaper(WallpaperId),
    PowerCaps,
    NetStatus,
    NetDevice(NetDeviceId),
    NetRow(NetRowId),
    NetPrompt(PromptId),
    BtStatus,
    BtAdapter(BtAdapterId),
    BtDevice(BtDeviceId),
    BtPrompt(PromptId),
    Batteries,
}

/// How many kinds of object there are ([`ObjectKey::kind`]).
const KINDS: usize = 24;

impl ObjectKey {
    /// The key of `object`.
    pub fn of(object: &Object) -> ObjectKey {
        match object {
            Object::App(app) => ObjectKey::App(app.id.clone()),
            Object::Favourites(_) => ObjectKey::Favourites,
            Object::TrayItem(item) => ObjectKey::TrayItem(item.id),
            Object::Notification(notification) => ObjectKey::Notification(notification.id),
            Object::Prefs(_) => ObjectKey::Prefs,
            Object::AudioNode(node) => ObjectKey::AudioNode(node.id),
            Object::AudioDevice(device) => ObjectKey::AudioDevice(device.id),
            Object::AudioDefaults(_) => ObjectKey::AudioDefaults,
            Object::Player(player) => ObjectKey::Player(player.id),
            Object::Stats(_) => ObjectKey::Stats,
            Object::Weather(_) => ObjectKey::Weather,
            Object::ClipEntry(entry) => ObjectKey::ClipEntry(entry.id),
            Object::WallpaperFolder(_) => ObjectKey::WallpaperFolder,
            Object::Wallpaper(item) => ObjectKey::Wallpaper(item.id),
            Object::PowerCaps(_) => ObjectKey::PowerCaps,
            Object::NetStatus(_) => ObjectKey::NetStatus,
            Object::NetDevice(device) => ObjectKey::NetDevice(device.id),
            Object::NetRow(row) => ObjectKey::NetRow(row.id),
            Object::NetPrompt(prompt) => ObjectKey::NetPrompt(prompt.id),
            Object::BtStatus(_) => ObjectKey::BtStatus,
            Object::BtAdapter(adapter) => ObjectKey::BtAdapter(adapter.id),
            Object::BtDevice(device) => ObjectKey::BtDevice(device.id),
            Object::BtPrompt(prompt) => ObjectKey::BtPrompt(prompt.id),
            Object::Batteries(_) => ObjectKey::Batteries,
        }
    }

    /// The key `reference` names.
    pub fn of_ref(reference: &ObjectRef) -> ObjectKey {
        match reference {
            ObjectRef::App(id) => ObjectKey::App(id.clone()),
            ObjectRef::TrayItem(id) => ObjectKey::TrayItem(*id),
            ObjectRef::Notification(id) => ObjectKey::Notification(*id),
            ObjectRef::AudioNode(id) => ObjectKey::AudioNode(*id),
            ObjectRef::AudioDevice(id) => ObjectKey::AudioDevice(*id),
            ObjectRef::Player(id) => ObjectKey::Player(*id),
            ObjectRef::ClipEntry(id) => ObjectKey::ClipEntry(*id),
            ObjectRef::Wallpaper(id) => ObjectKey::Wallpaper(*id),
            ObjectRef::NetDevice(id) => ObjectKey::NetDevice(*id),
            ObjectRef::NetRow(id) => ObjectKey::NetRow(*id),
            ObjectRef::NetPrompt(id) => ObjectKey::NetPrompt(*id),
            ObjectRef::BtAdapter(id) => ObjectKey::BtAdapter(*id),
            ObjectRef::BtDevice(id) => ObjectKey::BtDevice(*id),
            ObjectRef::BtPrompt(id) => ObjectKey::BtPrompt(*id),
        }
    }

    /// The kind of object, as an index of the per-kind counts.
    fn kind(&self) -> usize {
        match self {
            ObjectKey::App(_) => 0,
            ObjectKey::Favourites => 1,
            ObjectKey::TrayItem(_) => 2,
            ObjectKey::Notification(_) => 3,
            ObjectKey::Prefs => 4,
            ObjectKey::AudioNode(_) => 5,
            ObjectKey::AudioDevice(_) => 6,
            ObjectKey::AudioDefaults => 7,
            ObjectKey::Player(_) => 8,
            ObjectKey::Stats => 9,
            ObjectKey::Weather => 10,
            ObjectKey::ClipEntry(_) => 11,
            ObjectKey::WallpaperFolder => 12,
            ObjectKey::Wallpaper(_) => 13,
            ObjectKey::PowerCaps => 14,
            ObjectKey::NetStatus => 15,
            ObjectKey::NetDevice(_) => 16,
            ObjectKey::NetRow(_) => 17,
            ObjectKey::NetPrompt(_) => 18,
            ObjectKey::BtStatus => 19,
            ObjectKey::BtAdapter(_) => 20,
            ObjectKey::BtDevice(_) => 21,
            ObjectKey::BtPrompt(_) => 22,
            ObjectKey::Batteries => 23,
        }
    }
}

/// One domain's replica.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Replica {
    objects: BTreeMap<ObjectKey, Object>,
    /// A snapshot of this domain has been applied since the panel was switched on.
    pub synced: bool,
    /// The helper that published it is gone; its next snapshot replaces it (the UI dims what it
    /// shows of it and disables its controls).
    pub stale: bool,
}

impl Replica {
    /// The objects, in key order.
    pub fn objects(&self) -> impl Iterator<Item = &Object> {
        self.objects.values()
    }

    /// The object of `key`.
    pub fn get(&self, key: &ObjectKey) -> Option<&Object> {
        self.objects.get(key)
    }

    pub fn len(&self) -> usize {
        self.objects.len()
    }

    pub fn is_empty(&self) -> bool {
        self.objects.is_empty()
    }
}

/// What the helper sent since the last `Done`, in order.
#[derive(Clone, Debug, PartialEq)]
#[allow(clippy::large_enum_variant)]
pub enum Staged {
    Snapshot(Domain),
    Upsert(Object),
    Remove(ObjectRef),
    Event(Event),
}

/// A batch that breaks the protocol (01 §4.5, §5.7).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ModelError {
    /// A `Snapshot` of a domain whose snapshot is still open.
    SnapshotOpen(Domain),
    /// More objects of one kind than the bounds allow.
    TooMany(Domain),
    /// More than [`MAX_STAGED`] operations without a `Done`.
    Unclosed,
}

impl std::fmt::Display for ModelError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ModelError::SnapshotOpen(domain) => write!(f, "a second snapshot of {domain:?} before its Done"),
            ModelError::TooMany(domain) => write!(f, "more objects in {domain:?} than the bounds allow"),
            ModelError::Unclosed => write!(f, "more than {MAX_STAGED} changes without a Done"),
        }
    }
}

/// What a `Done` applied.
#[derive(Debug, Default, PartialEq)]
pub struct Applied {
    /// The domains that changed.
    pub changed: DomainSet,
    /// The batch's events, in order.
    pub events: Vec<Event>,
}

/// The replicas of the helper's fourteen domains (01 §5.2), and what is staged for the next
/// `Done`.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct PanelModel {
    domains: [Replica; Domain::ALL.len()],
    /// Objects per [`ObjectKey::kind`], for the bounds.
    counts: [usize; KINDS],
    staged: Vec<Staged>,
    /// The domains whose snapshot is open (staged, not yet closed by a `Done`).
    open: DomainSet,
}

/// Typed readers of one kind of listed object: all of them in id order, and one by id.
macro_rules! listed {
    ($all:ident, $one:ident, $domain:ident, $variant:ident, $id:ty, $ty:ty) => {
        pub fn $all(&self) -> impl Iterator<Item = &$ty> {
            self.domain(Domain::$domain)
                .objects()
                .filter_map(|object| match object {
                    Object::$variant(value) => Some(value),
                    _ => None,
                })
        }

        pub fn $one(&self, id: &$id) -> Option<&$ty> {
            match self.domain(Domain::$domain).get(&ObjectKey::$variant(id.clone())) {
                Some(Object::$variant(value)) => Some(value),
                _ => None,
            }
        }
    };
}

/// A typed reader of a singleton.
macro_rules! singleton {
    ($name:ident, $domain:ident, $variant:ident, $ty:ty) => {
        pub fn $name(&self) -> Option<&$ty> {
            match self.domain(Domain::$domain).get(&ObjectKey::$variant) {
                Some(Object::$variant(value)) => Some(value),
                _ => None,
            }
        }
    };
}

impl PanelModel {
    /// The replica of `domain`.
    pub fn domain(&self, domain: Domain) -> &Replica {
        &self.domains[domain as usize]
    }

    listed!(apps, app, Apps, App, AppId, App);
    listed!(tray_items, tray_item, Tray, TrayItem, ItemId, TrayItem);
    listed!(
        notifications,
        notification,
        Notifications,
        Notification,
        NotifId,
        Notification
    );
    listed!(audio_nodes, audio_node, Audio, AudioNode, NodeId, AudioNode);
    listed!(audio_devices, audio_device, Audio, AudioDevice, DeviceId, AudioDevice);
    listed!(players, player, Players, Player, PlayerId, Player);
    listed!(clip_entries, clip_entry, Clipboard, ClipEntry, ClipId, ClipEntry);
    listed!(wallpapers, wallpaper, Wallpapers, Wallpaper, WallpaperId, WallpaperItem);
    singleton!(favourites, Favourites, Favourites, Favourites);
    singleton!(prefs, Prefs, Prefs, Prefs);
    singleton!(audio_defaults, Audio, AudioDefaults, AudioDefaults);
    singleton!(stats, Stats, Stats, Stats);
    singleton!(weather, Weather, Weather, Weather);
    singleton!(wallpaper_folder, Wallpapers, WallpaperFolder, WallpaperFolder);
    singleton!(power_caps, Power, PowerCaps, PowerCaps);
    // The network and Bluetooth domains (05 §2.2): the components copy what they draw from these
    // in `model_changed`.
    singleton!(net_status, Network, NetStatus, NetStatus);
    listed!(net_devices, net_device, Network, NetDevice, NetDeviceId, NetDevice);
    listed!(net_rows, net_row, Network, NetRow, NetRowId, NetRow);
    listed!(net_prompts, net_prompt, Network, NetPrompt, PromptId, NetPrompt);
    singleton!(bt_status, Bluetooth, BtStatus, BtStatus);
    listed!(bt_adapters, bt_adapter, Bluetooth, BtAdapter, BtAdapterId, BtAdapter);
    listed!(bt_devices, bt_device, Bluetooth, BtDevice, BtDeviceId, BtDevice);
    listed!(bt_prompts, bt_prompt, Bluetooth, BtPrompt, PromptId, BtPrompt);
    // Every device with a battery, for the control centre.
    singleton!(batteries, Batteries, Batteries, Batteries);

    /// Stages `op` for the next `Done`.
    pub fn stage(&mut self, op: Staged) -> Result<(), ModelError> {
        if self.staged.len() >= MAX_STAGED {
            return Err(ModelError::Unclosed);
        }
        if let Staged::Snapshot(domain) = op {
            if self.open.contains(domain.set()) {
                return Err(ModelError::SnapshotOpen(domain));
            }
            self.open |= domain.set();
        }
        self.staged.push(op);
        Ok(())
    }

    /// How many operations wait for the next `Done`.
    pub fn staged(&self) -> usize {
        self.staged.len()
    }

    /// Applies everything staged since the previous `Done`, in order. A snapshot clears its
    /// domain where it stands in the batch, so its upserts refill it and whatever it did not
    /// upsert is gone once the batch is applied; its domain is then synced and no longer stale.
    ///
    /// A batch breaking a bound is an error that ends the link; what it applied up to there
    /// stays, and turns stale with the link.
    pub fn apply_done(&mut self) -> Result<Applied, ModelError> {
        let mut applied = Applied::default();
        let mut snapshots = DomainSet::empty();
        self.open = DomainSet::empty();
        for op in std::mem::take(&mut self.staged) {
            match op {
                Staged::Snapshot(domain) => {
                    let replica = &mut self.domains[domain as usize];
                    for key in replica.objects.keys() {
                        self.counts[key.kind()] -= 1;
                    }
                    replica.objects.clear();
                    snapshots |= domain.set();
                    applied.changed |= domain.set();
                }
                Staged::Upsert(object) => {
                    let domain = object.domain();
                    let key = ObjectKey::of(&object);
                    let kind = key.kind();
                    let replica = &mut self.domains[domain as usize];
                    if !replica.objects.contains_key(&key) {
                        if object.max_count().is_some_and(|max| self.counts[kind] >= max) {
                            return Err(ModelError::TooMany(domain));
                        }
                        self.counts[kind] += 1;
                    }
                    replica.objects.insert(key, object);
                    applied.changed |= domain.set();
                }
                Staged::Remove(reference) => {
                    let domain = reference.domain();
                    let key = ObjectKey::of_ref(&reference);
                    // Removing what is not there is not an error (01 §5.2).
                    if self.domains[domain as usize].objects.remove(&key).is_some() {
                        self.counts[key.kind()] -= 1;
                        applied.changed |= domain.set();
                    }
                }
                Staged::Event(event) => applied.events.push(event),
            }
        }
        for domain in Domain::ALL {
            if snapshots.contains(domain.set()) {
                let replica = &mut self.domains[domain as usize];
                replica.synced = true;
                replica.stale = false;
            }
        }
        Ok(applied)
    }

    /// The helper is gone: what was staged is dropped (its batch never closed), and every domain
    /// that holds anything or was synced turns stale until the next helper's snapshot. Returns
    /// the domains that turned stale.
    pub fn mark_stale(&mut self) -> DomainSet {
        self.staged.clear();
        self.open = DomainSet::empty();
        let mut changed = DomainSet::empty();
        for domain in Domain::ALL {
            let replica = &mut self.domains[domain as usize];
            if !replica.stale && (replica.synced || !replica.objects.is_empty()) {
                replica.stale = true;
                changed |= domain.set();
            }
        }
        changed
    }

    /// The panel was switched off: everything goes. Returns the domains that held anything or
    /// were synced.
    pub fn clear(&mut self) -> DomainSet {
        let mut changed = DomainSet::empty();
        for domain in Domain::ALL {
            let replica = &self.domains[domain as usize];
            if replica.synced || replica.stale || !replica.objects.is_empty() {
                changed |= domain.set();
            }
        }
        *self = PanelModel::default();
        changed
    }
}

/// What the tests of the core build objects and randomness with.
#[cfg(test)]
pub(crate) mod tests_support {
    use skarn_panel_proto::panel::{
        App, AppId, BtAdapterId, BtDevice, BtDeviceId, BtKind, BtOp, BtProfiles, ConnState, GpuStats, IconRef, Launch,
        MainCategories, NetDeviceId, NetRow, NetRowId, RowKind, Stats, WifiSecurity,
    };

    /// A small deterministic generator (xorshift64*): the tests need no crate for randomness,
    /// and a failure replays from its seed.
    pub(crate) struct Rng(u64);

    impl Rng {
        pub(crate) fn new(seed: u64) -> Rng {
            Rng(seed.max(1))
        }

        pub(crate) fn next(&mut self) -> u64 {
            self.0 ^= self.0 >> 12;
            self.0 ^= self.0 << 25;
            self.0 ^= self.0 >> 27;
            self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
        }

        pub(crate) fn below(&mut self, n: u64) -> u64 {
            self.next() % n
        }
    }

    pub(crate) fn app(id: &str, name: &str) -> App {
        App {
            id: AppId(id.into()),
            name: name.into(),
            generic_name: String::new(),
            comment: String::new(),
            keywords: Vec::new(),
            icon: IconRef::None,
            categories: MainCategories::empty(),
            startup_wm_class: None,
            launch: Launch::Exec {
                argv: vec![id.into()],
                cwd: None,
                terminal: false,
            },
            actions: Vec::new(),
            path: format!("/usr/share/applications/{id}.desktop"),
        }
    }

    pub(crate) fn net_row(id: u64, name: &str) -> NetRow {
        NetRow {
            id: NetRowId(id),
            device: NetDeviceId(1),
            kind: RowKind::Wifi,
            name: name.into(),
            ssid: name.as_bytes().to_vec(),
            signal: 70,
            security: WifiSecurity::Wpa2Psk,
            in_range: true,
            hidden: false,
            known: None,
            conn: ConnState::Idle,
            failure: None,
            active: None,
        }
    }

    pub(crate) fn bt_device(id: u64, name: &str) -> BtDevice {
        BtDevice {
            id: BtDeviceId(id),
            adapter: BtAdapterId(1),
            address: format!("AA:BB:CC:DD:EE:{id:02X}"),
            name: name.into(),
            named: true,
            kind: BtKind::Headphones,
            paired: false,
            trusted: false,
            blocked: false,
            connected: false,
            rssi: Some(-60),
            battery: None,
            profiles: BtProfiles::AUDIO,
            op: BtOp::Idle,
            failure: None,
        }
    }

    pub(crate) fn stats(ram_used: u64) -> Stats {
        Stats {
            cpu_percent: Some(1.0),
            ram_used,
            ram_total: 1 << 34,
            gpu: GpuStats::None,
            sampled_mono_us: ram_used,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{tests_support::*, *};

    fn names(model: &PanelModel) -> Vec<(String, String)> {
        model.apps().map(|app| (app.id.0.clone(), app.name.clone())).collect()
    }

    #[test]
    fn nothing_changes_before_the_done() {
        let mut model = PanelModel::default();
        model.stage(Staged::Snapshot(Domain::Apps)).unwrap();
        model.stage(Staged::Upsert(Object::App(app("a", "A")))).unwrap();
        model.stage(Staged::Upsert(Object::Stats(stats(1)))).unwrap();
        assert!(model.apps().next().is_none());
        assert!(!model.domain(Domain::Apps).synced);
        let applied = model.apply_done().unwrap();
        assert_eq!(applied.changed, DomainSet::APPS | DomainSet::STATS);
        assert_eq!(names(&model), [("a".into(), "A".into())]);
        assert!(model.domain(Domain::Apps).synced);
        assert!(!model.domain(Domain::Stats).synced, "no snapshot of Stats yet");
        assert_eq!(model.stats(), Some(&stats(1)));
    }

    #[test]
    fn a_second_snapshot_before_the_done_is_refused() {
        let mut model = PanelModel::default();
        model.stage(Staged::Snapshot(Domain::Tray)).unwrap();
        assert_eq!(
            model.stage(Staged::Snapshot(Domain::Tray)),
            Err(ModelError::SnapshotOpen(Domain::Tray))
        );
        model.stage(Staged::Snapshot(Domain::Apps)).unwrap();
        model.apply_done().unwrap();
        model.stage(Staged::Snapshot(Domain::Tray)).unwrap();
    }

    #[test]
    fn the_bounds_hold_per_kind() {
        let mut model = PanelModel::default();
        for n in 0..skarn_panel_proto::common::bounds::APPS {
            model
                .stage(Staged::Upsert(Object::App(app(&format!("a{n}"), "A"))))
                .unwrap();
        }
        model.apply_done().unwrap();
        // The same ids again are replacements, not additions.
        model.stage(Staged::Upsert(Object::App(app("a0", "B")))).unwrap();
        model.apply_done().unwrap();
        model
            .stage(Staged::Upsert(Object::App(app("one-too-many", "A"))))
            .unwrap();
        assert_eq!(model.apply_done(), Err(ModelError::TooMany(Domain::Apps)));
        // A snapshot empties the domain first, so a full catalogue can be replaced whole.
        model.stage(Staged::Snapshot(Domain::Apps)).unwrap();
        model.stage(Staged::Upsert(Object::App(app("new", "N")))).unwrap();
        model.apply_done().unwrap();
        assert_eq!(names(&model), [("new".into(), "N".into())]);
        // A batch that never closes is refused too.
        for n in 0..MAX_STAGED {
            model
                .stage(Staged::Remove(ObjectRef::ClipEntry(ClipId(n as u64))))
                .unwrap();
        }
        assert_eq!(
            model.stage(Staged::Remove(ObjectRef::ClipEntry(ClipId(0)))),
            Err(ModelError::Unclosed)
        );
    }

    /// The two new domains replicate like the others: their objects are listed by id, their
    /// singletons by kind, the bounds hold per kind, and a stale domain keeps what it shows.
    #[test]
    fn the_network_and_bluetooth_domains_replicate() {
        use skarn_panel_proto::panel::PromptId;
        let mut model = PanelModel::default();
        model.stage(Staged::Snapshot(Domain::Network)).unwrap();
        model.stage(Staged::Snapshot(Domain::Bluetooth)).unwrap();
        model.stage(Staged::Upsert(Object::NetRow(net_row(2, "Home")))).unwrap();
        model.stage(Staged::Upsert(Object::NetRow(net_row(1, "Cafe")))).unwrap();
        model.stage(Staged::Upsert(Object::BtDevice(bt_device(3, "Buds")))).unwrap();
        assert!(model.net_rows().next().is_none(), "nothing before the Done");
        let applied = model.apply_done().unwrap();
        assert_eq!(applied.changed, DomainSet::NETWORK | DomainSet::BLUETOOTH);
        let rows: Vec<_> = model.net_rows().map(|row| row.name.as_str()).collect();
        assert_eq!(rows, ["Cafe", "Home"], "in id order");
        assert_eq!(model.net_row(&NetRowId(2)).unwrap().name, "Home");
        assert_eq!(model.bt_devices().count(), 1);
        assert!(model.net_status().is_none() && model.bt_status().is_none());
        assert!(model.domain(Domain::Network).synced && !model.domain(Domain::Network).stale);

        model.stage(Staged::Remove(ObjectRef::NetRow(NetRowId(2)))).unwrap();
        model.stage(Staged::Remove(ObjectRef::BtPrompt(PromptId(9)))).unwrap();
        assert_eq!(model.apply_done().unwrap().changed, DomainSet::NETWORK);
        assert_eq!(model.mark_stale(), DomainSet::NETWORK | DomainSet::BLUETOOTH);
        assert_eq!(model.net_rows().count(), 1, "stale keeps what it shows");
        assert_eq!(model.clear(), DomainSet::NETWORK | DomainSet::BLUETOOTH);
    }

    #[test]
    fn the_new_bounds_hold_per_kind() {
        let mut model = PanelModel::default();
        let max = skarn_panel_proto::common::bounds::NET_ROWS as u64;
        for id in 0..max {
            model.stage(Staged::Upsert(Object::NetRow(net_row(id, "n")))).unwrap();
        }
        model.apply_done().unwrap();
        model.stage(Staged::Upsert(Object::NetRow(net_row(0, "same id")))).unwrap();
        model.apply_done().unwrap();
        model.stage(Staged::Upsert(Object::NetRow(net_row(max, "one too many")))).unwrap();
        assert_eq!(model.apply_done(), Err(ModelError::TooMany(Domain::Network)));
    }

    #[test]
    fn stale_keeps_the_objects_until_the_next_snapshot_replaces_them() {
        let mut model = PanelModel::default();
        model.stage(Staged::Snapshot(Domain::Apps)).unwrap();
        model.stage(Staged::Upsert(Object::App(app("a", "A")))).unwrap();
        model.stage(Staged::Upsert(Object::App(app("b", "B")))).unwrap();
        model.apply_done().unwrap();
        assert_eq!(model.mark_stale(), DomainSet::APPS);
        assert!(model.domain(Domain::Apps).stale);
        assert_eq!(names(&model).len(), 2, "stale, not empty");
        model.stage(Staged::Snapshot(Domain::Apps)).unwrap();
        model.stage(Staged::Upsert(Object::App(app("c", "C")))).unwrap();
        assert_eq!(names(&model).len(), 2, "the old copy until the Done");
        model.apply_done().unwrap();
        assert_eq!(names(&model), [("c".into(), "C".into())]);
        assert!(!model.domain(Domain::Apps).stale);
        assert_eq!(model.clear(), DomainSet::APPS);
        assert_eq!(model, PanelModel::default());
    }

    /// 01 §13.2's replica property: 10 000 random operations, published as the helper does (a
    /// snapshot, then deltas in batches of random length, now and then a fresh snapshot), leave
    /// the replica equal to one fed a single fresh snapshot of the helper's truth.
    #[test]
    fn a_snapshot_then_deltas_equals_a_fresh_snapshot() {
        for seed in [1, 7, 0x5eed] {
            let mut rng = Rng::new(seed);
            let mut truth: BTreeMap<ObjectKey, Object> = BTreeMap::new();
            let mut replica = PanelModel::default();
            // The helper starts with a snapshot of every domain.
            for domain in Domain::ALL {
                replica.stage(Staged::Snapshot(domain)).unwrap();
            }
            for step in 0..10_000u64 {
                let id = rng.below(40);
                let op = match rng.below(14) {
                    0..=3 => Staged::Upsert(Object::App(app(&format!("app{id}"), &format!("v{step}")))),
                    4 | 5 => Staged::Remove(ObjectRef::App(AppId(format!("app{id}")))),
                    6 => Staged::Upsert(Object::Stats(stats(step))),
                    7 => Staged::Upsert(Object::Prefs(Prefs {
                        dnd: step % 2 == 0,
                        wallpaper: None,
                        launcher_size: None,
                        pinned: Vec::new(),
                    })),
                    8 => Staged::Remove(ObjectRef::ClipEntry(ClipId(id))),
                    9 => Staged::Remove(ObjectRef::Notification(NotifId(id as u32))),
                    10 | 11 => Staged::Upsert(Object::NetRow(net_row(id, &format!("v{step}")))),
                    12 => Staged::Remove(ObjectRef::NetRow(NetRowId(id))),
                    _ => Staged::Upsert(Object::BtDevice(bt_device(id, &format!("v{step}")))),
                };
                match &op {
                    Staged::Upsert(object) => {
                        truth.insert(ObjectKey::of(object), object.clone());
                    }
                    Staged::Remove(reference) => {
                        truth.remove(&ObjectKey::of_ref(reference));
                    }
                    _ => {}
                }
                replica.stage(op).unwrap();
                if rng.below(20) == 0 {
                    replica.apply_done().unwrap();
                }
                if rng.below(500) == 0 {
                    // The helper restarts a domain from scratch: a fresh snapshot of its truth,
                    // after closing the batch in which the last one may still be open.
                    replica.apply_done().unwrap();
                    replica.stage(Staged::Snapshot(Domain::Apps)).unwrap();
                    for object in truth.values().filter(|object| object.domain() == Domain::Apps) {
                        replica.stage(Staged::Upsert(object.clone())).unwrap();
                    }
                }
            }
            replica.apply_done().unwrap();

            let mut fresh = PanelModel::default();
            for domain in Domain::ALL {
                fresh.stage(Staged::Snapshot(domain)).unwrap();
            }
            for object in truth.values() {
                fresh.stage(Staged::Upsert(object.clone())).unwrap();
            }
            fresh.apply_done().unwrap();
            assert_eq!(replica, fresh, "seed {seed}");
        }
    }
}
