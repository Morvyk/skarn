//! The panel link (01 §5–§6.3): Skarn and skarn-panel-helper.
//!
//! The helper publishes replicated domains (01 §5.2: `Snapshot`, `Upsert`, `Remove`, `Done`),
//! answers requests (01 §5.3: every `Request` gets exactly one `Reply`), sends images as an
//! [`ImageDef`] and one sealed memfd (01 §5.6), and a few transient events (01 §5.5). Skarn sends
//! its configuration, the image sizes, what it shows (`Watch`), requests and clipboard offers.
//!
//! Every message is checked against the bounds of 01 §5.7 ([`Validate`]) by its receiver; a
//! violation is a protocol error that ends the link (01 §4.5).
//!
//! Enum variant order and struct field order are wire format: variants are appended, never
//! inserted, and the golden bytes of the tests fail on any reorder (01 §4.1).

use std::cell::Cell;

use bitflags::bitflags;
use serde::{Deserialize, Serialize};

use crate::BuildId;
pub use crate::common::{
    BoundError, Domain, Failure, HelperHello, IconRef, ImageDef, ImageId, ImageSizes, ImageUse, ReqId, Service,
    ServiceState, Validate, WatchSet,
};
use crate::common::{bits_serde, bounds, count, each, text, texts, within};
pub use crate::config::{
    CalcMode, ClipboardSettings, GpuSource, NotificationSettings, PanelHelperConfig, TemperatureUnits, WeatherSettings,
};
use crate::wire::{FdCount, WireMessage};

// ---------------------------------------------------------------------------------------------
// The envelopes (01 §6.2)
// ---------------------------------------------------------------------------------------------

/// Helper → Skarn.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum ToSkarn {
    Hello(HelperHello),
    Status {
        service: Service,
        state: ServiceState,
    },
    /// Opens a replacement of `domain` (01 §5.2).
    Snapshot {
        domain: Domain,
    },
    Upsert(Object),
    Remove(ObjectRef),
    /// Everything staged since the previous `Done` applies at once; `seq` strictly increases.
    Done {
        seq: u64,
    },
    /// Exactly one sealed memfd.
    Image(ImageDef),
    ImageGone {
        id: ImageId,
    },
    /// `Ok(Answer::ClipboardContent)` carries one memfd per entry; every other reply none.
    Reply {
        req: ReqId,
        result: Result<Answer, Failure>,
    },
    Event(Event),
    /// The answer to `ClipboardOffered`: the one mime type the helper wants to record.
    ClipboardWant {
        serial: u64,
        mime_type: String,
    },
}

/// Skarn → helper.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum ToHelper {
    Hello(SkarnHello),
    /// The configuration after a reload.
    Config(PanelHelperConfig),
    Sizes(ImageSizes),
    Watch(WatchSet),
    LockState {
        locked: bool,
    },
    Request {
        req: ReqId,
        body: Req,
    },
    /// Skarn evicted these images.
    ImageRelease {
        ids: Vec<ImageId>,
    },
    /// Skarn needs these images again: the helper answers each with `Image` or `ImageGone`.
    ImageWanted {
        ids: Vec<ImageId>,
    },
    /// A new selection Skarn's filters let through (contract A21). Not a request: no reply.
    ClipboardOffered {
        serial: u64,
        mime_types: Vec<String>,
        source: ClipSource,
    },
    /// Exactly one fd: the read end of a pipe the selection's source writes `mime_type` into.
    ClipboardData {
        serial: u64,
        mime_type: String,
    },
    ClipboardCleared,
    /// The session is locked (or will not be) for the sleep announced with `cookie`.
    SleepLockReady {
        cookie: u64,
    },
    Shutdown,
}

/// Skarn's `Hello` on the panel link (01 §5.1), written right after the spawn.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SkarnHello {
    pub build: BuildId,
    pub skarn_pid: u32,
    /// Carries `sandbox` and `favourites_file`, which the helper needs before its first thread
    /// (contract A28).
    pub config: PanelHelperConfig,
    pub sizes: ImageSizes,
    /// Images Skarn still holds from a previous helper process.
    pub held_images: Vec<ImageId>,
    pub locked: bool,
    pub watch: WatchSet,
}

/// One replicated object, replaced whole by an `Upsert` (01 §5.2).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum Object {
    App(App),
    Favourites(Favourites),
    TrayItem(TrayItem),
    Notification(Notification),
    Prefs(Prefs),
    AudioNode(AudioNode),
    AudioDevice(AudioDevice),
    AudioDefaults(AudioDefaults),
    Player(Player),
    Stats(Stats),
    Weather(Weather),
    ClipEntry(ClipEntry),
    WallpaperFolder(WallpaperFolder),
    Wallpaper(WallpaperItem),
    PowerCaps(PowerCaps),
}

impl Object {
    /// The domain this object replicates in.
    pub fn domain(&self) -> Domain {
        match self {
            Object::App(_) => Domain::Apps,
            Object::Favourites(_) => Domain::Favourites,
            Object::TrayItem(_) => Domain::Tray,
            Object::Notification(_) => Domain::Notifications,
            Object::Prefs(_) => Domain::Prefs,
            Object::AudioNode(_) | Object::AudioDevice(_) | Object::AudioDefaults(_) => Domain::Audio,
            Object::Player(_) => Domain::Players,
            Object::Stats(_) => Domain::Stats,
            Object::Weather(_) => Domain::Weather,
            Object::ClipEntry(_) => Domain::Clipboard,
            Object::WallpaperFolder(_) | Object::Wallpaper(_) => Domain::Wallpapers,
            Object::PowerCaps(_) => Domain::Power,
        }
    }

    /// How many objects of this kind a replica may hold (01 §5.7): the replica checks it when an
    /// upsert adds an id. `None` for a singleton, of which there is at most one.
    pub fn max_count(&self) -> Option<usize> {
        match self {
            Object::App(_) => Some(bounds::APPS),
            Object::TrayItem(_) => Some(bounds::TRAY_ITEMS),
            Object::Notification(_) => Some(bounds::NOTIFICATIONS),
            Object::AudioNode(_) => Some(bounds::AUDIO_NODES),
            Object::AudioDevice(_) => Some(bounds::AUDIO_DEVICES),
            Object::Player(_) => Some(bounds::PLAYERS),
            Object::ClipEntry(_) => Some(bounds::CLIP_ENTRIES),
            Object::Wallpaper(_) => Some(bounds::WALLPAPERS),
            Object::Favourites(_)
            | Object::Prefs(_)
            | Object::AudioDefaults(_)
            | Object::Stats(_)
            | Object::Weather(_)
            | Object::WallpaperFolder(_)
            | Object::PowerCaps(_) => None,
        }
    }
}

/// The id of a removable object (singletons are only replaced).
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ObjectRef {
    App(AppId),
    TrayItem(ItemId),
    Notification(NotifId),
    AudioNode(NodeId),
    AudioDevice(DeviceId),
    Player(PlayerId),
    ClipEntry(ClipId),
    Wallpaper(WallpaperId),
}

impl ObjectRef {
    /// The domain the object belongs to.
    pub fn domain(&self) -> Domain {
        match self {
            ObjectRef::App(_) => Domain::Apps,
            ObjectRef::TrayItem(_) => Domain::Tray,
            ObjectRef::Notification(_) => Domain::Notifications,
            ObjectRef::AudioNode(_) | ObjectRef::AudioDevice(_) => Domain::Audio,
            ObjectRef::Player(_) => Domain::Players,
            ObjectRef::ClipEntry(_) => Domain::Clipboard,
            ObjectRef::Wallpaper(_) => Domain::Wallpapers,
        }
    }
}

/// Things that are not state (01 §5.5), applied at their batch's `Done` in order.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum Event {
    /// Sent after the notification's `Upsert` in the same batch.
    NotificationArrived { id: NotifId, replaced: bool },
    MenuChanged {
        item: ItemId,
        generation: u32,
        tree: MenuTree,
    },
    /// logind asked the session to lock.
    LockRequested,
    /// logind announced a sleep; answer `SleepLockReady { cookie }`.
    SleepImminent { cookie: u64 },
}

/// A request (01 §5.3); the deadlines are Skarn's.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum Req {
    // apps (01 §6.3.1)
    DbusActivate {
        app: AppId,
        action: Option<String>,
        token: String,
    },
    SetFavourite {
        app: AppId,
        favourite: bool,
    },
    Launched {
        app: AppId,
    },
    // tray (01 §6.3.2)
    TrayActivate {
        item: ItemId,
        generation: u32,
        kind: ActivateKind,
        x: i32,
        y: i32,
        token: String,
    },
    TrayScroll {
        item: ItemId,
        generation: u32,
        delta: i32,
        horizontal: bool,
    },
    MenuOpen {
        item: ItemId,
        generation: u32,
    },
    MenuEvent {
        item: ItemId,
        generation: u32,
        node: i32,
        event: MenuEventKind,
        token: Option<String>,
    },
    MenuClosed {
        item: ItemId,
    },
    // notifications (01 §6.3.3)
    NotifInvoke {
        id: NotifId,
        key: String,
        token: String,
    },
    NotifDismiss {
        ids: Vec<NotifId>,
    },
    NotifClearAll,
    SetDnd {
        on: bool,
    },
    // audio (01 §6.3.5)
    SetVolume {
        node: NodeId,
        volume: f32,
    },
    SetMute {
        node: NodeId,
        mute: bool,
    },
    SetDefault {
        node: NodeId,
    },
    SetProfile {
        device: DeviceId,
        index: u32,
    },
    // MPRIS (01 §6.3.4)
    Mpris {
        player: PlayerId,
        generation: u32,
        cmd: MprisCmd,
    },
    MprisSetPosition {
        player: PlayerId,
        generation: u32,
        track: String,
        position_us: i64,
    },
    // calculator (01 §6.3.8)
    Calc {
        generation: u64,
        query: String,
    },
    // weather (01 §6.3.7)
    WeatherRefresh,
    // clipboard (01 §6.3.9)
    ClipboardRestore {
        entry: ClipId,
    },
    ClipboardDelete {
        entry: ClipId,
    },
    ClipboardWipe,
    // wallpapers (01 §6.3.10, contract A23)
    WallpaperScan,
    WallpaperThumbs {
        ids: Vec<WallpaperId>,
    },
    WallpaperSet {
        id: WallpaperId,
    },
    /// Physical `width` × `height`; `blurred` for the lock screen's variant.
    WallpaperDecode {
        path: String,
        width: u32,
        height: u32,
        blurred: bool,
        fill: WallpaperFill,
    },
    // power (01 §6.3.11)
    Power {
        action: PowerAction,
    },
}

/// A successful reply.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum Answer {
    Ok,
    Menu(MenuTree),
    /// `None`: the query is not a calculation.
    Calc(Option<CalcResult>),
    /// One memfd per entry, in this order; each entry lists the mime types it is offered as.
    ClipboardContent {
        entries: Vec<Vec<String>>,
    },
    /// The `Image` was sent before this reply.
    Image(ImageId),
}

impl WireMessage for ToSkarn {
    fn fds(&self) -> FdCount {
        match self {
            ToSkarn::Image(_) => FdCount::Exactly(1),
            ToSkarn::Reply {
                result: Ok(Answer::ClipboardContent { entries }),
                ..
            } => FdCount::Exactly(entries.len().min(usize::from(u8::MAX)) as u8),
            _ => FdCount::NONE,
        }
    }

    fn kind(&self) -> &'static str {
        match self {
            ToSkarn::Hello(_) => "hello",
            ToSkarn::Status { .. } => "status",
            ToSkarn::Snapshot { .. } => "snapshot",
            ToSkarn::Upsert(_) => "upsert",
            ToSkarn::Remove(_) => "remove",
            ToSkarn::Done { .. } => "done",
            ToSkarn::Image(_) => "image",
            ToSkarn::ImageGone { .. } => "image-gone",
            ToSkarn::Reply { .. } => "reply",
            ToSkarn::Event(_) => "event",
            ToSkarn::ClipboardWant { .. } => "clipboard-want",
        }
    }
}

impl WireMessage for ToHelper {
    fn fds(&self) -> FdCount {
        match self {
            ToHelper::ClipboardData { .. } => FdCount::Exactly(1),
            _ => FdCount::NONE,
        }
    }

    fn kind(&self) -> &'static str {
        match self {
            ToHelper::Hello(_) => "hello",
            ToHelper::Config(_) => "config",
            ToHelper::Sizes(_) => "sizes",
            ToHelper::Watch(_) => "watch",
            ToHelper::LockState { .. } => "lock-state",
            ToHelper::Request { .. } => "request",
            ToHelper::ImageRelease { .. } => "image-release",
            ToHelper::ImageWanted { .. } => "image-wanted",
            ToHelper::ClipboardOffered { .. } => "clipboard-offered",
            ToHelper::ClipboardData { .. } => "clipboard-data",
            ToHelper::ClipboardCleared => "clipboard-cleared",
            ToHelper::SleepLockReady { .. } => "sleep-lock-ready",
            ToHelper::Shutdown => "shutdown",
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Apps and favourites (01 §6.3.1)
// ---------------------------------------------------------------------------------------------

/// A desktop file id without `.desktop` (`org.kde.dolphin`).
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct AppId(pub String);

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct App {
    pub id: AppId,
    /// Localised for `LC_MESSAGES`.
    pub name: String,
    pub generic_name: String,
    pub comment: String,
    pub keywords: Vec<String>,
    /// A name, or an image for an absolute `Icon=` path.
    pub icon: IconRef,
    /// Empty: "Other".
    pub categories: MainCategories,
    pub startup_wm_class: Option<String>,
    pub launch: Launch,
    pub actions: Vec<AppAction>,
    /// The `.desktop` file.
    pub path: String,
}

bitflags! {
    /// The freedesktop main categories an app lists.
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
    pub struct MainCategories: u16 {
        const AUDIO_VIDEO = 1 << 0;
        const DEVELOPMENT = 1 << 1;
        const EDUCATION = 1 << 2;
        const GAME = 1 << 3;
        const GRAPHICS = 1 << 4;
        const NETWORK = 1 << 5;
        const OFFICE = 1 << 6;
        const SCIENCE = 1 << 7;
        const SETTINGS = 1 << 8;
        const SYSTEM = 1 << 9;
        const UTILITY = 1 << 10;
    }
}

bits_serde!(MainCategories, u16, "category");

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AppAction {
    pub id: String,
    pub name: String,
    pub icon: IconRef,
    pub launch: Launch,
}

/// How Skarn launches an entry (contract A7): the helper has already expanded it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Launch {
    /// argv with the field codes expanded for no files; `cwd` from `Path=`.
    Exec {
        argv: Vec<String>,
        cwd: Option<String>,
        terminal: bool,
    },
    /// `DBusActivatable=true`: activated through the helper; `fallback` is `Exec=` for when that
    /// fails.
    Dbus {
        bus_name: String,
        fallback: Option<Vec<String>>,
    },
}

/// The launcher's favourites, in the order they were added; ids of uninstalled apps are kept.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Favourites {
    pub ids: Vec<AppId>,
}

// ---------------------------------------------------------------------------------------------
// Tray and menus (01 §6.3.2)
// ---------------------------------------------------------------------------------------------

/// Helper-issued, never reused in a helper's life.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct ItemId(pub u64);

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TrayItem {
    pub id: ItemId,
    /// Bumps when the same service registers again.
    pub generation: u32,
    pub title: String,
    pub sni_id: String,
    pub category: TrayCategory,
    pub status: TrayStatus,
    /// Already chosen: the attention icon while `NeedsAttention`.
    pub icon: IconRef,
    pub overlay: IconRef,
    /// Only while `Watch.TRAY_TOOLTIPS`; plain text.
    pub tooltip: Option<Tooltip>,
    pub item_is_menu: bool,
    pub has_menu: bool,
    pub pid: Option<u32>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum TrayCategory {
    ApplicationStatus,
    Communications,
    SystemServices,
    Hardware,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum TrayStatus {
    Passive,
    Active,
    NeedsAttention,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Tooltip {
    pub title: String,
    pub body: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ActivateKind {
    Primary,
    Secondary,
    ContextMenu,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MenuTree {
    pub revision: u32,
    pub root: MenuNode,
}

/// A dbusmenu node. Invisible nodes are not sent; children only as far as they were fetched.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct MenuNode {
    pub id: i32,
    /// Mnemonics resolved: `_File` → `File`, `__` → `_`.
    pub label: String,
    pub access_key: Option<char>,
    pub kind: MenuKind,
    pub enabled: bool,
    pub icon: IconRef,
    pub toggle: Toggle,
    /// `Ctrl+Q`, rendered by the helper from dbusmenu's shortcut list.
    pub shortcut: Option<String>,
    pub submenu: bool,
    pub children: Vec<MenuNode>,
}

/// The one recursive type of the catalogue: decoding counts its nesting and refuses a tree
/// deeper than [`bounds::MENU_DEPTH`] below its root while decoding, so a hostile helper cannot
/// overflow Skarn's stack with a deep tree before [`Validate`] ever sees it.
impl<'de> Deserialize<'de> for MenuNode {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        /// The same fields in the same order: the derived decoder of the node's bytes.
        #[derive(Deserialize)]
        struct Wire {
            id: i32,
            label: String,
            access_key: Option<char>,
            kind: MenuKind,
            enabled: bool,
            icon: IconRef,
            toggle: Toggle,
            shortcut: Option<String>,
            submenu: bool,
            children: Vec<MenuNode>,
        }

        thread_local! {
            static DEPTH: Cell<usize> = const { Cell::new(0) };
        }

        /// Leaves a level on every exit, errors included.
        struct Level;

        impl Drop for Level {
            fn drop(&mut self) {
                DEPTH.with(|depth| depth.set(depth.get() - 1));
            }
        }

        let level = DEPTH.with(|depth| {
            let now = depth.get();
            depth.set(now + 1);
            now
        });
        let _level = Level;
        if level > bounds::MENU_DEPTH {
            return Err(serde::de::Error::custom("a menu tree deeper than its bound"));
        }
        let wire = Wire::deserialize(deserializer)?;
        Ok(MenuNode {
            id: wire.id,
            label: wire.label,
            access_key: wire.access_key,
            kind: wire.kind,
            enabled: wire.enabled,
            icon: wire.icon,
            toggle: wire.toggle,
            shortcut: wire.shortcut,
            submenu: wire.submenu,
            children: wire.children,
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum MenuKind {
    Normal,
    Separator,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Toggle {
    None,
    Check(bool),
    Radio(bool),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum MenuEventKind {
    Clicked,
    Hovered,
    Opened,
    Closed,
}

// ---------------------------------------------------------------------------------------------
// Notifications and DND (01 §6.3.3)
// ---------------------------------------------------------------------------------------------

/// The D-Bus id.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct NotifId(pub u32);

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Notification {
    pub id: NotifId,
    pub app_name: String,
    /// Resolved: desktop-entry hint → app name → `app_icon` → none.
    pub app_icon: IconRef,
    pub desktop_entry: Option<AppId>,
    /// The sender's pid (`GetConnectionUnixProcessID`, unforgeable), then its ancestors up to 8,
    /// for matching the notification to a window (contract §1.5).
    pub sender_pids: Vec<u32>,
    pub summary: String,
    pub body: RichText,
    /// Without "default": see `default_action`.
    pub actions: Vec<NotifAction>,
    /// A "default" key, or a single action with an empty label.
    pub default_action: bool,
    pub action_icons: bool,
    /// `image-data` > `image-path` > `icon_data`.
    pub image: Option<ImageId>,
    pub urgency: Urgency,
    pub category: Option<String>,
    pub resident: bool,
    pub transient: bool,
    /// As sent; Skarn's timer policy decides (contract A18).
    pub expire_timeout_ms: i32,
    pub received_unix_ms: i64,
    /// The sender is still connected: its actions can be invoked.
    pub alive: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NotifAction {
    pub key: String,
    pub label: String,
}

/// Notification markup, parsed by the helper (contract A9): Skarn only checks the bounds.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RichText {
    pub spans: Vec<Span>,
    pub links: Vec<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Span {
    pub text: String,
    pub bold: bool,
    pub italic: bool,
    pub underline: bool,
    /// An index into `RichText::links`.
    pub link: Option<u16>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Urgency {
    Low,
    Normal,
    Critical,
}

/// The helper's persisted preferences.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Prefs {
    pub dnd: bool,
    /// The chosen wallpaper's absolute path.
    pub wallpaper: Option<String>,
}

// ---------------------------------------------------------------------------------------------
// MPRIS (01 §6.3.4)
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct PlayerId(pub u64);

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Player {
    pub id: PlayerId,
    pub generation: u32,
    pub bus_name: String,
    pub identity: String,
    pub desktop_entry: Option<AppId>,
    /// The owner's pid, then its ancestors up to 8.
    pub pids: Vec<u32>,
    pub status: Playback,
    pub loop_status: Option<LoopStatus>,
    pub shuffle: Option<bool>,
    pub can: PlayerCaps,
    pub track: Track,
    pub position: PositionSample,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Playback {
    Playing,
    Paused,
    Stopped,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum LoopStatus {
    None,
    Track,
    Playlist,
}

bitflags! {
    /// What a player allows.
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
    pub struct PlayerCaps: u8 {
        const PLAY = 1 << 0;
        const PAUSE = 1 << 1;
        const NEXT = 1 << 2;
        const PREVIOUS = 1 << 3;
        const SEEK = 1 << 4;
        const CONTROL = 1 << 5;
        const RAISE = 1 << 6;
    }
}

bits_serde!(PlayerCaps, u8, "player capability");

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Track {
    /// `mpris:trackid`; `""` when missing or `NoTrack`.
    pub id: String,
    pub title: String,
    pub artists: Vec<String>,
    pub album: String,
    pub length_us: Option<i64>,
    /// Filled in by a later `Upsert`.
    pub art: Option<ImageId>,
    pub art_blurred: Option<ImageId>,
}

/// Skarn extrapolates `position_us + (now − sampled_mono_us) × rate` while playing.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct PositionSample {
    pub position_us: i64,
    pub rate: f64,
    /// `CLOCK_MONOTONIC` (the same clock in Skarn) when the position was read.
    pub sampled_mono_us: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum MprisCmd {
    PlayPause,
    Play,
    Pause,
    Next,
    Previous,
    SetShuffle(bool),
    SetLoop(LoopStatus),
    Raise,
}

// ---------------------------------------------------------------------------------------------
// Audio (01 §6.3.5)
// ---------------------------------------------------------------------------------------------

/// PipeWire's `object.serial` (never reused), not the global id.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct NodeId(pub u64);

/// The `object.serial` of a Device.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct DeviceId(pub u64);

/// The largest volume on the cubic UI scale.
pub const MAX_VOLUME: f32 = 1.5;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AudioNode {
    pub id: NodeId,
    pub kind: NodeKind,
    /// `node.name`: the stable key of the defaults.
    pub name: String,
    pub description: String,
    pub icon_name: Option<String>,
    /// Cubic UI scale, `0.0 ..= 1.5`: the largest channel's (the balance is kept).
    pub volume: f32,
    pub mute: bool,
    /// For a sink or source backed by a card.
    pub device: Option<DeviceId>,
    /// For a stream: the node it is linked to.
    pub target: Option<NodeId>,
    /// The node is running ("playing").
    pub running: bool,
    pub app: Option<StreamApp>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum NodeKind {
    Sink,
    Source,
    Playback,
    Capture,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StreamApp {
    /// `application.name`.
    pub name: String,
    /// `application.process.binary`.
    pub binary: Option<String>,
    /// The client's pid (contract A29), then its ancestors up to 8.
    pub pids: Vec<u32>,
    /// `pipewire.access.portal.app_id` or `application.id` (Flatpak).
    pub app_id: Option<String>,
    pub media_name: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AudioDevice {
    pub id: DeviceId,
    pub name: String,
    pub description: String,
    pub icon_name: Option<String>,
    /// By priority, "off" last.
    pub profiles: Vec<Profile>,
    /// The active profile's index.
    pub active: u32,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Profile {
    pub index: u32,
    pub name: String,
    pub description: String,
    pub priority: u32,
    pub available: Availability,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Availability {
    Yes,
    No,
    Unknown,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AudioDefaults {
    pub sink: Option<NodeId>,
    pub source: Option<NodeId>,
}

// ---------------------------------------------------------------------------------------------
// System statistics (01 §6.3.6)
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Stats {
    /// `None` on the first sample (CPU needs two readings).
    pub cpu_percent: Option<f32>,
    /// `MemTotal − MemAvailable`.
    pub ram_used: u64,
    pub ram_total: u64,
    pub gpu: GpuStats,
    pub sampled_mono_us: u64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum GpuStats {
    /// No supported GPU.
    None,
    /// A GPU the helper cannot read (Intel in S2).
    Unsupported { name: String },
    Some {
        name: String,
        util_percent: f32,
        vram_used: u64,
        vram_total: u64,
        vendor: GpuVendor,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum GpuVendor {
    Nvidia,
    Amd,
}

// ---------------------------------------------------------------------------------------------
// Weather (01 §6.3.7)
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Weather {
    pub state: WeatherState,
    pub place: String,
    pub units: TemperatureUnits,
    pub current: Option<Current>,
    pub today_max: Option<f32>,
    pub today_min: Option<f32>,
    /// The next 24 hours (at most 48).
    pub hourly: Vec<Hour>,
    pub fetched_unix_s: Option<i64>,
    /// The last fetch failed; the data is the cache's.
    pub stale: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum WeatherState {
    Loading,
    NoPlace,
    Ok,
    Failed,
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct Current {
    pub temperature: f32,
    pub humidity_percent: u8,
    /// A WMO weather code; the mapping to a condition is Skarn's.
    pub code: u8,
    pub is_day: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct Hour {
    pub unix_s: i64,
    pub temperature: f32,
    pub code: u8,
    pub is_day: bool,
}

// ---------------------------------------------------------------------------------------------
// Calculator (01 §6.3.8)
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CalcResult {
    /// `= 11`, `110.15 SEK`.
    pub display: String,
    /// What Enter copies.
    pub copy: String,
    pub kind: CalcKind,
    pub engine: CalcEngine,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum CalcKind {
    Math,
    Conversion,
    Currency,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum CalcEngine {
    Qalc,
    Fend,
}

// ---------------------------------------------------------------------------------------------
// Clipboard (01 §6.3.9, contract A21)
// ---------------------------------------------------------------------------------------------

/// Increasing: the newest entry has the largest id.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct ClipId(pub u64);

/// Who owns a selection Skarn offers.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClipSource {
    pub app_id: Option<String>,
    pub pid: Option<u32>,
    pub sandboxed: bool,
    pub x11: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClipEntry {
    pub id: ClipId,
    pub kind: ClipKind,
    /// Lower case, at most 4 KiB: the text, file names and paths.
    pub search_text: String,
    pub copied_unix_ms: i64,
    pub source_app: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ClipKind {
    /// `preview`: at most 4 KiB, about 4 lines.
    Text {
        preview: String,
        bytes: u64,
    },
    Image {
        thumb: Option<ImageId>,
        width: u32,
        height: u32,
        mime: String,
        bytes: u64,
    },
    /// At most 5 rows, and how many more there are.
    Files {
        items: Vec<FileItem>,
        more: u32,
    },
    Color {
        rgba: [u8; 4],
        text: String,
    },
    Link {
        url: String,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileItem {
    pub name: String,
    pub path: String,
    pub icon: IconRef,
    pub exists: bool,
    pub thumb: Option<ImageId>,
}

// ---------------------------------------------------------------------------------------------
// Wallpapers (01 §6.3.10, contract A6, A23)
// ---------------------------------------------------------------------------------------------

/// SipHash-1-3 of the canonical path, with fixed keys.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct WallpaperId(pub u64);

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WallpaperFolder {
    pub path: String,
    pub state: FolderState,
    pub count: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum FolderState {
    Scanning,
    Ready,
    Missing,
    Empty,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WallpaperItem {
    pub id: WallpaperId,
    pub path: String,
    /// Relative to the folder.
    pub rel_path: String,
    pub mtime_unix_s: i64,
    /// `None` until the picker asks for it.
    pub thumb: Option<ImageId>,
}

/// How a wallpaper fills an output (`[panel.wallpaper] fill`, contract A6).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum WallpaperFill {
    /// Scaled to cover the output, the overflow cut off.
    #[default]
    Cover,
    /// Scaled to fit inside the output, `panel_desktop` around it.
    Contain,
    /// Scaled to the output's shape.
    Stretch,
}

// ---------------------------------------------------------------------------------------------
// Power and sleep (01 §6.3.11, contract A19)
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PowerCaps {
    pub suspend: Can,
    pub hibernate: Can,
    pub reboot: Can,
    pub power_off: Can,
}

/// logind's answer to `Can<Action>`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Can {
    Yes,
    Challenge,
    No,
    Na,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum PowerAction {
    Suspend,
    Hibernate,
    Reboot,
    PowerOff,
}

// ---------------------------------------------------------------------------------------------
// Bounds (01 §5.7)
// ---------------------------------------------------------------------------------------------

fn pids(what: &'static str, pids: &[u32]) -> Result<(), BoundError> {
    count(what, pids.len(), bounds::PIDS)
}

fn opt_text(what: &'static str, s: &Option<String>, max: usize) -> Result<(), BoundError> {
    text(what, s.as_deref().unwrap_or(""), max)
}

impl Validate for ToSkarn {
    fn validate(&self) -> Result<(), BoundError> {
        match self {
            ToSkarn::Hello(hello) => hello.validate(),
            ToSkarn::Status { state, .. } => state.validate(),
            ToSkarn::Snapshot { .. } | ToSkarn::Done { .. } | ToSkarn::ImageGone { .. } => Ok(()),
            ToSkarn::Upsert(object) => object.validate(),
            ToSkarn::Remove(ObjectRef::App(id)) => id.validate(),
            ToSkarn::Remove(_) => Ok(()),
            ToSkarn::Image(def) => def.validate(),
            ToSkarn::Reply { result, .. } => result.validate(),
            ToSkarn::Event(event) => event.validate(),
            ToSkarn::ClipboardWant { mime_type, .. } => text("mime type", mime_type, bounds::STRING),
        }
    }
}

impl Validate for ToHelper {
    fn validate(&self) -> Result<(), BoundError> {
        match self {
            ToHelper::Hello(hello) => hello.validate(),
            ToHelper::Config(config) => config.validate(),
            ToHelper::Sizes(sizes) => sizes.validate(),
            ToHelper::Watch(_)
            | ToHelper::LockState { .. }
            | ToHelper::ClipboardCleared
            | ToHelper::SleepLockReady { .. }
            | ToHelper::Shutdown => Ok(()),
            ToHelper::Request { body, .. } => body.validate(),
            ToHelper::ImageRelease { ids } | ToHelper::ImageWanted { ids } => {
                count("image ids", ids.len(), bounds::IMAGE_IDS)
            }
            ToHelper::ClipboardOffered { mime_types, source, .. } => {
                texts("offered mime types", mime_types, bounds::MIME_TYPES, bounds::STRING)?;
                source.validate()
            }
            ToHelper::ClipboardData { mime_type, .. } => text("mime type", mime_type, bounds::STRING),
        }
    }
}

impl Validate for SkarnHello {
    fn validate(&self) -> Result<(), BoundError> {
        self.config.validate()?;
        self.sizes.validate()?;
        count("held images", self.held_images.len(), bounds::HELD_IMAGES)
    }
}

impl Validate for Object {
    fn validate(&self) -> Result<(), BoundError> {
        match self {
            Object::App(app) => app.validate(),
            Object::Favourites(favourites) => favourites.validate(),
            Object::TrayItem(item) => item.validate(),
            Object::Notification(notification) => notification.validate(),
            Object::Prefs(prefs) => prefs.validate(),
            Object::AudioNode(node) => node.validate(),
            Object::AudioDevice(device) => device.validate(),
            Object::AudioDefaults(_) | Object::PowerCaps(_) => Ok(()),
            Object::Player(player) => player.validate(),
            Object::Stats(stats) => stats.validate(),
            Object::Weather(weather) => weather.validate(),
            Object::ClipEntry(entry) => entry.validate(),
            Object::WallpaperFolder(folder) => text("wallpaper folder", &folder.path, bounds::PATH),
            Object::Wallpaper(item) => item.validate(),
        }
    }
}

impl Validate for Event {
    fn validate(&self) -> Result<(), BoundError> {
        match self {
            Event::MenuChanged { tree, .. } => tree.validate(),
            Event::NotificationArrived { .. } | Event::LockRequested | Event::SleepImminent { .. } => Ok(()),
        }
    }
}

impl Validate for Req {
    fn validate(&self) -> Result<(), BoundError> {
        match self {
            Req::DbusActivate { app, action, token } => {
                app.validate()?;
                opt_text("app action", action, bounds::STRING)?;
                text("activation token", token, bounds::STRING)
            }
            Req::SetFavourite { app, .. } | Req::Launched { app } => app.validate(),
            Req::TrayActivate { token, .. } => text("activation token", token, bounds::STRING),
            Req::NotifInvoke { key, token, .. } => {
                text("action key", key, bounds::STRING)?;
                text("activation token", token, bounds::STRING)
            }
            Req::MenuEvent { token, .. } => opt_text("activation token", token, bounds::STRING),
            Req::NotifDismiss { ids } => count("dismissed notifications", ids.len(), bounds::DISMISS_IDS),
            Req::SetVolume { volume, .. } => within("volume", f64::from(*volume), 0.0..=f64::from(MAX_VOLUME)),
            Req::MprisSetPosition { track, .. } => text("track id", track, bounds::STRING),
            Req::Calc { query, .. } => text("calculator query", query, bounds::STRING),
            Req::WallpaperThumbs { ids } => count("wallpaper thumbnails", ids.len(), bounds::WALLPAPER_THUMBS),
            Req::WallpaperDecode {
                path, width, height, ..
            } => {
                text("wallpaper path", path, bounds::PATH)?;
                let side = 1..=bounds::WALLPAPER_SIDE;
                if !side.contains(width) || !side.contains(height) {
                    return Err(BoundError::OutOfRange { what: "wallpaper size" });
                }
                Ok(())
            }
            Req::TrayScroll { .. }
            | Req::MenuOpen { .. }
            | Req::MenuClosed { .. }
            | Req::NotifClearAll
            | Req::SetDnd { .. }
            | Req::SetMute { .. }
            | Req::SetDefault { .. }
            | Req::SetProfile { .. }
            | Req::Mpris { .. }
            | Req::WeatherRefresh
            | Req::ClipboardRestore { .. }
            | Req::ClipboardDelete { .. }
            | Req::ClipboardWipe
            | Req::WallpaperScan
            | Req::WallpaperSet { .. }
            | Req::Power { .. } => Ok(()),
        }
    }
}

impl Validate for Answer {
    fn validate(&self) -> Result<(), BoundError> {
        match self {
            Answer::Ok | Answer::Image(_) => Ok(()),
            Answer::Menu(tree) => tree.validate(),
            Answer::Calc(result) => result.validate(),
            Answer::ClipboardContent { entries } => {
                if entries.is_empty() {
                    return Err(BoundError::TooFew {
                        what: "clipboard content",
                        count: 0,
                        min: 1,
                    });
                }
                count("clipboard content", entries.len(), bounds::CLIP_CONTENT_ENTRIES)?;
                entries
                    .iter()
                    .try_for_each(|mimes| texts("content mime types", mimes, bounds::MIME_TYPES, bounds::STRING))
            }
        }
    }
}

impl Validate for AppId {
    fn validate(&self) -> Result<(), BoundError> {
        text("app id", &self.0, bounds::STRING)
    }
}

impl Validate for App {
    fn validate(&self) -> Result<(), BoundError> {
        self.id.validate()?;
        text("app name", &self.name, bounds::APP_NAME)?;
        text("app generic name", &self.generic_name, bounds::APP_NAME)?;
        text("app comment", &self.comment, bounds::APP_COMMENT)?;
        texts(
            "app keywords",
            &self.keywords,
            bounds::APP_KEYWORDS,
            bounds::APP_KEYWORD,
        )?;
        self.icon.validate()?;
        opt_text("startup WM class", &self.startup_wm_class, bounds::STRING)?;
        self.launch.validate()?;
        each("app actions", &self.actions, bounds::APP_ACTIONS)?;
        text("app path", &self.path, bounds::PATH)
    }
}

impl Validate for AppAction {
    fn validate(&self) -> Result<(), BoundError> {
        text("app action id", &self.id, bounds::STRING)?;
        text("app action name", &self.name, bounds::APP_NAME)?;
        self.icon.validate()?;
        self.launch.validate()
    }
}

impl Validate for Launch {
    fn validate(&self) -> Result<(), BoundError> {
        match self {
            Launch::Exec { argv, cwd, .. } => {
                texts("argv", argv, bounds::ARGV, bounds::ARG)?;
                opt_text("working directory", cwd, bounds::PATH)
            }
            Launch::Dbus { bus_name, fallback } => {
                text("bus name", bus_name, bounds::STRING)?;
                texts("argv", fallback.as_deref().unwrap_or(&[]), bounds::ARGV, bounds::ARG)
            }
        }
    }
}

impl Validate for Favourites {
    fn validate(&self) -> Result<(), BoundError> {
        each("favourites", &self.ids, bounds::APPS)
    }
}

impl Validate for TrayItem {
    fn validate(&self) -> Result<(), BoundError> {
        text("tray title", &self.title, bounds::STRING)?;
        text("tray id", &self.sni_id, bounds::STRING)?;
        self.icon.validate()?;
        self.overlay.validate()?;
        if let Some(tooltip) = &self.tooltip {
            text("tooltip title", &tooltip.title, bounds::STRING)?;
            text("tooltip body", &tooltip.body, bounds::STRING)?;
        }
        Ok(())
    }
}

impl Validate for MenuTree {
    fn validate(&self) -> Result<(), BoundError> {
        let mut nodes = 0;
        self.root.check(0, &mut nodes)
    }
}

impl MenuNode {
    /// Checks this node at `depth` below the root and its children, counting nodes as it goes.
    fn check(&self, depth: usize, nodes: &mut usize) -> Result<(), BoundError> {
        *nodes += 1;
        count("menu nodes", *nodes, bounds::MENU_NODES)?;
        if depth > bounds::MENU_DEPTH {
            return Err(BoundError::TooMany {
                what: "menu depth",
                count: depth,
                max: bounds::MENU_DEPTH,
            });
        }
        text("menu label", &self.label, bounds::MENU_LABEL)?;
        self.icon.validate()?;
        opt_text("menu shortcut", &self.shortcut, bounds::STRING)?;
        self.children.iter().try_for_each(|child| child.check(depth + 1, nodes))
    }
}

impl Validate for Notification {
    fn validate(&self) -> Result<(), BoundError> {
        text("notification app", &self.app_name, bounds::STRING)?;
        self.app_icon.validate()?;
        self.desktop_entry.validate()?;
        pids("notification pids", &self.sender_pids)?;
        text("notification summary", &self.summary, bounds::NOTIF_SUMMARY)?;
        self.body.validate()?;
        count("notification actions", self.actions.len(), bounds::NOTIF_ACTIONS)?;
        for action in &self.actions {
            text("action key", &action.key, bounds::STRING)?;
            text("action label", &action.label, bounds::NOTIF_ACTION_LABEL)?;
        }
        opt_text("notification category", &self.category, bounds::STRING)
    }
}

impl Validate for RichText {
    fn validate(&self) -> Result<(), BoundError> {
        count("body spans", self.spans.len(), bounds::NOTIF_SPANS)?;
        texts("body links", &self.links, bounds::NOTIF_LINKS, bounds::NOTIF_LINK)?;
        let mut len = 0;
        for span in &self.spans {
            len += span.text.len();
            if span.link.is_some_and(|link| usize::from(link) >= self.links.len()) {
                return Err(BoundError::Invalid { what: "span link" });
            }
        }
        if len > bounds::NOTIF_BODY {
            return Err(BoundError::TooLong {
                what: "notification body",
                len,
                max: bounds::NOTIF_BODY,
            });
        }
        Ok(())
    }
}

impl Validate for Prefs {
    fn validate(&self) -> Result<(), BoundError> {
        opt_text("wallpaper", &self.wallpaper, bounds::PATH)
    }
}

impl Validate for Player {
    fn validate(&self) -> Result<(), BoundError> {
        text("player bus name", &self.bus_name, bounds::STRING)?;
        text("player identity", &self.identity, bounds::STRING)?;
        self.desktop_entry.validate()?;
        pids("player pids", &self.pids)?;
        let track = &self.track;
        text("track id", &track.id, bounds::STRING)?;
        text("track title", &track.title, bounds::STRING)?;
        texts("track artists", &track.artists, bounds::ARTISTS, bounds::STRING)?;
        text("track album", &track.album, bounds::STRING)?;
        // Skarn extrapolates with the rate on every frame of a playing track: it must be a number.
        within("playback rate", self.position.rate, f64::MIN..=f64::MAX)
    }
}

impl Validate for AudioNode {
    fn validate(&self) -> Result<(), BoundError> {
        text("node name", &self.name, bounds::STRING)?;
        text("node description", &self.description, bounds::STRING)?;
        opt_text("node icon", &self.icon_name, bounds::STRING)?;
        within("volume", f64::from(self.volume), 0.0..=f64::from(MAX_VOLUME))?;
        if let Some(app) = &self.app {
            text("stream app", &app.name, bounds::STRING)?;
            opt_text("stream binary", &app.binary, bounds::STRING)?;
            pids("stream pids", &app.pids)?;
            opt_text("stream app id", &app.app_id, bounds::STRING)?;
            opt_text("stream media", &app.media_name, bounds::STRING)?;
        }
        Ok(())
    }
}

impl Validate for AudioDevice {
    fn validate(&self) -> Result<(), BoundError> {
        text("device name", &self.name, bounds::STRING)?;
        text("device description", &self.description, bounds::STRING)?;
        opt_text("device icon", &self.icon_name, bounds::STRING)?;
        count("device profiles", self.profiles.len(), bounds::AUDIO_PROFILES)?;
        for profile in &self.profiles {
            text("profile name", &profile.name, bounds::STRING)?;
            text("profile description", &profile.description, bounds::STRING)?;
        }
        Ok(())
    }
}

impl Validate for Stats {
    fn validate(&self) -> Result<(), BoundError> {
        match &self.gpu {
            GpuStats::None => Ok(()),
            GpuStats::Unsupported { name } | GpuStats::Some { name, .. } => text("GPU name", name, bounds::STRING),
        }
    }
}

impl Validate for Weather {
    fn validate(&self) -> Result<(), BoundError> {
        text("weather place", &self.place, bounds::STRING)?;
        count("weather hours", self.hourly.len(), bounds::WEATHER_HOURS)
    }
}

impl Validate for CalcResult {
    fn validate(&self) -> Result<(), BoundError> {
        text("calculator display", &self.display, bounds::STRING)?;
        text("calculator copy", &self.copy, bounds::STRING)
    }
}

impl Validate for ClipSource {
    fn validate(&self) -> Result<(), BoundError> {
        opt_text("clipboard source", &self.app_id, bounds::STRING)
    }
}

impl Validate for ClipEntry {
    fn validate(&self) -> Result<(), BoundError> {
        text("clipboard search text", &self.search_text, bounds::CLIP_PREVIEW)?;
        opt_text("clipboard source", &self.source_app, bounds::STRING)?;
        match &self.kind {
            ClipKind::Text { preview, .. } => text("clipboard preview", preview, bounds::CLIP_PREVIEW),
            ClipKind::Image { mime, .. } => text("clipboard mime type", mime, bounds::STRING),
            ClipKind::Files { items, .. } => {
                count("clipboard files", items.len(), bounds::CLIP_FILES)?;
                items.iter().try_for_each(|item| {
                    text("file name", &item.name, bounds::STRING)?;
                    text("file path", &item.path, bounds::PATH)?;
                    item.icon.validate()
                })
            }
            ClipKind::Color { text: color, .. } => text("clipboard colour", color, bounds::STRING),
            ClipKind::Link { url } => text("clipboard link", url, bounds::PATH),
        }
    }
}

impl Validate for WallpaperItem {
    fn validate(&self) -> Result<(), BoundError> {
        text("wallpaper path", &self.path, bounds::PATH)?;
        text("wallpaper relative path", &self.rel_path, bounds::PATH)
    }
}

/// One instance of every variant of the panel link's envelopes, and through them of every object,
/// reference, event, request, answer and failure: the round-trip and golden-bytes tests here and
/// the fuzz tests' seeds.
#[cfg(test)]
pub(crate) mod samples {
    use std::path::PathBuf;

    use super::*;

    pub const IMAGE: ImageId = ImageId([0xa5; 16]);

    pub fn config() -> PanelHelperConfig {
        PanelHelperConfig {
            favourites_file: PathBuf::from("/s/f.json"),
            calculator: CalcMode::Qalc,
            currency_rates: true,
            weather: Some(WeatherSettings {
                place: Some("Oslo".into()),
                coordinates: Some((59.5, 10.75)),
                units: TemperatureUnits::Fahrenheit,
                refresh_minutes: 15,
                ip_location: false,
            }),
            notifications: Some(NotificationSettings {
                history_size: 200,
                history_days: 7,
            }),
            clipboard: Some(ClipboardSettings {
                history_size: 500,
                max_item_bytes: 1 << 20,
                persist: true,
                record_sandboxed: false,
            }),
            wallpaper_folder: PathBuf::from("/w"),
            tray: true,
            gpu: GpuSource::Amd,
            sandbox: true,
            icon_theme: "breeze".into(),
            lock_on_sleep: true,
            lock_on_logind_request: false,
        }
    }

    pub fn sizes() -> ImageSizes {
        ImageSizes {
            tray: 22,
            notif_icon: 48,
            notif_image: 128,
            menu_icon: 16,
            art: 300,
            clip_thumb: 96,
            wall_thumb: (320, 180),
        }
    }

    pub fn exec() -> Launch {
        Launch::Exec {
            argv: vec!["a".into(), "-b".into()],
            cwd: Some("/".into()),
            terminal: true,
        }
    }

    pub fn app() -> App {
        App {
            id: AppId("org.a".into()),
            name: "A".into(),
            generic_name: "G".into(),
            comment: "C".into(),
            keywords: vec!["k".into()],
            icon: IconRef::Name("a".into()),
            categories: MainCategories::GAME | MainCategories::UTILITY,
            startup_wm_class: Some("w".into()),
            launch: exec(),
            actions: vec![AppAction {
                id: "new".into(),
                name: "New".into(),
                icon: IconRef::Image(IMAGE),
                launch: Launch::Dbus {
                    bus_name: "org.a".into(),
                    fallback: Some(vec!["a".into()]),
                },
            }],
            path: "/a.desktop".into(),
        }
    }

    pub fn node(id: i32, children: Vec<MenuNode>) -> MenuNode {
        MenuNode {
            id,
            label: "File".into(),
            access_key: Some('f'),
            kind: MenuKind::Normal,
            enabled: true,
            icon: IconRef::None,
            toggle: Toggle::Check(true),
            shortcut: Some("Ctrl+Q".into()),
            submenu: !children.is_empty(),
            children,
        }
    }

    pub fn menu() -> MenuTree {
        MenuTree {
            revision: 3,
            root: node(0, vec![node(1, Vec::new())]),
        }
    }

    pub fn notification() -> Notification {
        Notification {
            id: NotifId(5),
            app_name: "n".into(),
            app_icon: IconRef::Name("n".into()),
            desktop_entry: Some(AppId("n".into())),
            sender_pids: vec![100, 1],
            summary: "s".into(),
            body: RichText {
                spans: vec![Span {
                    text: "b".into(),
                    bold: true,
                    italic: false,
                    underline: true,
                    link: Some(0),
                }],
                links: vec!["https://x".into()],
            },
            actions: vec![NotifAction {
                key: "k".into(),
                label: "L".into(),
            }],
            default_action: true,
            action_icons: false,
            image: Some(IMAGE),
            urgency: Urgency::Critical,
            category: Some("im".into()),
            resident: false,
            transient: true,
            expire_timeout_ms: -1,
            received_unix_ms: 1_700_000_000_000,
            alive: true,
        }
    }

    pub fn player() -> Player {
        Player {
            id: PlayerId(2),
            generation: 1,
            bus_name: "org.mpris.MediaPlayer2.p".into(),
            identity: "P".into(),
            desktop_entry: None,
            pids: vec![7],
            status: Playback::Paused,
            loop_status: Some(LoopStatus::Playlist),
            shuffle: Some(false),
            can: PlayerCaps::PLAY | PlayerCaps::SEEK,
            track: Track {
                id: "/t".into(),
                title: "T".into(),
                artists: vec!["A".into()],
                album: "B".into(),
                length_us: Some(1_000_000),
                art: Some(IMAGE),
                art_blurred: None,
            },
            position: PositionSample {
                position_us: 5,
                rate: 1.0,
                sampled_mono_us: 9,
            },
        }
    }

    pub fn audio_node() -> AudioNode {
        AudioNode {
            id: NodeId(40),
            kind: NodeKind::Playback,
            name: "n".into(),
            description: "d".into(),
            icon_name: Some("i".into()),
            volume: 0.5,
            mute: true,
            device: Some(DeviceId(3)),
            target: Some(NodeId(41)),
            running: true,
            app: Some(StreamApp {
                name: "Firefox".into(),
                binary: Some("firefox".into()),
                pids: vec![10, 1],
                app_id: None,
                media_name: Some("m".into()),
            }),
        }
    }

    pub fn clip_entry(kind: ClipKind) -> ClipEntry {
        ClipEntry {
            id: ClipId(8),
            kind,
            search_text: "a".into(),
            copied_unix_ms: 1,
            source_app: Some("kitty".into()),
        }
    }

    pub fn objects() -> Vec<Object> {
        vec![
            Object::App(app()),
            Object::Favourites(Favourites {
                ids: vec![AppId("org.a".into())],
            }),
            Object::TrayItem(TrayItem {
                id: ItemId(1),
                generation: 2,
                title: "t".into(),
                sni_id: "s".into(),
                category: TrayCategory::Communications,
                status: TrayStatus::NeedsAttention,
                icon: IconRef::Image(IMAGE),
                overlay: IconRef::None,
                tooltip: Some(Tooltip {
                    title: "T".into(),
                    body: "B".into(),
                }),
                item_is_menu: true,
                has_menu: true,
                pid: Some(3),
            }),
            Object::Notification(notification()),
            Object::Prefs(Prefs {
                dnd: true,
                wallpaper: Some("/w/a.png".into()),
            }),
            Object::AudioNode(audio_node()),
            Object::AudioDevice(AudioDevice {
                id: DeviceId(3),
                name: "alsa".into(),
                description: "Card".into(),
                icon_name: None,
                profiles: vec![Profile {
                    index: 1,
                    name: "out".into(),
                    description: "Out".into(),
                    priority: 9,
                    available: Availability::Yes,
                }],
                active: 1,
            }),
            Object::AudioDefaults(AudioDefaults {
                sink: Some(NodeId(40)),
                source: None,
            }),
            Object::Player(player()),
            Object::Stats(Stats {
                cpu_percent: Some(12.5),
                ram_used: 4,
                ram_total: 16,
                gpu: GpuStats::Some {
                    name: "RTX".into(),
                    util_percent: 50.0,
                    vram_used: 1,
                    vram_total: 8,
                    vendor: GpuVendor::Nvidia,
                },
                sampled_mono_us: 77,
            }),
            Object::Weather(Weather {
                state: WeatherState::Ok,
                place: "Oslo".into(),
                units: TemperatureUnits::Celsius,
                current: Some(Current {
                    temperature: -2.5,
                    humidity_percent: 80,
                    code: 71,
                    is_day: false,
                }),
                today_max: Some(1.0),
                today_min: None,
                hourly: vec![Hour {
                    unix_s: 3600,
                    temperature: 0.5,
                    code: 3,
                    is_day: true,
                }],
                fetched_unix_s: Some(60),
                stale: false,
            }),
            Object::ClipEntry(clip_entry(ClipKind::Files {
                items: vec![FileItem {
                    name: "a".into(),
                    path: "/a".into(),
                    icon: IconRef::Name("text".into()),
                    exists: true,
                    thumb: None,
                }],
                more: 2,
            })),
            Object::WallpaperFolder(WallpaperFolder {
                path: "/w".into(),
                state: FolderState::Ready,
                count: 12,
            }),
            Object::Wallpaper(WallpaperItem {
                id: WallpaperId(0xfeed),
                path: "/w/a.png".into(),
                rel_path: "a.png".into(),
                mtime_unix_s: 5,
                thumb: Some(IMAGE),
            }),
            Object::PowerCaps(PowerCaps {
                suspend: Can::Yes,
                hibernate: Can::Na,
                reboot: Can::Challenge,
                power_off: Can::No,
            }),
        ]
    }

    /// Every kind of clipboard entry.
    pub fn clip_kinds() -> Vec<ClipKind> {
        vec![
            ClipKind::Text {
                preview: "p".into(),
                bytes: 1,
            },
            ClipKind::Image {
                thumb: Some(IMAGE),
                width: 2,
                height: 3,
                mime: "image/png".into(),
                bytes: 4,
            },
            ClipKind::Files {
                items: Vec::new(),
                more: 0,
            },
            ClipKind::Color {
                rgba: [1, 2, 3, 4],
                text: "#01020304".into(),
            },
            ClipKind::Link {
                url: "https://x".into(),
            },
        ]
    }

    pub fn object_refs() -> Vec<ObjectRef> {
        vec![
            ObjectRef::App(AppId("a".into())),
            ObjectRef::TrayItem(ItemId(1)),
            ObjectRef::Notification(NotifId(2)),
            ObjectRef::AudioNode(NodeId(3)),
            ObjectRef::AudioDevice(DeviceId(4)),
            ObjectRef::Player(PlayerId(5)),
            ObjectRef::ClipEntry(ClipId(6)),
            ObjectRef::Wallpaper(WallpaperId(7)),
        ]
    }

    pub fn events() -> Vec<Event> {
        vec![
            Event::NotificationArrived {
                id: NotifId(5),
                replaced: true,
            },
            Event::MenuChanged {
                item: ItemId(1),
                generation: 2,
                tree: menu(),
            },
            Event::LockRequested,
            Event::SleepImminent { cookie: 99 },
        ]
    }

    pub fn answers() -> Vec<Answer> {
        vec![
            Answer::Ok,
            Answer::Menu(menu()),
            Answer::Calc(Some(CalcResult {
                display: "= 11".into(),
                copy: "11".into(),
                kind: CalcKind::Currency,
                engine: CalcEngine::Fend,
            })),
            Answer::ClipboardContent {
                entries: vec![vec!["text/plain".into(), "UTF8_STRING".into()]],
            },
            Answer::Image(IMAGE),
        ]
    }

    pub fn failures() -> Vec<Failure> {
        vec![
            Failure::Timeout,
            Failure::HelperGone,
            Failure::Gone,
            Failure::Busy,
            Failure::Unavailable(Service::Audio),
            Failure::Denied,
            Failure::Invalid("i".into()),
            Failure::Failed("f".into()),
        ]
    }

    pub fn requests() -> Vec<Req> {
        let app = AppId("org.a".into());
        vec![
            Req::DbusActivate {
                app: app.clone(),
                action: Some("new".into()),
                token: "t".into(),
            },
            Req::SetFavourite {
                app: app.clone(),
                favourite: true,
            },
            Req::Launched { app },
            Req::TrayActivate {
                item: ItemId(1),
                generation: 2,
                kind: ActivateKind::ContextMenu,
                x: -3,
                y: 4,
                token: "t".into(),
            },
            Req::TrayScroll {
                item: ItemId(1),
                generation: 2,
                delta: -120,
                horizontal: true,
            },
            Req::MenuOpen {
                item: ItemId(1),
                generation: 2,
            },
            Req::MenuEvent {
                item: ItemId(1),
                generation: 2,
                node: 7,
                event: MenuEventKind::Hovered,
                token: None,
            },
            Req::MenuClosed { item: ItemId(1) },
            Req::NotifInvoke {
                id: NotifId(5),
                key: "k".into(),
                token: "t".into(),
            },
            Req::NotifDismiss {
                ids: vec![NotifId(5), NotifId(6)],
            },
            Req::NotifClearAll,
            Req::SetDnd { on: true },
            Req::SetVolume {
                node: NodeId(40),
                volume: 1.25,
            },
            Req::SetMute {
                node: NodeId(40),
                mute: false,
            },
            Req::SetDefault { node: NodeId(40) },
            Req::SetProfile {
                device: DeviceId(3),
                index: 2,
            },
            Req::Mpris {
                player: PlayerId(2),
                generation: 1,
                cmd: MprisCmd::SetLoop(LoopStatus::Track),
            },
            Req::MprisSetPosition {
                player: PlayerId(2),
                generation: 1,
                track: "/t".into(),
                position_us: 42,
            },
            Req::Calc {
                generation: 3,
                query: "1+1".into(),
            },
            Req::WeatherRefresh,
            Req::ClipboardRestore { entry: ClipId(8) },
            Req::ClipboardDelete { entry: ClipId(8) },
            Req::ClipboardWipe,
            Req::WallpaperScan,
            Req::WallpaperThumbs {
                ids: vec![WallpaperId(1)],
            },
            Req::WallpaperSet { id: WallpaperId(1) },
            Req::WallpaperDecode {
                path: "/w/a.png".into(),
                width: 2560,
                height: 1440,
                blurred: true,
                fill: WallpaperFill::Contain,
            },
            Req::Power {
                action: PowerAction::Hibernate,
            },
        ]
    }

    /// Every variant of `ToSkarn`: each object upserted, each reference removed, each event, each
    /// answer and each failure replied.
    pub fn to_skarn() -> Vec<ToSkarn> {
        let mut out = vec![
            ToSkarn::Hello(HelperHello {
                build: BuildId([7; 16]),
                pid: 1234,
                version: "0.1.0 (g1)".into(),
                services: vec![Service::Apps, Service::SleepLock],
            }),
            ToSkarn::Status {
                service: Service::Audio,
                state: ServiceState::Unavailable {
                    reason: crate::common::Unavailable::NoPipeWire,
                    detail: "d".into(),
                },
            },
            ToSkarn::Snapshot { domain: Domain::Tray },
        ];
        out.extend(objects().into_iter().map(ToSkarn::Upsert));
        out.extend(object_refs().into_iter().map(ToSkarn::Remove));
        out.push(ToSkarn::Done { seq: 1 << 33 });
        out.push(ToSkarn::Image(ImageDef {
            id: IMAGE,
            usage: ImageUse::WallThumb,
            width: 320,
            height: 180,
            stride: 1280,
        }));
        out.push(ToSkarn::ImageGone { id: IMAGE });
        let replies = answers().into_iter().map(Ok).chain(failures().into_iter().map(Err));
        out.extend(replies.enumerate().map(|(i, result)| ToSkarn::Reply {
            req: ReqId(i as u32 + 1),
            result,
        }));
        out.extend(events().into_iter().map(ToSkarn::Event));
        out.push(ToSkarn::ClipboardWant {
            serial: 4,
            mime_type: "text/plain".into(),
        });
        out
    }

    /// Every variant of `ToHelper`, each request included.
    pub fn to_helper() -> Vec<ToHelper> {
        let mut out = vec![
            ToHelper::Hello(SkarnHello {
                build: BuildId([7; 16]),
                skarn_pid: 99,
                config: config(),
                sizes: sizes(),
                held_images: vec![IMAGE],
                locked: true,
                watch: WatchSet::STATS | WatchSet::CLIPBOARD,
            }),
            ToHelper::Config(config()),
            ToHelper::Sizes(sizes()),
            ToHelper::Watch(WatchSet::WALLPAPERS),
            ToHelper::LockState { locked: false },
        ];
        out.extend(requests().into_iter().enumerate().map(|(i, body)| ToHelper::Request {
            req: ReqId(i as u32 + 1),
            body,
        }));
        out.extend([
            ToHelper::ImageRelease { ids: vec![IMAGE] },
            ToHelper::ImageWanted { ids: vec![IMAGE] },
            ToHelper::ClipboardOffered {
                serial: 4,
                mime_types: vec!["text/plain".into()],
                source: ClipSource {
                    app_id: Some("kitty".into()),
                    pid: Some(5),
                    sandboxed: false,
                    x11: true,
                },
            },
            ToHelper::ClipboardData {
                serial: 4,
                mime_type: "text/plain".into(),
            },
            ToHelper::ClipboardCleared,
            ToHelper::SleepLockReady { cookie: 99 },
            ToHelper::Shutdown,
        ]);
        out
    }
}

#[cfg(test)]
mod tests {
    use std::fmt::Debug;

    use serde::de::DeserializeOwned;

    use super::samples::{self, IMAGE};
    use super::*;
    use crate::wire::{WireError, decode, encode};

    fn hex(bytes: &[u8]) -> String {
        bytes.iter().map(|byte| format!("{byte:02x}")).collect()
    }

    fn round_trip<T: Serialize + DeserializeOwned + PartialEq + Debug>(value: &T) {
        let bytes = encode(value).unwrap();
        assert_eq!(&decode::<T>(&bytes).unwrap(), value);
    }

    /// Compares each sample's bytes with `golden`; on a difference, prints the whole list as it
    /// should be pasted after a deliberate change (a new variant appended, say).
    fn golden<T: Serialize + Debug>(name: &str, samples: &[T], golden: &[&str]) {
        let actual: Vec<String> = samples.iter().map(|s| hex(&encode(s).unwrap())).collect();
        if actual.len() != golden.len() || actual.iter().zip(golden).any(|(a, g)| a != g) {
            let listing: String = actual.iter().map(|a| format!("        \"{a}\",\n")).collect();
            let first = actual.iter().zip(golden).position(|(a, g)| a != g);
            panic!(
                "{name}: the wire format changed (first difference at sample {first:?}: {:?}); \
                 if that was meant, the golden bytes are now:\n{listing}",
                first.map(|i| &samples[i])
            );
        }
    }

    #[test]
    fn every_variant_round_trips_and_validates() {
        for msg in samples::to_skarn() {
            round_trip(&msg);
            msg.validate().unwrap_or_else(|err| panic!("{msg:?}: {err}"));
        }
        for msg in samples::to_helper() {
            round_trip(&msg);
            msg.validate().unwrap_or_else(|err| panic!("{msg:?}: {err}"));
        }
        for kind in samples::clip_kinds() {
            let object = Object::ClipEntry(samples::clip_entry(kind));
            round_trip(&object);
            object.validate().unwrap();
        }
        for cmd in [
            MprisCmd::PlayPause,
            MprisCmd::Play,
            MprisCmd::Pause,
            MprisCmd::Next,
            MprisCmd::Previous,
            MprisCmd::SetShuffle(true),
            MprisCmd::SetLoop(LoopStatus::None),
            MprisCmd::Raise,
        ] {
            round_trip(&cmd);
        }
        for toggle in [Toggle::None, Toggle::Check(false), Toggle::Radio(true)] {
            round_trip(&toggle);
        }
        for gpu in [GpuStats::None, GpuStats::Unsupported { name: "Arc".into() }] {
            round_trip(&gpu);
        }
        round_trip(&Launch::Dbus {
            bus_name: "b".into(),
            fallback: None,
        });
    }

    /// Every domain has objects, and each object and reference names its own.
    #[test]
    fn objects_cover_every_domain() {
        let domains = samples::objects()
            .iter()
            .fold(crate::common::DomainSet::empty(), |set, object| {
                set | object.domain().set()
            });
        assert_eq!(domains, crate::common::DomainSet::all());
        for reference in samples::object_refs() {
            let domain = reference.domain();
            assert!(samples::objects().iter().any(|object| object.domain() == domain));
        }
    }

    #[test]
    fn fds_are_declared_per_message() {
        for msg in samples::to_skarn() {
            let expected = match &msg {
                ToSkarn::Image(_) => FdCount::Exactly(1),
                ToSkarn::Reply {
                    result: Ok(Answer::ClipboardContent { entries }),
                    ..
                } => FdCount::Exactly(entries.len() as u8),
                _ => FdCount::NONE,
            };
            assert_eq!(msg.fds(), expected, "{msg:?}");
            assert!(!msg.kind().is_empty());
        }
        let four = ToSkarn::Reply {
            req: ReqId(1),
            result: Ok(Answer::ClipboardContent {
                entries: vec![Vec::new(); 4],
            }),
        };
        assert_eq!(four.fds(), FdCount::Exactly(4));
        for msg in samples::to_helper() {
            let expected = match msg {
                ToHelper::ClipboardData { .. } => FdCount::Exactly(1),
                _ => FdCount::NONE,
            };
            assert_eq!(msg.fds(), expected, "{msg:?}");
            assert!(!msg.kind().is_empty());
        }
    }

    /// One instance of each variant, byte for byte: a variant inserted or moved, or a field
    /// reordered, changes these (01 §4.1). Appending a variant adds a line.
    #[test]
    fn golden_bytes_to_skarn() {
        golden("ToSkarn", &samples::to_skarn(), GOLDEN_TO_SKARN);
    }

    #[test]
    fn golden_bytes_to_helper() {
        golden("ToHelper", &samples::to_helper(), GOLDEN_TO_HELPER);
    }

    #[test]
    fn golden_bytes_clip_kinds() {
        golden("ClipKind", &samples::clip_kinds(), GOLDEN_CLIP_KINDS);
    }

    /// The variant index of each fieldless enum and of the variants the samples do not reach.
    #[test]
    fn variant_indices_are_stable() {
        fn indices<T: Serialize + Debug>(values: &[T]) {
            for (index, value) in values.iter().enumerate() {
                assert_eq!(encode(value).unwrap()[0] as usize, index, "{value:?}");
            }
        }
        indices(&[
            ImageUse::TrayIcon,
            ImageUse::NotifIcon,
            ImageUse::NotifImage,
            ImageUse::MenuIcon,
            ImageUse::Art,
            ImageUse::ArtBlurred,
            ImageUse::ClipThumb,
            ImageUse::FileThumb,
            ImageUse::WallThumb,
            ImageUse::Wallpaper,
            ImageUse::WallpaperBlurred,
        ]);
        indices(&[
            TrayCategory::ApplicationStatus,
            TrayCategory::Communications,
            TrayCategory::SystemServices,
            TrayCategory::Hardware,
        ]);
        indices(&[TrayStatus::Passive, TrayStatus::Active, TrayStatus::NeedsAttention]);
        indices(&[
            ActivateKind::Primary,
            ActivateKind::Secondary,
            ActivateKind::ContextMenu,
        ]);
        indices(&[MenuKind::Normal, MenuKind::Separator]);
        indices(&[Toggle::None, Toggle::Check(true), Toggle::Radio(true)]);
        indices(&[
            MenuEventKind::Clicked,
            MenuEventKind::Hovered,
            MenuEventKind::Opened,
            MenuEventKind::Closed,
        ]);
        indices(&[Urgency::Low, Urgency::Normal, Urgency::Critical]);
        indices(&[Playback::Playing, Playback::Paused, Playback::Stopped]);
        indices(&[LoopStatus::None, LoopStatus::Track, LoopStatus::Playlist]);
        indices(&[
            MprisCmd::PlayPause,
            MprisCmd::Play,
            MprisCmd::Pause,
            MprisCmd::Next,
            MprisCmd::Previous,
            MprisCmd::SetShuffle(true),
            MprisCmd::SetLoop(LoopStatus::Track),
            MprisCmd::Raise,
        ]);
        indices(&[NodeKind::Sink, NodeKind::Source, NodeKind::Playback, NodeKind::Capture]);
        indices(&[Availability::Yes, Availability::No, Availability::Unknown]);
        indices(&[
            GpuStats::None,
            GpuStats::Unsupported { name: String::new() },
            GpuStats::Some {
                name: String::new(),
                util_percent: 0.0,
                vram_used: 0,
                vram_total: 0,
                vendor: GpuVendor::Amd,
            },
        ]);
        indices(&[GpuVendor::Nvidia, GpuVendor::Amd]);
        indices(&[
            WeatherState::Loading,
            WeatherState::NoPlace,
            WeatherState::Ok,
            WeatherState::Failed,
        ]);
        indices(&[CalcKind::Math, CalcKind::Conversion, CalcKind::Currency]);
        indices(&[CalcEngine::Qalc, CalcEngine::Fend]);
        indices(&[
            FolderState::Scanning,
            FolderState::Ready,
            FolderState::Missing,
            FolderState::Empty,
        ]);
        indices(&[WallpaperFill::Cover, WallpaperFill::Contain, WallpaperFill::Stretch]);
        indices(&[Can::Yes, Can::Challenge, Can::No, Can::Na]);
        indices(&[
            PowerAction::Suspend,
            PowerAction::Hibernate,
            PowerAction::Reboot,
            PowerAction::PowerOff,
        ]);
        indices(&[CalcMode::Auto, CalcMode::Qalc, CalcMode::Builtin, CalcMode::Off]);
        indices(&[GpuSource::Auto, GpuSource::Nvidia, GpuSource::Amd, GpuSource::None]);
        indices(&[TemperatureUnits::Celsius, TemperatureUnits::Fahrenheit]);
        indices(&[
            Launch::Exec {
                argv: Vec::new(),
                cwd: None,
                terminal: false,
            },
            Launch::Dbus {
                bus_name: String::new(),
                fallback: None,
            },
        ]);
    }

    #[test]
    fn unknown_bits_do_not_decode() {
        assert!(matches!(
            decode::<MainCategories>(&encode(&(1u16 << 11)).unwrap()),
            Err(WireError::Decode(_))
        ));
        assert!(matches!(
            decode::<PlayerCaps>(&encode(&0x80u8).unwrap()),
            Err(WireError::Decode(_))
        ));
        round_trip(&MainCategories::all());
        round_trip(&PlayerCaps::all());
    }

    // --- Bounds (01 §5.7): each has a passing case at the bound and a failing one past it. ---

    /// `make(max)` passes; `make(max + 1)` fails, naming `what`.
    fn bound<T: Validate + Debug>(what: &str, max: usize, make: impl Fn(usize) -> T) {
        let at = make(max);
        if let Err(err) = at.validate() {
            panic!("{what}: {max} should pass, got {err}");
        }
        match make(max + 1).validate() {
            Err(err) => assert_eq!(err.what(), what, "{what}: {err}"),
            Ok(()) => panic!("{what}: {} should fail", max + 1),
        }
    }

    fn s(len: usize) -> String {
        "x".repeat(len)
    }

    fn strings(n: usize) -> Vec<String> {
        vec!["x".into(); n]
    }

    fn with_app(change: impl Fn(&mut App)) -> Object {
        let mut app = samples::app();
        change(&mut app);
        Object::App(app)
    }

    fn with_notification(change: impl Fn(&mut Notification)) -> Object {
        let mut notification = samples::notification();
        change(&mut notification);
        Object::Notification(notification)
    }

    fn span(len: usize) -> Span {
        Span {
            text: s(len),
            ..Span::default()
        }
    }

    /// A chain of `depth` nodes below a root.
    fn chain(depth: usize) -> MenuNode {
        (0..depth).fold(samples::node(0, Vec::new()), |child, _| samples::node(0, vec![child]))
    }

    #[test]
    fn string_bounds() {
        bound("mime type", bounds::STRING, |n| ToSkarn::ClipboardWant {
            serial: 1,
            mime_type: s(n),
        });
        bound("app name", bounds::APP_NAME, |n| with_app(|app| app.name = s(n)));
        bound("app generic name", bounds::APP_NAME, |n| {
            with_app(|app| app.generic_name = s(n))
        });
        bound("app comment", bounds::APP_COMMENT, |n| {
            with_app(|app| app.comment = s(n))
        });
        bound("app keywords", bounds::APP_KEYWORD, |n| {
            with_app(|app| app.keywords = vec![s(n)])
        });
        bound("app keywords", bounds::APP_KEYWORDS, |n| {
            with_app(|app| app.keywords = strings(n))
        });
        bound("app path", bounds::PATH, |n| with_app(|app| app.path = s(n)));
        bound("icon name", bounds::STRING, |n| {
            with_app(|app| app.icon = IconRef::Name(s(n)))
        });
        bound("failure detail", bounds::STRING, |n| ToSkarn::Reply {
            req: ReqId(1),
            result: Err(Failure::Failed(s(n))),
        });
        bound("service detail", bounds::STRING, |n| ToSkarn::Status {
            service: Service::Weather,
            state: ServiceState::Unavailable {
                reason: crate::common::Unavailable::Offline,
                detail: s(n),
            },
        });
        bound("helper version", bounds::STRING, |n| {
            ToSkarn::Hello(HelperHello {
                build: crate::BUILD_ID,
                pid: 1,
                version: s(n),
                services: Vec::new(),
            })
        });
        bound("calculator query", bounds::STRING, |n| Req::Calc {
            generation: 1,
            query: s(n),
        });
        bound("wallpaper path", bounds::PATH, |n| Req::WallpaperDecode {
            path: s(n),
            width: 1,
            height: 1,
            blurred: false,
            fill: WallpaperFill::Cover,
        });
    }

    #[test]
    fn app_bounds() {
        bound("app actions", bounds::APP_ACTIONS, |n| {
            with_app(|app| app.actions = vec![app.actions[0].clone(); n])
        });
        bound("argv", bounds::ARGV, |n| {
            with_app(|app| {
                app.launch = Launch::Exec {
                    argv: strings(n),
                    cwd: None,
                    terminal: false,
                }
            })
        });
        bound("argv", bounds::ARG, |n| {
            with_app(|app| {
                app.launch = Launch::Dbus {
                    bus_name: "b".into(),
                    fallback: Some(vec![s(n)]),
                }
            })
        });
        bound("favourites", bounds::APPS, |n| {
            Object::Favourites(Favourites {
                ids: vec![AppId("a".into()); n],
            })
        });
    }

    #[test]
    fn replica_counts() {
        let counts: Vec<_> = samples::objects().iter().map(|o| (o.domain(), o.max_count())).collect();
        let max = |object: &Object| object.max_count().unwrap();
        assert_eq!(max(&Object::App(samples::app())), 5000);
        assert_eq!(max(&Object::Notification(samples::notification())), 1000);
        assert_eq!(max(&Object::Player(samples::player())), 32);
        assert_eq!(max(&Object::AudioNode(samples::audio_node())), 512);
        let singletons = counts.iter().filter(|(_, max)| max.is_none()).count();
        assert_eq!(singletons, 7, "{counts:?}");
        let by_kind = [
            (Domain::Tray, 64),
            (Domain::Clipboard, 1000),
            (Domain::Wallpapers, 20_000),
        ];
        for (domain, expected) in by_kind {
            assert!(counts.contains(&(domain, Some(expected))), "{domain:?}");
        }
        assert!(counts.contains(&(Domain::Audio, Some(64))), "audio devices");
    }

    #[test]
    fn menu_bounds() {
        bound("menu label", bounds::MENU_LABEL, |n| {
            let mut tree = samples::menu();
            tree.root.children[0].label = s(n);
            Answer::Menu(tree)
        });
        bound("menu depth", bounds::MENU_DEPTH, |depth| {
            Answer::Menu(MenuTree {
                revision: 1,
                root: chain(depth),
            })
        });
        // The root counts: `n - 1` children.
        bound("menu nodes", bounds::MENU_NODES, |n| {
            Answer::Menu(MenuTree {
                revision: 1,
                root: samples::node(0, vec![samples::node(1, Vec::new()); n - 1]),
            })
        });
        // Nodes are counted at every depth: pairs under the root, and one leaf when odd.
        bound("menu nodes", bounds::MENU_NODES, |n| {
            let mut children = vec![chain(1); (n - 1) / 2];
            if (n - 1) % 2 == 1 {
                children.push(samples::node(9, Vec::new()));
            }
            Event::MenuChanged {
                item: ItemId(1),
                generation: 1,
                tree: MenuTree {
                    revision: 1,
                    root: samples::node(0, children),
                },
            }
        });
    }

    /// Decoding refuses a tree deeper than the bound before recursing further, so a deep tree
    /// cannot overflow the stack; and the count is right again for the next message.
    #[test]
    fn a_deep_menu_does_not_decode() {
        let at = encode(&chain(bounds::MENU_DEPTH)).unwrap();
        assert_eq!(decode::<MenuNode>(&at).unwrap(), chain(bounds::MENU_DEPTH));
        let past = encode(&chain(bounds::MENU_DEPTH + 1)).unwrap();
        assert!(matches!(decode::<MenuNode>(&past), Err(WireError::Decode(_))));

        // A node with one child, a million deep: id, label, access key, kind, enabled, icon,
        // toggle, shortcut and submenu all zero, then one child.
        let mut hostile = Vec::new();
        for _ in 0..1_000_000 {
            hostile.extend_from_slice(&[0, 0, 0, 0, 0, 0, 0, 0, 0, 1]);
        }
        assert!(matches!(decode::<MenuNode>(&hostile), Err(WireError::Decode(_))));
        assert_eq!(decode::<MenuNode>(&at).unwrap(), chain(bounds::MENU_DEPTH));
    }

    #[test]
    fn notification_bounds() {
        bound("notification summary", bounds::NOTIF_SUMMARY, |n| {
            with_notification(|notif| notif.summary = s(n))
        });
        bound("notification body", bounds::NOTIF_BODY, |n| {
            with_notification(|notif| {
                notif.body = RichText {
                    spans: vec![span(n / 2), span(n - n / 2)],
                    links: Vec::new(),
                }
            })
        });
        bound("body spans", bounds::NOTIF_SPANS, |n| {
            with_notification(|notif| notif.body.spans = vec![span(1); n])
        });
        bound("body links", bounds::NOTIF_LINKS, |n| {
            with_notification(|notif| notif.body.links = strings(n))
        });
        bound("body links", bounds::NOTIF_LINK, |n| {
            with_notification(|notif| notif.body.links = vec![s(n)])
        });
        bound("notification actions", bounds::NOTIF_ACTIONS, |n| {
            with_notification(|notif| notif.actions = vec![notif.actions[0].clone(); n])
        });
        bound("action label", bounds::NOTIF_ACTION_LABEL, |n| {
            with_notification(|notif| notif.actions[0].label = s(n))
        });
        bound("notification pids", bounds::PIDS, |n| {
            with_notification(|notif| notif.sender_pids = vec![1; n])
        });
        bound("dismissed notifications", bounds::NOTIFICATIONS, |n| {
            Req::NotifDismiss {
                ids: vec![NotifId(1); n],
            }
        });
        // A span's link must name one of the links.
        let bad = with_notification(|notif| notif.body.spans[0].link = Some(1));
        assert_eq!(bad.validate().unwrap_err().what(), "span link");
    }

    #[test]
    fn audio_player_weather_bounds() {
        bound("device profiles", bounds::AUDIO_PROFILES, |n| {
            let Object::AudioDevice(mut device) = samples::objects().swap_remove(6) else {
                unreachable!()
            };
            device.profiles = vec![device.profiles[0].clone(); n];
            Object::AudioDevice(device)
        });
        bound("stream pids", bounds::PIDS, |n| {
            let mut node = samples::audio_node();
            node.app.as_mut().unwrap().pids = vec![1; n];
            Object::AudioNode(node)
        });
        bound("player pids", bounds::PIDS, |n| {
            let mut player = samples::player();
            player.pids = vec![1; n];
            Object::Player(player)
        });
        bound("track artists", bounds::ARTISTS, |n| {
            let mut player = samples::player();
            player.track.artists = strings(n);
            Object::Player(player)
        });
        bound("weather hours", bounds::WEATHER_HOURS, |n| {
            let Object::Weather(mut weather) = samples::objects().swap_remove(10) else {
                unreachable!()
            };
            weather.hourly = vec![weather.hourly[0]; n];
            Object::Weather(weather)
        });
        for volume in [-0.1, 1.51, f32::NAN, f32::INFINITY] {
            let mut node = samples::audio_node();
            node.volume = volume;
            assert_eq!(Object::AudioNode(node).validate().unwrap_err().what(), "volume");
            let req = Req::SetVolume {
                node: NodeId(1),
                volume,
            };
            assert_eq!(req.validate().unwrap_err().what(), "volume");
        }
        let mut player = samples::player();
        player.position.rate = f64::NAN;
        assert_eq!(Object::Player(player).validate().unwrap_err().what(), "playback rate");
    }

    #[test]
    fn clipboard_bounds() {
        bound("clipboard preview", bounds::CLIP_PREVIEW, |n| {
            Object::ClipEntry(samples::clip_entry(ClipKind::Text {
                preview: s(n),
                bytes: 0,
            }))
        });
        bound("clipboard search text", bounds::CLIP_PREVIEW, |n| {
            let mut entry = samples::clip_entry(ClipKind::Link { url: "u".into() });
            entry.search_text = s(n);
            Object::ClipEntry(entry)
        });
        bound("clipboard files", bounds::CLIP_FILES, |n| {
            let Object::ClipEntry(entry) = samples::objects().swap_remove(11) else {
                unreachable!()
            };
            let ClipKind::Files { items, .. } = entry.kind else {
                unreachable!()
            };
            Object::ClipEntry(samples::clip_entry(ClipKind::Files {
                items: vec![items[0].clone(); n],
                more: 0,
            }))
        });
        bound("offered mime types", bounds::MIME_TYPES, |n| {
            ToHelper::ClipboardOffered {
                serial: 1,
                mime_types: strings(n),
                source: ClipSource::default(),
            }
        });
        bound("clipboard content", bounds::CLIP_CONTENT_ENTRIES, |n| {
            Answer::ClipboardContent {
                entries: vec![vec!["text/plain".into()]; n],
            }
        });
        let none = Answer::ClipboardContent { entries: Vec::new() };
        assert!(matches!(none.validate(), Err(BoundError::TooFew { .. })));
    }

    #[test]
    fn image_bounds() {
        bound("held images", bounds::HELD_IMAGES, |n| {
            let Some(ToHelper::Hello(mut hello)) = samples::to_helper().into_iter().next() else {
                unreachable!()
            };
            hello.held_images = vec![IMAGE; n];
            ToHelper::Hello(hello)
        });
        bound("image ids", bounds::IMAGE_IDS, |n| ToHelper::ImageRelease {
            ids: vec![IMAGE; n],
        });
        bound("image ids", bounds::IMAGE_IDS, |n| ToHelper::ImageWanted {
            ids: vec![IMAGE; n],
        });
        bound("wallpaper thumbnails", bounds::WALLPAPER_THUMBS, |n| {
            Req::WallpaperThumbs {
                ids: vec![WallpaperId(1); n],
            }
        });

        let def = |usage, width, height, stride| ImageDef {
            id: IMAGE,
            usage,
            width,
            height,
            stride,
        };
        for usage in [ImageUse::TrayIcon, ImageUse::Art, ImageUse::Wallpaper] {
            let (side, _) = usage.limit();
            assert!(def(usage, side, side, side * 4).validate().is_ok(), "{usage:?}");
            let too_wide = def(usage, side + 1, 1, (side + 1) * 4).validate();
            assert_eq!(too_wide.unwrap_err().what(), "image size", "{usage:?}");
        }
        assert_eq!(def(ImageUse::Art, 0, 1, 0).validate().unwrap_err().what(), "image size");
        assert_eq!(
            def(ImageUse::Art, 4, 4, 15).validate().unwrap_err().what(),
            "image stride"
        );
        assert_eq!(
            def(ImageUse::Art, 4, 4, 18).validate().unwrap_err().what(),
            "image stride"
        );
        // 256 × 256 fits 256 KiB only with a tight stride.
        assert_eq!(
            def(ImageUse::TrayIcon, 256, 256, 1028).validate().unwrap_err().what(),
            "image bytes"
        );

        let mut sizes = samples::sizes();
        sizes.tray = 256;
        assert!(sizes.validate().is_ok());
        sizes.tray = 257;
        assert_eq!(sizes.validate().unwrap_err().what(), "image sizes");

        for (width, height) in [(0, 1), (1, 0), (8193, 1)] {
            let req = Req::WallpaperDecode {
                path: "/w".into(),
                width,
                height,
                blurred: false,
                fill: WallpaperFill::Stretch,
            };
            assert_eq!(req.validate().unwrap_err().what(), "wallpaper size");
        }
    }

    #[test]
    fn config_bounds() {
        let mut config = samples::config();
        assert!(config.validate().is_ok());
        config.clipboard.as_mut().unwrap().history_size = 1001;
        assert_eq!(config.validate().unwrap_err().what(), "clipboard history");
        config.clipboard.as_mut().unwrap().history_size = 0;
        assert_eq!(config.validate().unwrap_err().what(), "clipboard history");
        config.clipboard = None;
        config.weather.as_mut().unwrap().coordinates = Some((91.0, 0.0));
        assert_eq!(config.validate().unwrap_err().what(), "latitude");
        config.weather = None;
        config.notifications.as_mut().unwrap().history_size = 1001;
        assert_eq!(config.validate().unwrap_err().what(), "notification history");
        config.notifications = None;
        config.favourites_file = s(bounds::PATH + 1).into();
        assert_eq!(config.validate().unwrap_err().what(), "favourites file");
        let hello = ToHelper::Config(config);
        assert_eq!(hello.validate().unwrap_err().what(), "favourites file");
    }

    const GOLDEN_TO_SKARN: &[&str] = &[
        "0007070707070707070707070707070707d2090a302e312e30202867312902020e",
        "010704020164",
        "0202",
        "0300056f72672e6101410147014301016b010161880801017700020161022d6201012f0101036e6577034e657702a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a501056f72672e61010101610a2f612e6465736b746f70",
        "030101056f72672e61",
        "0302010201740173010202a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a500010154014201010103",
        "030305016e01016e01016e02640101730101620100010100010968747470733a2f2f7801016b014c010001a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5020102696d00010180a0abfef96201",
        "03040101082f772f612e706e67",
        "03052802016e01640101690000003f010103012901010746697265666f78010766697265666f78020a010001016d",
        "03060304616c73610443617264000101036f7574034f7574090001",
        "0307012800",
        "03080201186f72672e6d707269732e4d65646961506c61796572322e700150000107010102010011022f74015401014101420180897a01a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5000a000000000000f03f09",
        "0309010000484104100203525458000048420108004d",
        "030a02044f736c6f0001000020c0504700010000803f0001a0380000003f0301017800",
        "030b0802010161022f6101047465787401000201610201056b69747479",
        "030c022f77010c",
        "030dedfd03082f772f612e706e6705612e706e670a01a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5",
        "030e00030102",
        "04000161",
        "040101",
        "040202",
        "040303",
        "040404",
        "040505",
        "040606",
        "040707",
        "058080808020",
        "06a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a508c002b401800a",
        "07a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5",
        "08010000",
        "0802000103000446696c65010166000100010101064374726c2b510101020446696c65010166000100010101064374726c2b510000",
        "0803000201043d2031310231310201",
        "0804000301020a746578742f706c61696e0b555446385f535452494e47",
        "08050004a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5",
        "08060100",
        "08070101",
        "08080102",
        "08090103",
        "080a010407",
        "080b0105",
        "080c01060169",
        "080d01070166",
        "09000501",
        "0901010203000446696c65010166000100010101064374726c2b510101020446696c65010166000100010101064374726c2b510000",
        "0902",
        "090363",
        "0a040a746578742f706c61696e",
    ];
    const GOLDEN_TO_HELPER: &[&str] = &[
        "000707070707070707070707070707070763092f732f662e6a736f6e01010101044f736c6f010000000000c04d400000000000802540010f0001c8010701f4038080400100022f7701020106627265657a6501001630800110ac0260c002b40101a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a50109",
        "01092f732f662e6a736f6e01010101044f736c6f010000000000c04d400000000000802540010f0001c8010701f4038080400100022f7701020106627265657a650100",
        "021630800110ac0260c002b401",
        "0310",
        "0400",
        "050100056f72672e6101036e65770174",
        "050201056f72672e6101",
        "050302056f72672e61",
        "05040301020205080174",
        "0505040102ef0101",
        "0506050102",
        "05070601020e0100",
        "05080701",
        "05090805016b0174",
        "050a09020506",
        "050b0a",
        "050c0b01",
        "050d0c280000a03f",
        "050e0d2800",
        "050f0e28",
        "05100f0302",
        "05111002010601",
        "0512110201022f7454",
        "0513120303312b31",
        "051413",
        "05151408",
        "05161508",
        "051716",
        "051817",
        "0519180101",
        "051a1901",
        "051b1a082f772f612e706e678014a00b0101",
        "051c1b01",
        "0601a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5",
        "0701a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5",
        "0804010a746578742f706c61696e01056b6974747901050001",
        "09040a746578742f706c61696e",
        "0a",
        "0b63",
        "0c",
    ];
    const GOLDEN_CLIP_KINDS: &[&str] = &[
        "00017001",
        "0101a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5020309696d6167652f706e6704",
        "020000",
        "030102030409233031303230333034",
        "040968747470733a2f2f78",
    ];
}
