//! The system tray (01 §6.3.2, §7.3.4): the StatusNotifierItem watcher, the host, and the items'
//! menus through [`super::dbusmenu`].
//!
//! * **The watcher.** While the helper owns `org.kde.StatusNotifierWatcher` (claimed with the other
//!   names before anything else, contract A16) it serves [`Watcher`] at `/StatusNotifierWatcher`:
//!   items register by bus name or, as libappindicator and Electron do, by object path (the item
//!   is then the sender's unique name and that path); hosts register too, and both are forgotten
//!   when their name leaves the bus. The object is served *before* the name is claimed
//!   ([`serve_watcher`]), so an item that registers the moment the name changes hands (every item
//!   does, after a helper restart) is never refused.
//! * **The host.** The tray is also a host, `org.kde.StatusNotifierHost-<pid>-1`. When another
//!   program holds the watcher's name (the Quickshell port, Plasma), `TrayWatcher` is `Taken` and
//!   the host registers with that watcher instead, reads its `RegisteredStatusNotifierItems` and
//!   follows its signals, so `Tray` stays `Ready` next to another desktop; when the name is freed,
//!   the helper claims it and becomes the watcher, and the items register again with it.
//! * **Items.** Each item's properties are read once and again after each of its `New*` signals
//!   (a burst of them is read once, [`SETTLE`]); an item that does not answer within
//!   [`READ_PATIENCE`] is shown with its name and no icon. At most [`bounds::TRAY_ITEMS`] are
//!   published, in registration order.
//! * **Icons** (contract A8: Skarn never decodes an application's file): `IconName` is sent as a
//!   theme name for Skarn to resolve, unless `IconThemePath` is set, in which case the helper
//!   looks the name up in that directory and decodes the file it finds ([`find_icon`]); an
//!   absolute path in `IconName` is decoded here too. Without a name, `IconPixmap` is used: the
//!   smallest pixmap at least as large as the tray's icon size, else the largest
//!   ([`pick_pixmap`]). The attention icon replaces the icon while the item `NeedsAttention`; the
//!   overlay icon is sent beside it.
//! * **Menus.** `MenuOpen` asks `AboutToShow(0)` and reads two levels; a submenu Skarn opens is
//!   read then and grafted in; while a menu is open its `LayoutUpdated` and
//!   `ItemsPropertiesUpdated` are followed and the whole menu is read again, at most every
//!   [`MENU_INTERVAL`], and sent as `MenuChanged`.
//! * **Activation.** Skarn mints the activation token at the click (01 ARC-9); the helper passes it
//!   to the item with KDE's `ProvideXdgActivationToken` (an item without that method is fine)
//!   before `Activate`, `SecondaryActivate`, `ContextMenu` or a menu entry's `clicked`, so the
//!   application may raise its window.

use std::collections::HashMap;
use std::io::Read;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use futures_util::{FutureExt, StreamExt};
use skarn_panel_proto::common::{Unavailable, bounds};
use skarn_panel_proto::panel::{
    ActivateKind, Answer, Domain, Event, Failure, IconRef, ImageUse, ItemId, MenuEventKind, Object, ObjectRef,
    PanelHelperConfig, Req, Service, ServiceState, Tooltip, TrayCategory, TrayItem, TrayStatus, WatchSet,
};
use tokio::sync::{mpsc, watch};
use tokio::time::Instant;
use zbus::fdo::{RequestNameFlags, RequestNameReply};
use zbus::interface;
use zbus::message::Header;
use zbus::object_server::{InterfaceRef, SignalEmitter};
use zbus::proxy::{CacheProperties, SignalStream};
use zbus::zvariant::{OwnedObjectPath, OwnedValue};

use super::dbusmenu::{self, Node, clip};
use super::{NameClaim, Request, Responder, ServiceCx, ServiceSpec};
use crate::images::{self, DecodeError, Fit, Input, Limits, Origin, Pixels};

/// The watcher's bus name, object and interface.
pub const WATCHER: &str = "org.kde.StatusNotifierWatcher";
pub const WATCHER_PATH: &str = "/StatusNotifierWatcher";

/// The items' interface.
pub const ITEM_INTERFACE: &str = "org.kde.StatusNotifierItem";

/// Where an item registered by bus name serves itself.
pub const ITEM_PATH: &str = "/StatusNotifierItem";

/// How long reading an item's properties may take (01 §7.3.4).
pub const READ_PATIENCE: Duration = Duration::from_secs(1);

/// How long a call on an item may take: within Skarn's 5 s deadline for the request.
pub const CALL_PATIENCE: Duration = Duration::from_secs(2);

/// How long after an item's signal more of them are waited for before its properties are read
/// again: an application changing its icon, tooltip and status at once is read once.
pub const SETTLE: Duration = Duration::from_millis(30);

/// The shortest time between two readings of an open menu that keeps changing (10 Hz, 01 §6.3.2).
pub const MENU_INTERVAL: Duration = Duration::from_millis(100);

/// The most items and hosts the watcher keeps: registrations are open to every program on the
/// bus, so its lists are bounded (the host publishes at most [`bounds::TRAY_ITEMS`] of them).
pub const WATCHER_ITEMS: usize = 256;
pub const WATCHER_HOSTS: usize = 64;

/// The icon size when Skarn has not said one (it always does; the tests may not).
pub const DEFAULT_ICON_SIZE: u32 = 32;

/// The most menu icons decoded for one reading of a menu.
pub const MENU_ICONS: usize = 64;

/// The most pixmaps of one icon considered.
pub const PIXMAPS: usize = 16;

/// How deep [`find_icon`] looks below an `IconThemePath` (`hicolor/22x22/apps/x.png` is 3), and
/// how many directory entries it reads at most.
pub const FIND_DEPTH: usize = 4;
pub const FIND_ENTRIES: usize = 4096;

/// The tray service.
pub fn spec() -> ServiceSpec {
    ServiceSpec::new(Service::Tray, Some(Domain::Tray), run)
}

/// The host's bus name: one per process, so it cannot be taken (01 §7.5).
pub fn host_name() -> String {
    format!("org.kde.StatusNotifierHost-{}-1", std::process::id())
}

/// Item ids are never reused in a helper's life, restarts of the service included.
static NEXT_ITEM: AtomicU64 = AtomicU64::new(1);

/// Menu readings, to tell a stale one from the menu open now.
static NEXT_MENU: AtomicU64 = AtomicU64::new(1);

// ---------------------------------------------------------------------------------------------
// Addresses
// ---------------------------------------------------------------------------------------------

/// Where an item is: the bus name it is served on and its object path.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Address {
    pub service: String,
    pub path: String,
}

impl Address {
    /// An entry of `RegisteredStatusNotifierItems`: `service/path` (KDE's form, and this
    /// watcher's), or a bare `service` served at [`ITEM_PATH`] (some other watchers' form).
    pub fn parse(entry: &str) -> Option<Address> {
        let (service, path) = match entry.find('/') {
            Some(0) => return None,
            Some(slash) => (&entry[..slash], &entry[slash..]),
            None => (entry, ITEM_PATH),
        };
        (valid_bus_name(service) && valid_path(path)).then(|| Address {
            service: service.to_owned(),
            path: path.to_owned(),
        })
    }

    /// The entry this watcher lists it as.
    pub fn entry(&self) -> String {
        format!("{}{}", self.service, self.path)
    }
}

fn valid_bus_name(name: &str) -> bool {
    zbus::names::BusName::try_from(name).is_ok()
}

fn valid_path(path: &str) -> bool {
    zbus::zvariant::ObjectPath::try_from(path).is_ok()
}

// ---------------------------------------------------------------------------------------------
// The watcher
// ---------------------------------------------------------------------------------------------

/// The registered items, each with how many times it registered (a registration of an item
/// already listed makes the host read it afresh, with a new generation).
pub type Registered = Vec<(String, u32)>;

#[derive(Default)]
struct WatcherState {
    items: Registered,
    hosts: Vec<String>,
}

/// `org.kde.StatusNotifierWatcher`. Its lists live as long as the object does, which outlives a
/// restart of the tray service (the object stays on the connection), so a service that panicked
/// finds its items again.
pub struct Watcher {
    state: Mutex<WatcherState>,
    items: watch::Sender<Registered>,
}

impl Watcher {
    /// A watcher knowing this helper's host already: an application that asks whether a host
    /// exists before it registers is told yes from the moment the name is claimed.
    fn new() -> Watcher {
        Watcher {
            state: Mutex::new(WatcherState {
                items: Vec::new(),
                hosts: vec![host_name()],
            }),
            items: watch::Sender::new(Vec::new()),
        }
    }

    fn lock(&self) -> MutexGuard<'_, WatcherState> {
        self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Adds `entry` (or counts its registration again); whether it is new, or `None` when the
    /// list is full.
    fn add_item(&self, entry: String) -> Option<bool> {
        let mut state = self.lock();
        let fresh = match state.items.iter().position(|(known, _)| *known == entry) {
            Some(index) => {
                let count = &mut state.items[index].1;
                *count = count.wrapping_add(1);
                false
            }
            None if state.items.len() >= WATCHER_ITEMS => return None,
            None => {
                state.items.push((entry, 1));
                true
            }
        };
        self.items.send_replace(state.items.clone());
        Some(fresh)
    }

    /// Adds `name` to the hosts; whether it is the first.
    fn add_host(&self, name: String) -> bool {
        let mut state = self.lock();
        let first = state.hosts.is_empty();
        if !state.hosts.contains(&name) && state.hosts.len() < WATCHER_HOSTS {
            state.hosts.push(name);
        }
        first && !state.hosts.is_empty()
    }

    /// Forgets what `name` served: its items (returned) and its host, and whether that left no
    /// host at all.
    fn forget(&self, name: &str) -> (Vec<String>, bool) {
        let mut state = self.lock();
        let mut gone = Vec::new();
        state.items.retain(|(entry, _)| {
            let theirs = Address::parse(entry).is_some_and(|address| address.service == name);
            if theirs {
                gone.push(entry.clone());
            }
            !theirs
        });
        let had_host = !state.hosts.is_empty();
        state.hosts.retain(|host| host != name);
        if !gone.is_empty() {
            self.items.send_replace(state.items.clone());
        }
        (gone, had_host && state.hosts.is_empty())
    }

    fn entries(&self) -> Vec<String> {
        self.lock().items.iter().map(|(entry, _)| entry.clone()).collect()
    }
}

#[interface(name = "org.kde.StatusNotifierWatcher")]
impl Watcher {
    /// `service` is a bus name (the item is at `/StatusNotifierItem`) or an object path on the
    /// caller's connection.
    async fn register_status_notifier_item(
        &self,
        #[zbus(header)] header: Header<'_>,
        #[zbus(connection)] bus: &zbus::Connection,
        #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
        service: String,
    ) -> zbus::fdo::Result<()> {
        let sender = header
            .sender()
            .map(|sender| sender.to_string())
            .ok_or_else(|| zbus::fdo::Error::InvalidArgs("no sender".into()))?;
        let address = if service.starts_with('/') {
            Address {
                service: sender,
                path: service,
            }
        } else {
            Address {
                service,
                path: ITEM_PATH.to_owned(),
            }
        };
        if !valid_bus_name(&address.service) || !valid_path(&address.path) {
            return Err(zbus::fdo::Error::InvalidArgs(format!(
                "not an item: {:?}",
                address.entry()
            )));
        }
        // A name nobody owns would be an item nobody serves, and would never be forgotten.
        if address.service != header.sender().map(|sender| sender.as_str()).unwrap_or("")
            && !has_owner(bus, &address.service).await
        {
            return Err(zbus::fdo::Error::InvalidArgs(format!(
                "{} is not on the bus",
                address.service
            )));
        }
        let entry = address.entry();
        match self.add_item(entry.clone()) {
            None => Err(zbus::fdo::Error::LimitsExceeded(format!(
                "more than {WATCHER_ITEMS} items"
            ))),
            Some(false) => Ok(()),
            Some(true) => {
                tracing::debug!("tray item registered: {entry}");
                let _ = Watcher::status_notifier_item_registered(&emitter, &entry).await;
                let _ = self.registered_status_notifier_items_changed(&emitter).await;
                Ok(())
            }
        }
    }

    async fn register_status_notifier_host(
        &self,
        #[zbus(header)] header: Header<'_>,
        #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
        service: String,
    ) -> zbus::fdo::Result<()> {
        let name = if valid_bus_name(&service) {
            service
        } else {
            header
                .sender()
                .map(|sender| sender.to_string())
                .ok_or_else(|| zbus::fdo::Error::InvalidArgs("no sender".into()))?
        };
        if self.add_host(name) {
            let _ = Watcher::status_notifier_host_registered(&emitter).await;
            let _ = self.is_status_notifier_host_registered_changed(&emitter).await;
        }
        Ok(())
    }

    #[zbus(property)]
    fn registered_status_notifier_items(&self) -> Vec<String> {
        self.entries()
    }

    #[zbus(property)]
    fn is_status_notifier_host_registered(&self) -> bool {
        !self.lock().hosts.is_empty()
    }

    #[zbus(property)]
    fn protocol_version(&self) -> i32 {
        0
    }

    #[zbus(signal)]
    async fn status_notifier_item_registered(emitter: &SignalEmitter<'_>, service: &str) -> zbus::Result<()>;

    #[zbus(signal)]
    async fn status_notifier_item_unregistered(emitter: &SignalEmitter<'_>, service: &str) -> zbus::Result<()>;

    #[zbus(signal)]
    async fn status_notifier_host_registered(emitter: &SignalEmitter<'_>) -> zbus::Result<()>;

    #[zbus(signal)]
    async fn status_notifier_host_unregistered(emitter: &SignalEmitter<'_>) -> zbus::Result<()>;
}

/// Whether `name` has an owner on `bus`.
async fn has_owner(bus: &zbus::Connection, name: &str) -> bool {
    let Ok(name) = zbus::names::BusName::try_from(name) else {
        return false;
    };
    let Ok(dbus) = zbus::fdo::DBusProxy::new(bus).await else {
        return false;
    };
    matches!(
        tokio::time::timeout(READ_PATIENCE, dbus.name_has_owner(name)).await,
        Ok(Ok(true))
    )
}

/// Serves the watcher on `bus` unless it is served already, and returns it. Called before the
/// watcher's name is claimed (by [`super::Buses::connect`] and again before every claim of the
/// service's), so registrations are answered from the moment the name is the helper's.
pub async fn serve_watcher(bus: &zbus::Connection) -> zbus::Result<InterfaceRef<Watcher>> {
    let server = bus.object_server();
    if let Ok(watcher) = server.interface::<_, Watcher>(WATCHER_PATH).await {
        return Ok(watcher);
    }
    server.at(WATCHER_PATH, Watcher::new()).await?;
    server.interface::<_, Watcher>(WATCHER_PATH).await
}

/// Takes the watcher off `bus` (the name is another program's, or the tray was switched off).
async fn unserve_watcher(bus: &zbus::Connection) {
    let _ = bus.object_server().remove::<Watcher, _>(WATCHER_PATH).await;
}

/// Forgets everything `name` served, with the watcher's signals.
async fn watcher_forget(watcher: &InterfaceRef<Watcher>, name: &str) {
    let (gone, no_host) = watcher.get().await.forget(name);
    let emitter = watcher.signal_emitter();
    for entry in &gone {
        tracing::debug!("tray item unregistered: {entry}");
        let _ = Watcher::status_notifier_item_unregistered(emitter, entry).await;
    }
    if !gone.is_empty() {
        let _ = watcher
            .get()
            .await
            .registered_status_notifier_items_changed(emitter)
            .await;
    }
    if no_host {
        let _ = Watcher::status_notifier_host_unregistered(emitter).await;
        let _ = watcher
            .get()
            .await
            .is_status_notifier_host_registered_changed(emitter)
            .await;
    }
}

// ---------------------------------------------------------------------------------------------
// What an item shows
// ---------------------------------------------------------------------------------------------

/// `IconPixmap` and its kin: `(width, height, ARGB32 bytes in network order)`.
pub type Pixmap = (i32, i32, Vec<u8>);

/// An item's properties, as read.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Props {
    pub id: String,
    pub title: String,
    pub category: String,
    pub status: String,
    pub icon_name: String,
    pub icon_theme_path: String,
    pub icon_pixmap: Vec<Pixmap>,
    pub overlay_name: String,
    pub overlay_pixmap: Vec<Pixmap>,
    pub attention_name: String,
    pub attention_pixmap: Vec<Pixmap>,
    /// `(title, body)`, markup and all.
    pub tooltip: Option<(String, String)>,
    pub item_is_menu: bool,
    pub menu: Option<String>,
}

fn prop<T: TryFrom<OwnedValue>>(map: &HashMap<String, OwnedValue>, name: &str) -> Option<T> {
    T::try_from(map.get(name)?.try_clone().ok()?).ok()
}

impl Props {
    /// The properties of a `GetAll` reply; missing or mistyped ones read as empty.
    pub fn parse(map: &HashMap<String, OwnedValue>) -> Props {
        let text = |name| prop::<String>(map, name).unwrap_or_default();
        let pixmaps = |name| {
            let mut pixmaps = prop::<Vec<Pixmap>>(map, name).unwrap_or_default();
            pixmaps.truncate(PIXMAPS);
            pixmaps
        };
        let tooltip =
            prop::<(String, Vec<Pixmap>, String, String)>(map, "ToolTip").map(|(_, _, title, body)| (title, body));
        // An object path, as the specification says, or a string from careless items; `/` and
        // libappindicator's `/NO_DBUSMENU` mean none.
        let menu = prop::<OwnedObjectPath>(map, "Menu")
            .map(|path| path.as_str().to_owned())
            .or_else(|| prop::<String>(map, "Menu"))
            .filter(|path| valid_path(path) && path != "/" && path != "/NO_DBUSMENU");
        Props {
            id: text("Id"),
            title: text("Title"),
            category: text("Category"),
            status: text("Status"),
            icon_name: text("IconName"),
            icon_theme_path: text("IconThemePath"),
            icon_pixmap: pixmaps("IconPixmap"),
            overlay_name: text("OverlayIconName"),
            overlay_pixmap: pixmaps("OverlayIconPixmap"),
            attention_name: text("AttentionIconName"),
            attention_pixmap: pixmaps("AttentionIconPixmap"),
            tooltip,
            item_is_menu: prop::<bool>(map, "ItemIsMenu").unwrap_or(false),
            menu,
        }
    }
}

fn category(text: &str) -> TrayCategory {
    match text {
        "Communications" => TrayCategory::Communications,
        "SystemServices" => TrayCategory::SystemServices,
        "Hardware" => TrayCategory::Hardware,
        _ => TrayCategory::ApplicationStatus,
    }
}

fn status(text: &str) -> TrayStatus {
    match text {
        "Passive" => TrayStatus::Passive,
        "NeedsAttention" => TrayStatus::NeedsAttention,
        _ => TrayStatus::Active,
    }
}

/// What the tray publishes of an item, but its id, generation and whether its tooltip is shown.
#[derive(Clone, Debug, PartialEq)]
pub struct View {
    pub title: String,
    pub sni_id: String,
    pub category: TrayCategory,
    pub status: TrayStatus,
    pub icon: IconRef,
    pub overlay: IconRef,
    pub tooltip: Option<Tooltip>,
    pub item_is_menu: bool,
    pub menu: Option<String>,
    pub icon_theme_path: String,
    pub pid: Option<u32>,
}

impl View {
    /// An item that did not answer: its name, no icon, no menu.
    fn unanswered(address: &Address, pid: Option<u32>) -> View {
        View {
            title: clip(address.service.clone(), bounds::STRING),
            sni_id: clip(address.service.clone(), bounds::STRING),
            category: TrayCategory::ApplicationStatus,
            status: TrayStatus::Active,
            icon: IconRef::None,
            overlay: IconRef::None,
            tooltip: None,
            item_is_menu: false,
            menu: None,
            icon_theme_path: String::new(),
            pid,
        }
    }

    fn item(&self, id: ItemId, generation: u32, tooltips: bool) -> TrayItem {
        TrayItem {
            id,
            generation,
            title: self.title.clone(),
            sni_id: self.sni_id.clone(),
            category: self.category,
            status: self.status,
            icon: self.icon.clone(),
            overlay: self.overlay.clone(),
            tooltip: if tooltips { self.tooltip.clone() } else { None },
            item_is_menu: self.item_is_menu,
            has_menu: self.menu.is_some(),
            pid: self.pid,
        }
    }
}

/// Tooltip markup as plain text: tags dropped (`<br>` a line break), the XML entities and
/// character references decoded, white space at the ends trimmed.
pub fn plain_text(markup: &str) -> String {
    let mut out = String::with_capacity(markup.len());
    let mut rest = markup;
    while let Some(at) = rest.find(['<', '&']) {
        out.push_str(&rest[..at]);
        rest = &rest[at..];
        if rest.starts_with('<') {
            let Some(end) = rest.find('>') else {
                rest = "";
                break;
            };
            let tag = rest[1..end].trim().trim_end_matches('/').trim().to_ascii_lowercase();
            if tag == "br" {
                out.push('\n');
            }
            rest = &rest[end + 1..];
            continue;
        }
        let entity = rest[1..]
            .find(';')
            .filter(|end| *end <= 10)
            .map(|end| &rest[1..1 + end]);
        match entity.and_then(decode_entity) {
            Some(c) => {
                out.push(c);
                rest = &rest[entity.map_or(0, str::len) + 2..];
            }
            None => {
                out.push('&');
                rest = &rest[1..];
            }
        }
    }
    out.push_str(rest);
    out.trim().to_owned()
}

fn decode_entity(entity: &str) -> Option<char> {
    match entity {
        "amp" => Some('&'),
        "lt" => Some('<'),
        "gt" => Some('>'),
        "quot" => Some('"'),
        "apos" => Some('\''),
        "nbsp" => Some('\u{a0}'),
        _ => {
            let number = entity.strip_prefix('#')?;
            let code = match number.strip_prefix(['x', 'X']) {
                Some(hex) => u32::from_str_radix(hex, 16).ok()?,
                None => number.parse().ok()?,
            };
            char::from_u32(code).filter(|c| *c != '\0')
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Icons
// ---------------------------------------------------------------------------------------------

/// Among `pixmaps`, the one to draw at `size` px: the smallest at least that large, else the
/// largest. Pixmaps whose bytes do not match their size are skipped.
pub fn pick_pixmap(pixmaps: &[Pixmap], size: u32) -> Option<&Pixmap> {
    let side = |(width, height, _): &Pixmap| (*width).max(*height) as u32;
    let valid = pixmaps.iter().filter(|(width, height, data)| {
        *width > 0
            && *height > 0
            && *width as u32 <= Limits::ICON.side
            && *height as u32 <= Limits::ICON.side
            && data.len() as u64 == u64::from(*width as u32) * u64::from(*height as u32) * 4
    });
    let (large, small): (Vec<&Pixmap>, Vec<&Pixmap>) = valid.partition(|pixmap| side(pixmap) >= size);
    large
        .into_iter()
        .min_by_key(|pixmap| side(pixmap))
        .or_else(|| small.into_iter().max_by_key(|pixmap| side(pixmap)))
}

/// Whether `name` can be an icon's file name in a directory: no path, nothing hidden.
fn icon_file_name(name: &str) -> bool {
    !name.is_empty() && name.len() <= 255 && !name.contains(['/', '\0']) && !name.starts_with('.')
}

/// The extensions an icon file may have, as the helper decodes them.
const ICON_EXTENSIONS: [&str; 3] = ["png", "svg", "svgz"];

/// The icon size a directory of a theme holds (`22x22`, `22x22@2`, `48`, `scalable`).
fn directory_size(component: &str) -> Option<u32> {
    let (size, scale) = match component.split_once('@') {
        Some((size, scale)) => (size, scale.trim_end_matches('x').parse::<u32>().ok()?),
        None => (component, 1),
    };
    let size = match size.split_once('x') {
        Some((width, height)) if width == height => width.parse::<u32>().ok()?,
        Some(_) => return None,
        None => size.parse::<u32>().ok()?,
    };
    size.checked_mul(scale)
}

/// How good a candidate file is for `size`: an exactly or larger sized PNG (the smallest of
/// them) before an SVG before a smaller or unsized PNG (the largest of them).
fn icon_rank(dir: &Path, path: &Path, size: u32) -> (u8, i64) {
    let svg = path
        .extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("svg") || ext.eq_ignore_ascii_case("svgz"));
    if svg {
        return (1, 0);
    }
    let sized = path
        .strip_prefix(dir)
        .ok()
        .and_then(|relative| relative.parent())
        .and_then(|parent| {
            parent
                .components()
                .filter_map(|component| component.as_os_str().to_str())
                .find_map(directory_size)
        });
    match sized {
        Some(side) if side >= size => (2, -i64::from(side)),
        Some(side) => (0, i64::from(side)),
        None => (0, 0),
    }
}

/// Looks up the icon `name` in an item's `IconThemePath` for drawing at `size` px: `dir/name.png`
/// (or `.svg`, `.svgz`, or `name` itself when it has one of those extensions) directly in `dir`
/// or in a theme below it (`dir/hicolor/22x22/apps/name.png`), at most [`FIND_DEPTH`] levels
/// down and [`FIND_ENTRIES`] entries read; directories reached through a symbolic link are not
/// entered. Blocking.
pub fn find_icon(dir: &Path, name: &str, size: u32) -> Option<PathBuf> {
    if !dir.is_absolute() || !icon_file_name(name) {
        return None;
    }
    let exact = Path::new(name)
        .extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ICON_EXTENSIONS.iter().any(|known| ext.eq_ignore_ascii_case(known)));
    let wanted: Vec<String> = if exact {
        vec![name.to_owned()]
    } else {
        ICON_EXTENSIONS.iter().map(|ext| format!("{name}.{ext}")).collect()
    };
    let mut best: Option<((u8, i64), PathBuf)> = None;
    let mut budget = FIND_ENTRIES;
    let mut pending = vec![(dir.to_path_buf(), 0)];
    while let Some((here, depth)) = pending.pop() {
        let Ok(entries) = std::fs::read_dir(&here) else {
            continue;
        };
        for entry in entries.flatten() {
            if budget == 0 {
                break;
            }
            budget -= 1;
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            let path = entry.path();
            if kind.is_dir() {
                if depth < FIND_DEPTH {
                    pending.push((path, depth + 1));
                }
                continue;
            }
            let matches = entry
                .file_name()
                .to_str()
                .is_some_and(|file| wanted.iter().any(|w| w == file));
            if !matches || !path.is_file() {
                continue;
            }
            let rank = icon_rank(dir, &path, size);
            if best.as_ref().is_none_or(|(known, _)| rank > *known) {
                best = Some((rank, path));
            }
        }
    }
    best.map(|(_, path)| path)
}

/// An icon file's bytes: a regular file (opened without blocking, so a FIFO cannot hang the
/// pool) of at most [`Limits::ICON`]'s input.
fn read_icon_file(path: &Path) -> Result<Vec<u8>, DecodeError> {
    let failed = |err: std::io::Error| DecodeError::Failed(format!("{}: {err}", path.display()));
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(path)
        .map_err(failed)?;
    let meta = file.metadata().map_err(failed)?;
    if !meta.is_file() {
        return Err(DecodeError::Unsupported);
    }
    let limit = Limits::ICON.input as u64;
    if meta.len() > limit {
        return Err(DecodeError::TooLarge("input bytes"));
    }
    let mut bytes = Vec::new();
    file.take(limit + 1).read_to_end(&mut bytes).map_err(failed)?;
    Ok(bytes)
}

/// Decodes the icon file at `path` for `usage` at `size` px. Blocking.
fn decode_file(path: &Path, usage: ImageUse, size: u32) -> Result<Pixels, DecodeError> {
    let bytes = read_icon_file(path)?;
    images::decode_for(Input::Encoded(&bytes), usage, Fit::square(size), &Limits::ICON)
}

/// Where an icon comes from, to tell whether it changed.
#[derive(Clone, Debug, PartialEq)]
struct IconSource {
    name: String,
    theme_path: String,
    pixmaps: Vec<Pixmap>,
    size: u32,
}

/// An icon of an item and the source it was made from: the same source is not decoded again.
#[derive(Default)]
struct IconSlot {
    source: Option<IconSource>,
    icon: Option<IconRef>,
}

impl IconSlot {
    async fn resolve(&mut self, images: &crate::images::Images, source: IconSource, usage: ImageUse) -> IconRef {
        if let (Some(known), Some(icon)) = (&self.source, &self.icon)
            && *known == source
        {
            return icon.clone();
        }
        let icon = icon(images, &source, usage).await;
        self.source = Some(source);
        self.icon = Some(icon.clone());
        icon
    }
}

/// The icon to draw for `source` (the module's rules), decoded here when it is not a theme name.
async fn icon(images: &crate::images::Images, source: &IconSource, usage: ImageUse) -> IconRef {
    let size = source.size;
    let name = source.name.as_str();
    if name.starts_with('/') {
        let path = PathBuf::from(name);
        if let Some(icon) = file_icon(images, path, usage, size).await {
            return icon;
        }
    } else if icon_file_name(name) && name.len() <= bounds::STRING {
        if !source.theme_path.is_empty() {
            let dir = PathBuf::from(&source.theme_path);
            let name = name.to_owned();
            let found = images
                .run(move || Ok(find_icon(&dir, &name, size)))
                .await
                .ok()
                .flatten();
            if let Some(path) = found
                && let Some(icon) = file_icon(images, path, usage, size).await
            {
                return icon;
            }
        }
        return IconRef::Name(name.to_owned());
    }
    let Some((width, height, argb)) = pick_pixmap(&source.pixmaps, size) else {
        return IconRef::None;
    };
    let (width, height, argb) = (*width, *height, Arc::new(argb.clone()));
    let fit = Fit::Contain {
        width: size,
        height: size,
    };
    let decode = {
        let argb = argb.clone();
        move || {
            images::decode_for(
                Input::SniPixmap {
                    width,
                    height,
                    argb: &argb,
                },
                usage,
                fit,
                &Limits::ICON,
            )
        }
    };
    let origin: Origin = Arc::new(decode.clone());
    match images.run(decode).await {
        Ok(pixels) => match images.send(usage, pixels, Some(origin)).await {
            Ok(id) => IconRef::Image(id),
            Err(err) => {
                tracing::debug!("a tray pixmap cannot be sent: {err}");
                IconRef::None
            }
        },
        Err(err) => {
            tracing::debug!("a tray pixmap cannot be decoded: {err}");
            IconRef::None
        }
    }
}

/// The icon file at `path`, decoded and sent; `None` when it cannot be.
async fn file_icon(images: &crate::images::Images, path: PathBuf, usage: ImageUse, size: u32) -> Option<IconRef> {
    let decode = move || decode_file(&path, usage, size);
    let origin: Origin = Arc::new(decode.clone());
    match images.run(decode).await {
        Ok(pixels) => images.send(usage, pixels, Some(origin)).await.ok().map(IconRef::Image),
        Err(err) => {
            tracing::debug!("a tray icon file cannot be decoded: {err}");
            None
        }
    }
}

/// The size icons of `usage` are decoded at.
fn icon_size(cx: &ServiceCx, usage: ImageUse) -> u32 {
    let sizes = *cx.sizes.borrow();
    let size = match usage {
        ImageUse::MenuIcon => sizes.menu_icon,
        _ => sizes.tray,
    };
    if size == 0 { DEFAULT_ICON_SIZE } else { size }
}

/// Fills in the icons of a menu's entries: `icon-data` and names found in the item's
/// `IconThemePath` (or absolute paths) decoded here, other names left to Skarn's theme; at most
/// [`MENU_ICONS`] decodes.
async fn menu_icons(cx: &ServiceCx, root: &mut Node, theme_path: &str) {
    let size = icon_size(cx, ImageUse::MenuIcon);
    let mut jobs: Vec<(i32, Option<Vec<u8>>, String)> = Vec::new();
    root.for_each_mut(&mut |node| {
        if node.icon_data.is_some() || !node.icon_name.is_empty() {
            jobs.push((node.id, node.icon_data.take(), node.icon_name.clone()));
        }
    });
    let mut resolved: HashMap<i32, IconRef> = HashMap::new();
    let mut by_name: HashMap<String, IconRef> = HashMap::new();
    let mut decodes = 0;
    for (id, data, name) in jobs {
        let icon = if let Some(data) = data.filter(|_| decodes < MENU_ICONS) {
            decodes += 1;
            let data = Arc::new(data);
            let decode = move || {
                images::decode_for(
                    Input::Encoded(&data),
                    ImageUse::MenuIcon,
                    Fit::square(size),
                    &Limits::ICON,
                )
            };
            let origin: Origin = Arc::new(decode.clone());
            match cx.images.run(decode).await {
                Ok(pixels) => cx
                    .images
                    .send(ImageUse::MenuIcon, pixels, Some(origin))
                    .await
                    .map_or(IconRef::None, IconRef::Image),
                Err(_) => IconRef::None,
            }
        } else if let Some(icon) = by_name.get(&name) {
            icon.clone()
        } else if decodes < MENU_ICONS {
            let source = IconSource {
                name: name.clone(),
                theme_path: theme_path.to_owned(),
                pixmaps: Vec::new(),
                size,
            };
            if name.starts_with('/') || !theme_path.is_empty() {
                decodes += 1;
            }
            let icon = icon(&cx.images, &source, ImageUse::MenuIcon).await;
            by_name.insert(name, icon.clone());
            icon
        } else {
            IconRef::None
        };
        resolved.insert(id, icon);
    }
    root.for_each_mut(&mut |node| {
        if let Some(icon) = resolved.remove(&node.id) {
            node.icon = icon;
        }
    });
}

// ---------------------------------------------------------------------------------------------
// Following an item
// ---------------------------------------------------------------------------------------------

/// `call` within `patience`, its error as text.
async fn patiently<T>(patience: Duration, call: impl Future<Output = zbus::Result<T>>) -> Result<T, String> {
    match tokio::time::timeout(patience, call).await {
        Ok(Ok(value)) => Ok(value),
        Ok(Err(err)) => Err(err.to_string()),
        Err(_) => Err(format!("no answer within {patience:?}")),
    }
}

/// The item at `address`. Nothing is read or followed until asked.
async fn item_proxy(bus: &zbus::Connection, address: &Address) -> zbus::Result<zbus::Proxy<'static>> {
    zbus::proxy::Builder::new(bus)
        .destination(address.service.clone())?
        .path(address.path.clone())?
        .interface(ITEM_INTERFACE)?
        .cache_properties(CacheProperties::No)
        .build()
        .await
}

/// Every property of the item at `address`, within [`READ_PATIENCE`].
async fn read_props(bus: &zbus::Connection, address: &Address) -> Result<Props, String> {
    let read = async {
        let properties = zbus::fdo::PropertiesProxy::builder(bus)
            .destination(address.service.clone())?
            .path(address.path.clone())?
            .cache_properties(CacheProperties::No)
            .build()
            .await?;
        let interface = zbus::names::InterfaceName::from_static_str_unchecked(ITEM_INTERFACE);
        Ok(properties.get_all(interface).await?)
    };
    patiently(READ_PATIENCE, read).await.map(|map| Props::parse(&map))
}

/// The process serving `service`, as the bus daemon knows it.
async fn pid(bus: &zbus::Connection, service: &str) -> Option<u32> {
    let name = zbus::names::BusName::try_from(service.to_owned()).ok()?;
    let dbus = zbus::fdo::DBusProxy::new(bus).await.ok()?;
    patiently(READ_PATIENCE, async {
        Ok(dbus.get_connection_unix_process_id(name).await?)
    })
    .await
    .ok()
}

/// What the item shows, its icons decoded.
async fn view(cx: &ServiceCx, props: &Props, pid: Option<u32>, icons: &mut [IconSlot; 2]) -> View {
    let status = status(&props.status);
    let attention = status == TrayStatus::NeedsAttention
        && (!props.attention_name.is_empty() || !props.attention_pixmap.is_empty());
    let (name, pixmaps) = if attention {
        (&props.attention_name, &props.attention_pixmap)
    } else {
        (&props.icon_name, &props.icon_pixmap)
    };
    let size = icon_size(cx, ImageUse::TrayIcon);
    let [main, overlay] = icons;
    let icon = main
        .resolve(
            &cx.images,
            IconSource {
                name: name.clone(),
                theme_path: props.icon_theme_path.clone(),
                pixmaps: pixmaps.clone(),
                size,
            },
            ImageUse::TrayIcon,
        )
        .await;
    let overlay = if props.overlay_name.is_empty() && props.overlay_pixmap.is_empty() {
        IconRef::None
    } else {
        overlay
            .resolve(
                &cx.images,
                IconSource {
                    name: props.overlay_name.clone(),
                    theme_path: props.icon_theme_path.clone(),
                    pixmaps: props.overlay_pixmap.clone(),
                    size,
                },
                ImageUse::TrayIcon,
            )
            .await
    };
    let tooltip = props.tooltip.as_ref().and_then(|(title, body)| {
        let (title, body) = (plain_text(title), plain_text(body));
        (!title.is_empty() || !body.is_empty()).then(|| Tooltip {
            title: clip(title, bounds::STRING),
            body: clip(body, bounds::STRING),
        })
    });
    View {
        title: clip(props.title.clone(), bounds::STRING),
        sni_id: clip(props.id.clone(), bounds::STRING),
        category: category(&props.category),
        status,
        icon,
        overlay,
        tooltip,
        item_is_menu: props.item_is_menu,
        menu: props.menu.clone(),
        icon_theme_path: props.icon_theme_path.clone(),
        pid,
    }
}

/// Follows one item for as long as it is listed: reads it, then again after its signals (a burst
/// read once) or a change of the icon sizes.
async fn follow_item(
    cx: ServiceCx,
    bus: zbus::Connection,
    address: Address,
    id: ItemId,
    generation: u32,
    tx: mpsc::UnboundedSender<Internal>,
) {
    // Subscribed before the first reading, so no change after it is missed.
    let mut signals = match item_proxy(&bus, &address).await {
        Ok(proxy) => proxy.receive_all_signals().await.ok(),
        Err(_) => None,
    };
    let pid = pid(&bus, &address.service).await;
    let mut icons: [IconSlot; 2] = Default::default();
    let mut sizes = cx.sizes.clone();
    sizes.mark_unchanged();
    loop {
        let view = match read_props(&bus, &address).await {
            Ok(props) => view(&cx, &props, pid, &mut icons).await,
            Err(err) => {
                tracing::debug!("the tray item {} does not answer: {err}", address.entry());
                View::unanswered(&address, pid)
            }
        };
        if tx
            .send(Internal::Read {
                id,
                generation,
                view: Box::new(view),
            })
            .is_err()
        {
            return;
        }
        let signalled = async {
            match signals.as_mut() {
                Some(stream) => stream.next().await.is_some(),
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            more = signalled => {
                if !more {
                    signals = None;
                }
            }
            changed = sizes.changed() => {
                if changed.is_err() {
                    return;
                }
            }
        }
        tokio::time::sleep(SETTLE).await;
        if let Some(stream) = signals.as_mut() {
            while let Some(Some(_)) = stream.next().now_or_never() {}
        }
    }
}

// ---------------------------------------------------------------------------------------------
// The service
// ---------------------------------------------------------------------------------------------

/// A task that ends with its owner.
struct Task(tokio::task::JoinHandle<()>);

impl Task {
    fn spawn(future: impl Future<Output = ()> + Send + 'static) -> Task {
        Task(tokio::spawn(future))
    }
}

impl Drop for Task {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// What the tray's tasks tell its loop.
enum Internal {
    /// The watcher's items, all of them.
    Listed(Registered),
    /// A name left the bus.
    Vanished(String),
    /// The watcher's name changed hands (it may have been freed).
    WatcherMoved,
    /// An item was read.
    Read {
        id: ItemId,
        generation: u32,
        view: Box<View>,
    },
    /// A menu, or a submenu of it, was read.
    Menu {
        id: ItemId,
        generation: u32,
        session: u64,
        fetch: Fetch,
        result: Result<(u32, Node), String>,
    },
    /// An open menu changed in the application.
    MenuDirty { id: ItemId, session: u64 },
}

/// Why a menu was read.
enum Fetch {
    /// `MenuOpen`: the answer, and the menu's signals, followed from before it was read.
    Open(Responder, Option<Box<SignalStream<'static>>>),
    /// `MenuEvent { Opened }` of a submenu: its entries.
    Submenu(i32, Responder),
    /// The application changed it.
    Refresh,
}

/// An open menu.
struct OpenMenu {
    session: u64,
    root: Node,
    revision: u32,
    /// The submenus read since it opened, read again with it.
    opened: Vec<i32>,
    _listener: Task,
    fetching: bool,
    dirty: bool,
    last: Instant,
}

struct Item {
    id: ItemId,
    generation: u32,
    address: Address,
    registrations: u32,
    view: Option<View>,
    _task: Task,
    /// The latest `MenuOpen`'s session, and the menu once it is read.
    menu_session: u64,
    menu: Option<OpenMenu>,
}

/// Who serves the watcher.
enum Mode {
    /// This helper: the watcher, and the task passing its list on.
    Own {
        watcher: InterfaceRef<Watcher>,
        _forward: Task,
    },
    /// Another program: followed by the task.
    Foreign { _follow: Task },
    /// Nobody usable (the claim failed).
    None,
}

/// How [`serve`] ended.
enum Outcome {
    /// The tray was switched off.
    Disabled,
    /// The helper is ending.
    Ended,
}

async fn run(cx: ServiceCx) {
    let mut config = cx.config.clone();
    loop {
        let enabled = config.borrow_and_update().tray;
        match (enabled, cx.buses.session.clone()) {
            (true, Some(bus)) => match serve(&cx, &bus, &mut config).await {
                Outcome::Ended => return,
                // Switched off: said so by the next turn.
                Outcome::Disabled => continue,
            },
            (true, None) => {
                cx.status(ServiceState::Unavailable {
                    reason: Unavailable::NoSessionBus,
                    detail: String::new(),
                });
                cx.publish.snapshot(Domain::Tray, []);
            }
            (false, _) => {
                cx.status(ServiceState::Disabled);
                cx.publish.status(Service::TrayWatcher, ServiceState::Disabled);
                cx.publish.snapshot(Domain::Tray, []);
            }
        }
        if !idle(&cx, &mut config, enabled).await {
            return;
        }
    }
}

/// Answers requests `Unavailable` until `[panel.tray] enable` changes from `was`; `false` once
/// the helper is ending.
async fn idle(cx: &ServiceCx, config: &mut watch::Receiver<Arc<PanelHelperConfig>>, was: bool) -> bool {
    loop {
        tokio::select! {
            changed = config.changed() => {
                if changed.is_err() {
                    return false;
                }
                if config.borrow().tray != was {
                    return true;
                }
            }
            request = cx.next_request() => match request {
                Some(request) => request.reply.send(Err(Failure::Unavailable(Service::Tray))),
                None => return false,
            },
        }
    }
}

/// Serves the tray on `bus` until it is switched off or the helper ends.
async fn serve(
    cx: &ServiceCx,
    bus: &zbus::Connection,
    config: &mut watch::Receiver<Arc<PanelHelperConfig>>,
) -> Outcome {
    let (tx, mut rx) = mpsc::unbounded_channel();
    // Followed from before the claim, so a watcher that goes away right after is noticed.
    let owners = match zbus::fdo::DBusProxy::new(bus).await {
        Ok(dbus) => dbus.receive_name_owner_changed().await.ok(),
        Err(_) => None,
    };
    let _owners = owners.map(|owners| Task::spawn(follow_owners(owners, tx.clone())));
    let host = host_name();
    match bus
        .request_name_with_flags(host.as_str(), RequestNameFlags::DoNotQueue.into())
        .await
    {
        Ok(RequestNameReply::PrimaryOwner | RequestNameReply::AlreadyOwner) => {}
        other => tracing::warn!("cannot own {host}: {other:?}"),
    }
    let mut tray = Tray {
        cx: cx.clone(),
        bus: bus.clone(),
        tx,
        host,
        mode: Mode::None,
        items: Vec::new(),
        registered: Vec::new(),
    };
    cx.publish.snapshot(Domain::Tray, []);
    tray.claim().await;
    let mut watch = cx.watch.clone();
    watch.mark_unchanged();
    let mut tooltips = watch.borrow().contains(WatchSet::TRAY_TOOLTIPS);
    let outcome = loop {
        tokio::select! {
            changed = config.changed() => {
                if changed.is_err() {
                    break Outcome::Ended;
                }
                if !config.borrow().tray {
                    break Outcome::Disabled;
                }
            }
            changed = watch.changed() => {
                if changed.is_err() {
                    break Outcome::Ended;
                }
                let now = watch.borrow().contains(WatchSet::TRAY_TOOLTIPS);
                if now != tooltips {
                    tooltips = now;
                    tray.republish();
                }
            }
            request = cx.next_request() => match request {
                Some(request) => tray.request(request),
                None => break Outcome::Ended,
            },
            Some(internal) = rx.recv() => tray.handle(internal).await,
        }
    };
    if let Outcome::Disabled = outcome {
        tray.stop().await;
    }
    outcome
}

/// Passes on every name that leaves the bus, and every change of the watcher's owner.
async fn follow_owners(mut owners: zbus::fdo::NameOwnerChangedStream, tx: mpsc::UnboundedSender<Internal>) {
    while let Some(change) = owners.next().await {
        let Ok(args) = change.args() else {
            continue;
        };
        let name = args.name().to_string();
        let freed = args.new_owner().is_none();
        if name == WATCHER && tx.send(Internal::WatcherMoved).is_err() {
            return;
        }
        if freed && tx.send(Internal::Vanished(name)).is_err() {
            return;
        }
    }
}

/// Follows another program's watcher: registers the host with it, reads its items and follows its
/// signals, passing the whole list on at each change.
async fn follow_watcher(bus: zbus::Connection, host: String, tx: mpsc::UnboundedSender<Internal>) {
    let proxy = zbus::proxy::Builder::<zbus::Proxy<'static>>::new(&bus)
        .destination(WATCHER)
        .and_then(|builder| builder.path(WATCHER_PATH))
        .and_then(|builder| builder.interface(WATCHER))
        .map(|builder| builder.cache_properties(CacheProperties::No));
    let proxy = match proxy {
        Ok(builder) => builder.build().await,
        Err(err) => Err(err),
    };
    let Ok(proxy) = proxy else {
        tracing::warn!("cannot follow the other program's tray watcher");
        return;
    };
    // One stream for both signals: read from a stream each, an item that went and came back at
    // once (an application making its icon anew) could be seen to come and then to go, and was
    // gone from the tray while it was registered.
    let Ok(mut signals) = proxy.receive_all_signals().await else {
        return;
    };
    if let Err(err) = patiently(
        READ_PATIENCE,
        proxy.call::<_, _, ()>("RegisterStatusNotifierHost", &(host.as_str(),)),
    )
    .await
    {
        tracing::warn!("the other tray watcher refused the host: {err}");
    }
    let listed: Vec<String> = patiently(
        READ_PATIENCE,
        proxy.get_property::<Vec<String>>("RegisteredStatusNotifierItems"),
    )
    .await
    .unwrap_or_default();
    let mut items: Registered = Vec::new();
    for entry in listed.into_iter().take(WATCHER_ITEMS) {
        if !items.iter().any(|(known, _)| *known == entry) {
            items.push((entry, 1));
        }
    }
    if tx.send(Internal::Listed(items.clone())).is_err() {
        return;
    }
    while let Some(message) = signals.next().await {
        let header = message.header();
        let Some(member) = header.member().map(|member| member.as_str().to_owned()) else {
            continue;
        };
        let Ok(entry) = message.body().deserialize::<String>() else {
            continue;
        };
        let changed = match member.as_str() {
            "StatusNotifierItemRegistered" => match items.iter().position(|(known, _)| *known == entry) {
                Some(index) => {
                    items[index].1 = items[index].1.wrapping_add(1);
                    true
                }
                None if items.len() < WATCHER_ITEMS => {
                    items.push((entry, 1));
                    true
                }
                None => false,
            },
            "StatusNotifierItemUnregistered" => {
                let before = items.len();
                items.retain(|(known, _)| *known != entry);
                items.len() != before
            }
            _ => false,
        };
        if changed && tx.send(Internal::Listed(items.clone())).is_err() {
            return;
        }
    }
}

/// Passes on the watcher's list whenever it changes.
async fn forward_watcher(mut items: watch::Receiver<Registered>, tx: mpsc::UnboundedSender<Internal>) {
    loop {
        let listed = items.borrow_and_update().clone();
        if tx.send(Internal::Listed(listed)).is_err() || items.changed().await.is_err() {
            return;
        }
    }
}

/// Follows an open menu's changes in the application.
async fn follow_menu(
    mut signals: SignalStream<'static>,
    id: ItemId,
    session: u64,
    tx: mpsc::UnboundedSender<Internal>,
) {
    while let Some(message) = signals.next().await {
        let member = message.header().member().map(|member| member.to_string());
        if matches!(member.as_deref(), Some("LayoutUpdated" | "ItemsPropertiesUpdated"))
            && tx.send(Internal::MenuDirty { id, session }).is_err()
        {
            return;
        }
    }
}

/// A failure of a call to an application, for Skarn.
fn failed(err: impl std::fmt::Display) -> Failure {
    Failure::Failed(clip(err.to_string(), bounds::STRING))
}

/// Passes Skarn's activation token to the item (KDE's extension; an item without it is fine).
async fn provide_token(item: &zbus::Proxy<'_>, token: &str) {
    if token.is_empty() {
        return;
    }
    if let Err(err) = patiently(
        CALL_PATIENCE,
        item.call::<_, _, ()>("ProvideXdgActivationToken", &(token,)),
    )
    .await
    {
        tracing::debug!("{} takes no activation token: {err}", item.destination());
    }
}

struct Tray {
    cx: ServiceCx,
    bus: zbus::Connection,
    tx: mpsc::UnboundedSender<Internal>,
    host: String,
    mode: Mode,
    /// In the order they were listed; at most [`bounds::TRAY_ITEMS`].
    items: Vec<Item>,
    /// The watcher's whole list, as last heard.
    registered: Registered,
}

impl Tray {
    /// Claims the watcher's name (it may be the helper's already) and serves or follows the
    /// watcher accordingly.
    async fn claim(&mut self) {
        let watcher = match serve_watcher(&self.bus).await {
            Ok(watcher) => Some(watcher),
            Err(err) => {
                tracing::warn!("cannot serve the tray watcher: {err}");
                None
            }
        };
        let claim = match watcher {
            Some(_) => tokio::time::timeout(super::BUS_PATIENCE, super::claim(&self.bus, WATCHER))
                .await
                .unwrap_or_else(|_| NameClaim::Unavailable {
                    reason: Unavailable::Failed,
                    detail: format!(
                        "the bus did not answer the claim of {WATCHER} within {:?}",
                        super::BUS_PATIENCE
                    ),
                }),
            None => NameClaim::Unavailable {
                reason: Unavailable::Failed,
                detail: "cannot serve the watcher".into(),
            },
        };
        tracing::info!("{WATCHER}: {claim:?}");
        self.cx.publish.status(Service::TrayWatcher, claim.state());
        // A new watcher counts registrations afresh: the items it lists at first are not new ones.
        for item in &mut self.items {
            item.registrations = 1;
        }
        match (claim, watcher) {
            (NameClaim::Owned, Some(watcher)) => {
                let items = {
                    let served = watcher.get().await;
                    served.add_host(self.host.clone());
                    // Items followed on another watcher until now are alive: they are kept, and
                    // counted again when they register anew with this one.
                    for item in &self.items {
                        served.add_item(item.address.entry());
                    }
                    served.items.subscribe()
                };
                let forward = Task::spawn(forward_watcher(items, self.tx.clone()));
                self.mode = Mode::Own {
                    watcher,
                    _forward: forward,
                };
                self.cx.status(ServiceState::Ready);
            }
            (NameClaim::Taken { .. }, _) => {
                unserve_watcher(&self.bus).await;
                self.mode = Mode::Foreign {
                    _follow: Task::spawn(follow_watcher(self.bus.clone(), self.host.clone(), self.tx.clone())),
                };
                self.cx.status(ServiceState::Ready);
            }
            (claim, _) => {
                unserve_watcher(&self.bus).await;
                self.mode = Mode::None;
                self.cx.status(claim.state());
            }
        }
    }

    /// Switched off: nothing served, nothing followed, the names given back.
    async fn stop(&mut self) {
        self.items.clear();
        self.registered.clear();
        self.mode = Mode::None;
        unserve_watcher(&self.bus).await;
        let _ = self.bus.release_name(WATCHER).await;
        let _ = self.bus.release_name(self.host.as_str()).await;
    }

    fn tooltips(&self) -> bool {
        self.cx.watch.borrow().contains(WatchSet::TRAY_TOOLTIPS)
    }

    /// Every item again (the tooltips were switched on or off).
    fn republish(&self) {
        let tooltips = self.tooltips();
        for item in &self.items {
            if let Some(view) = &item.view {
                self.cx
                    .publish
                    .upsert(Object::TrayItem(view.item(item.id, item.generation, tooltips)));
            }
        }
    }

    fn find(&self, id: ItemId, generation: u32) -> Option<&Item> {
        self.items
            .iter()
            .find(|item| item.id == id && item.generation == generation)
    }

    fn find_mut(&mut self, id: ItemId, generation: u32) -> Option<&mut Item> {
        self.items
            .iter_mut()
            .find(|item| item.id == id && item.generation == generation)
    }

    fn follow(&self, address: &Address, id: ItemId, generation: u32) -> Task {
        Task::spawn(follow_item(
            self.cx.clone(),
            self.bus.clone(),
            address.clone(),
            id,
            generation,
            self.tx.clone(),
        ))
    }

    /// Brings the items in line with the watcher's list: the first [`bounds::TRAY_ITEMS`] of it,
    /// new ones read, gone ones removed, and those that registered again read afresh with a new
    /// generation.
    fn sync(&mut self) {
        let mut wanted: Vec<(Address, u32)> = Vec::new();
        for (entry, count) in &self.registered {
            let Some(address) = Address::parse(entry) else {
                continue;
            };
            match wanted.iter_mut().find(|(known, _)| *known == address) {
                Some((_, known)) => *known = (*known).max(*count),
                None => wanted.push((address, *count)),
            }
        }
        if wanted.len() > bounds::TRAY_ITEMS {
            tracing::warn!(
                "{} tray items; only the first {} are shown",
                wanted.len(),
                bounds::TRAY_ITEMS
            );
            wanted.truncate(bounds::TRAY_ITEMS);
        }
        let publish = self.cx.publish.clone();
        self.items.retain(|item| {
            let listed = wanted.iter().any(|(address, _)| *address == item.address);
            if !listed {
                publish.remove(ObjectRef::TrayItem(item.id));
            }
            listed
        });
        for (address, count) in wanted {
            if let Some(index) = self.items.iter().position(|item| item.address == address) {
                if count > self.items[index].registrations {
                    let id = self.items[index].id;
                    let generation = self.items[index].generation.wrapping_add(1);
                    let task = self.follow(&address, id, generation);
                    let item = &mut self.items[index];
                    item.registrations = count;
                    item.generation = generation;
                    // Published again under its new generation, even if nothing else changed.
                    item.view = None;
                    item._task = task;
                    item.menu = None;
                    item.menu_session = 0;
                }
                continue;
            }
            let id = ItemId(NEXT_ITEM.fetch_add(1, Ordering::Relaxed));
            let task = self.follow(&address, id, 1);
            self.items.push(Item {
                id,
                generation: 1,
                address,
                registrations: count,
                view: None,
                _task: task,
                menu_session: 0,
                menu: None,
            });
        }
    }

    async fn handle(&mut self, internal: Internal) {
        match internal {
            Internal::Listed(registered) => {
                self.registered = registered;
                self.sync();
            }
            Internal::Vanished(name) => {
                if let Mode::Own { watcher, .. } = &self.mode {
                    watcher_forget(watcher, &name).await;
                }
                // Whatever the watcher does, an item whose name left the bus is gone now.
                self.registered
                    .retain(|(entry, _)| Address::parse(entry).is_none_or(|address| address.service != name));
                self.sync();
            }
            Internal::WatcherMoved => {
                // The helper's own claim changes the owner too; any other change (freed, or
                // another program's now) is met by claiming: owned, or followed.
                if !matches!(self.mode, Mode::Own { .. }) {
                    self.claim().await;
                }
            }
            Internal::Read { id, generation, view } => {
                let tooltips = self.tooltips();
                let publish = self.cx.publish.clone();
                let view = *view;
                if let Some(item) = self.find_mut(id, generation) {
                    if item.view.as_ref() != Some(&view) {
                        publish.upsert(Object::TrayItem(view.item(id, generation, tooltips)));
                    }
                    if view.menu.is_none() {
                        item.menu = None;
                    }
                    item.view = Some(view);
                }
            }
            Internal::Menu {
                id,
                generation,
                session,
                fetch,
                result,
            } => self.menu_read(id, generation, session, fetch, result),
            Internal::MenuDirty { id, session } => {
                let open = self
                    .items
                    .iter()
                    .position(|item| item.id == id && item.menu.as_ref().is_some_and(|menu| menu.session == session));
                if let Some(index) = open {
                    self.refresh_menu(index);
                }
            }
        }
    }

    fn menu_read(
        &mut self,
        id: ItemId,
        generation: u32,
        session: u64,
        fetch: Fetch,
        result: Result<(u32, Node), String>,
    ) {
        let tx = self.tx.clone();
        let publish = self.cx.publish.clone();
        let Some(index) = self
            .items
            .iter()
            .position(|item| item.id == id && item.generation == generation)
        else {
            if let Fetch::Open(reply, _) | Fetch::Submenu(_, reply) = fetch {
                reply.send(Err(Failure::Gone));
            }
            return;
        };
        let item = &mut self.items[index];
        match fetch {
            Fetch::Open(reply, signals) => match result {
                // Closed, or opened again, meanwhile.
                _ if item.menu_session != session => reply.send(Err(Failure::Gone)),
                Err(err) => reply.send(Err(failed(err))),
                Ok((revision, root)) => {
                    let tree = root.to_tree(revision);
                    let listener = match signals {
                        Some(signals) => Task::spawn(follow_menu(*signals, id, session, tx)),
                        None => Task::spawn(async {}),
                    };
                    item.menu = Some(OpenMenu {
                        session,
                        root,
                        revision,
                        opened: Vec::new(),
                        _listener: listener,
                        fetching: false,
                        dirty: false,
                        last: Instant::now(),
                    });
                    reply.send(Ok(Answer::Menu(tree)));
                }
            },
            Fetch::Submenu(node, reply) => {
                let Some(menu) = item.menu.as_mut().filter(|menu| menu.session == session) else {
                    reply.send(Err(Failure::Gone));
                    return;
                };
                match result {
                    Err(err) => reply.send(Err(failed(err))),
                    Ok((revision, sub)) => {
                        if menu.root.graft(node, sub.children) && !menu.opened.contains(&node) {
                            menu.opened.push(node);
                        }
                        menu.revision = revision;
                        publish.event(Event::MenuChanged {
                            item: id,
                            generation,
                            tree: menu.root.to_tree(revision),
                        });
                        reply.send(Ok(Answer::Ok));
                    }
                }
            }
            Fetch::Refresh => {
                let Some(menu) = item.menu.as_mut().filter(|menu| menu.session == session) else {
                    return;
                };
                menu.fetching = false;
                menu.last = Instant::now();
                match result {
                    Ok((revision, root)) => {
                        menu.root = root;
                        menu.revision = revision;
                        publish.event(Event::MenuChanged {
                            item: id,
                            generation,
                            tree: menu.root.to_tree(revision),
                        });
                    }
                    Err(err) => tracing::debug!("cannot read a changed tray menu again: {err}"),
                }
                if menu.dirty {
                    self.refresh_menu(index);
                }
            }
        }
    }

    /// Reads the open menu of the item at `index` again, with the submenus read since it opened,
    /// at most every [`MENU_INTERVAL`]; a change during a reading is read after it.
    fn refresh_menu(&mut self, index: usize) {
        let (cx, bus, tx) = (self.cx.clone(), self.bus.clone(), self.tx.clone());
        let item = &mut self.items[index];
        let (id, generation) = (item.id, item.generation);
        let service = item.address.service.clone();
        let (Some(menu), Some(view)) = (item.menu.as_mut(), item.view.as_ref()) else {
            return;
        };
        let Some(path) = view.menu.clone() else {
            return;
        };
        if menu.fetching {
            menu.dirty = true;
            return;
        }
        menu.fetching = true;
        menu.dirty = false;
        let wait = MENU_INTERVAL.saturating_sub(menu.last.elapsed());
        let (session, opened, theme) = (menu.session, menu.opened.clone(), view.icon_theme_path.clone());
        tokio::spawn(async move {
            tokio::time::sleep(wait).await;
            let result = async {
                let proxy = dbusmenu::proxy(&bus, &service, &path)
                    .await
                    .map_err(|err| err.to_string())?;
                let (revision, mut root) = dbusmenu::layout(&proxy, 0, dbusmenu::ROOT_DEPTH).await?;
                for node in opened {
                    if let Ok((_, sub)) = dbusmenu::layout(&proxy, node, 1).await {
                        root.graft(node, sub.children);
                    }
                }
                menu_icons(&cx, &mut root, &theme).await;
                Ok((revision, root))
            }
            .await;
            let _ = tx.send(Internal::Menu {
                id,
                generation,
                session,
                fetch: Fetch::Refresh,
                result,
            });
        });
    }

    fn request(&mut self, request: Request) {
        let Request { body, reply } = request;
        match body {
            Req::TrayActivate {
                item,
                generation,
                kind,
                x,
                y,
                token,
            } => {
                let Some(found) = self.find(item, generation) else {
                    return reply.send(Err(Failure::Gone));
                };
                let (bus, address) = (self.bus.clone(), found.address.clone());
                tokio::spawn(async move {
                    let result = async {
                        let proxy = item_proxy(&bus, &address).await.map_err(failed)?;
                        provide_token(&proxy, &token).await;
                        let method = match kind {
                            ActivateKind::Primary => "Activate",
                            ActivateKind::Secondary => "SecondaryActivate",
                            ActivateKind::ContextMenu => "ContextMenu",
                        };
                        patiently(CALL_PATIENCE, proxy.call::<_, _, ()>(method, &(x, y)))
                            .await
                            .map_err(failed)?;
                        Ok(Answer::Ok)
                    }
                    .await;
                    reply.send(result);
                });
            }
            Req::TrayScroll {
                item,
                generation,
                delta,
                horizontal,
            } => {
                let Some(found) = self.find(item, generation) else {
                    return reply.send(Err(Failure::Gone));
                };
                let (bus, address) = (self.bus.clone(), found.address.clone());
                let orientation = if horizontal { "horizontal" } else { "vertical" };
                tokio::spawn(async move {
                    let result = async {
                        let proxy = item_proxy(&bus, &address).await.map_err(failed)?;
                        patiently(CALL_PATIENCE, proxy.call::<_, _, ()>("Scroll", &(delta, orientation)))
                            .await
                            .map_err(failed)?;
                        Ok(Answer::Ok)
                    }
                    .await;
                    reply.send(result);
                });
            }
            Req::MenuOpen { item, generation } => {
                let (cx, bus, tx) = (self.cx.clone(), self.bus.clone(), self.tx.clone());
                let Some(found) = self.find_mut(item, generation) else {
                    return reply.send(Err(Failure::Gone));
                };
                let Some((path, theme)) = menu_of(found) else {
                    return reply.send(Err(Failure::Invalid("the tray item has no menu".into())));
                };
                let session = NEXT_MENU.fetch_add(1, Ordering::Relaxed);
                found.menu_session = session;
                found.menu = None;
                let service = found.address.service.clone();
                tokio::spawn(async move {
                    let (result, signals) = match dbusmenu::proxy(&bus, &service, &path).await {
                        Ok(menu) => {
                            // Followed from before the reading, so no change after it is missed.
                            let signals = menu.receive_all_signals().await.ok().map(Box::new);
                            dbusmenu::about_to_show(&menu, 0).await;
                            let mut result = dbusmenu::layout(&menu, 0, dbusmenu::ROOT_DEPTH).await;
                            if let Ok((_, root)) = &mut result {
                                menu_icons(&cx, root, &theme).await;
                            }
                            (result, signals)
                        }
                        Err(err) => (Err(err.to_string()), None),
                    };
                    let _ = tx.send(Internal::Menu {
                        id: item,
                        generation,
                        session,
                        fetch: Fetch::Open(reply, signals),
                        result,
                    });
                });
            }
            Req::MenuEvent {
                item,
                generation,
                node,
                event,
                token,
            } => {
                let (cx, bus, tx) = (self.cx.clone(), self.bus.clone(), self.tx.clone());
                let Some(found) = self.find_mut(item, generation) else {
                    return reply.send(Err(Failure::Gone));
                };
                let Some((path, theme)) = menu_of(found) else {
                    return reply.send(Err(Failure::Invalid("the tray item has no menu".into())));
                };
                let address = found.address.clone();
                if event == MenuEventKind::Opened && node != 0 {
                    // A submenu opened: its entries are read and grafted into the open menu.
                    let Some(session) = found.menu.as_ref().map(|menu| menu.session) else {
                        return reply.send(Err(Failure::Gone));
                    };
                    tokio::spawn(async move {
                        let result = async {
                            let menu = dbusmenu::proxy(&bus, &address.service, &path)
                                .await
                                .map_err(|err| err.to_string())?;
                            if let Err(err) = dbusmenu::event(&menu, node, "opened").await {
                                tracing::debug!("a tray menu's \"opened\" event: {err}");
                            }
                            dbusmenu::about_to_show(&menu, node).await;
                            let (revision, mut sub) = dbusmenu::layout(&menu, node, 1).await?;
                            menu_icons(&cx, &mut sub, &theme).await;
                            Ok((revision, sub))
                        }
                        .await;
                        let _ = tx.send(Internal::Menu {
                            id: item,
                            generation,
                            session,
                            fetch: Fetch::Submenu(node, reply),
                            result,
                        });
                    });
                    return;
                }
                if event == MenuEventKind::Closed
                    && let Some(menu) = found.menu.as_mut()
                {
                    menu.opened.retain(|opened| *opened != node);
                }
                let name = match event {
                    MenuEventKind::Clicked => "clicked",
                    MenuEventKind::Hovered => "hovered",
                    MenuEventKind::Opened => "opened",
                    MenuEventKind::Closed => "closed",
                };
                tokio::spawn(async move {
                    let result = async {
                        if let Some(token) = token.filter(|_| event == MenuEventKind::Clicked) {
                            let proxy = item_proxy(&bus, &address).await.map_err(failed)?;
                            provide_token(&proxy, &token).await;
                        }
                        let menu = dbusmenu::proxy(&bus, &address.service, &path).await.map_err(failed)?;
                        dbusmenu::event(&menu, node, name).await.map_err(failed)?;
                        Ok(Answer::Ok)
                    }
                    .await;
                    reply.send(result);
                });
            }
            Req::MenuClosed { item } => {
                if let Some(found) = self.items.iter_mut().find(|found| found.id == item) {
                    found.menu = None;
                    found.menu_session = 0;
                    if let Some((path, _)) = menu_of(found) {
                        let (bus, service) = (self.bus.clone(), found.address.service.clone());
                        tokio::spawn(async move {
                            if let Ok(menu) = dbusmenu::proxy(&bus, &service, &path).await
                                && let Err(err) = dbusmenu::event(&menu, 0, "closed").await
                            {
                                tracing::debug!("a tray menu's \"closed\" event: {err}");
                            }
                        });
                    }
                }
                reply.send(Ok(Answer::Ok));
            }
            _ => reply.send(Err(Failure::Invalid("not a tray request".into()))),
        }
    }
}

/// An item's menu object and the directory its icons may come from.
fn menu_of(item: &Item) -> Option<(String, String)> {
    let view = item.view.as_ref()?;
    Some((view.menu.clone()?, view.icon_theme_path.clone()))
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::thread::JoinHandle;

    use image::{Rgba, RgbaImage};
    use skarn_panel_proto::BUILD_ID;
    use skarn_panel_proto::panel::{
        ImageDef, ImageId, ImageSizes, MenuKind, MenuNode, ReqId, SkarnHello, ToHelper, ToSkarn, Toggle,
    };
    use skarn_panel_proto::testing::Peer;
    use skarn_testkit::{FakeSniItem, PrivateBus, SniIcon, SniOptions, SniRegistration};

    use super::*;
    use crate::{BusAddresses, Dirs, Environment, Exit, Seams};

    /// How long the tests wait for the helper.
    const WAIT: Duration = Duration::from_secs(10);

    /// How long a test watches for something that must not happen.
    const QUIET: Duration = Duration::from_millis(300);

    /// The tray's icon size in the tests' `Hello`.
    const TRAY_SIZE: u32 = 22;

    fn config(dir: &Path, tray: bool) -> PanelHelperConfig {
        PanelHelperConfig {
            favourites_file: dir.join("favourites.json"),
            calculator: Default::default(),
            currency_rates: false,
            weather: None,
            notifications: None,
            clipboard: None,
            wallpaper_folder: dir.join("wallpapers"),
            tray,
            gpu: Default::default(),
            sandbox: false,
            icon_theme: "breeze".into(),
            lock_on_sleep: false,
            lock_on_logind_request: false,
            network: None,
            bluetooth: None,
        }
    }

    /// The helper's core with the tray service alone, on a thread of its own, on a private
    /// session bus (no system bus: nothing here may reach the user's).
    struct Helper {
        peer: Peer,
        thread: Option<JoinHandle<Exit>>,
        dir: tempfile::TempDir,
        statuses: HashMap<Service, ServiceState>,
        items: HashMap<ItemId, TrayItem>,
        removed: Vec<ItemId>,
        images: HashMap<ImageId, ImageDef>,
        events: Vec<Event>,
    }

    impl Helper {
        fn start(session: &str, tray: bool, watch: WatchSet) -> Helper {
            let dir = tempfile::tempdir().unwrap();
            let (mut peer, theirs) = Peer::pair().unwrap();
            peer.set_timeout(WAIT);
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
                buses: BusAddresses {
                    session: Some(session.to_owned()),
                    system: None,
                },
            };
            let hello = SkarnHello {
                build: BUILD_ID,
                skarn_pid: std::process::id(),
                config: config(dir.path(), tray),
                sizes: ImageSizes {
                    tray: TRAY_SIZE,
                    menu_icon: 16,
                    ..ImageSizes::default()
                },
                held_images: Vec::new(),
                locked: false,
                watch,
            };
            let thread = std::thread::spawn(move || {
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .unwrap();
                runtime.block_on(crate::serve(theirs, hello, env, vec![spec()], std::future::pending()))
            });
            let mut helper = Helper {
                peer,
                thread: Some(thread),
                dir,
                statuses: HashMap::new(),
                items: HashMap::new(),
                removed: Vec::new(),
                images: HashMap::new(),
                events: Vec::new(),
            };
            let ToSkarn::Hello(answer) = helper.peer.recv::<ToSkarn>().expect("the Hello").0 else {
                panic!("the Hello comes first");
            };
            assert!(answer.services.contains(&Service::Tray) && answer.services.contains(&Service::TrayWatcher));
            helper
        }

        /// Records what a message says.
        fn note(&mut self, msg: &ToSkarn) {
            match msg {
                ToSkarn::Status { service, state } => {
                    self.statuses.insert(*service, state.clone());
                }
                ToSkarn::Snapshot { domain: Domain::Tray } => self.items.clear(),
                ToSkarn::Upsert(Object::TrayItem(item)) => {
                    assert!(skarn_panel_proto::Validate::validate(item).is_ok(), "{item:?}");
                    self.items.insert(item.id, item.clone());
                }
                ToSkarn::Remove(ObjectRef::TrayItem(id)) => {
                    self.items.remove(id);
                    self.removed.push(*id);
                }
                ToSkarn::Image(def) => {
                    self.images.insert(def.id, def.clone());
                }
                ToSkarn::Event(event) => self.events.push(event.clone()),
                _ => {}
            }
        }

        fn read(&mut self, what: &str) -> ToSkarn {
            match self.peer.recv::<ToSkarn>() {
                Ok((msg, _)) => {
                    self.note(&msg);
                    msg
                }
                Err(err) => panic!(
                    "waiting for {what}: {err} (statuses {:?}, items {:?})",
                    self.statuses, self.items
                ),
            }
        }

        /// Reads until `want` picks a message, and returns what it picked.
        fn until<T>(&mut self, what: &str, mut want: impl FnMut(&ToSkarn) -> Option<T>) -> T {
            loop {
                let msg = self.read(what);
                if let Some(found) = want(&msg) {
                    return found;
                }
            }
        }

        /// Reads until `service`'s latest state is `state`.
        fn status(&mut self, service: Service, state: ServiceState) {
            while self.statuses.get(&service) != Some(&state) {
                self.read(&format!("{service:?}: {state:?}"));
            }
        }

        /// Reads until an item `want` accepts is published, and returns it.
        fn item(&mut self, what: &str, want: impl Fn(&TrayItem) -> bool) -> TrayItem {
            loop {
                if let Some(item) = self.items.values().find(|item| want(item)) {
                    return item.clone();
                }
                self.read(what);
            }
        }

        /// Reads until `id` is removed.
        fn gone(&mut self, id: ItemId) {
            while !self.removed.contains(&id) {
                self.read(&format!("the removal of {id:?}"));
            }
        }

        /// Reads until an event `want` accepts arrives, and returns what it picked.
        fn event<T>(&mut self, what: &str, want: impl Fn(&Event) -> Option<T>) -> T {
            loop {
                if let Some(index) = self.events.iter().position(|event| want(event).is_some()) {
                    let event = self.events.remove(index);
                    return want(&event).unwrap();
                }
                self.read(what);
            }
        }

        /// Everything the helper sends within [`QUIET`].
        fn quiet(&mut self) -> Vec<ToSkarn> {
            std::thread::sleep(QUIET);
            let mut out = Vec::new();
            while let Some((msg, _)) = self.peer.try_recv::<ToSkarn>().unwrap() {
                self.note(&msg);
                out.push(msg);
            }
            out
        }

        fn send(&self, msg: ToHelper) {
            self.peer.send(&msg, Vec::new()).unwrap();
        }

        fn request(&mut self, req: u32, body: Req) -> Result<Answer, Failure> {
            self.send(ToHelper::Request { req: ReqId(req), body });
            self.until("the reply", |msg| match msg {
                ToSkarn::Reply { req: r, result } if *r == ReqId(req) => Some(result.clone()),
                _ => None,
            })
        }

        /// Waits until the tray serves (or follows) a watcher.
        fn ready(&mut self) {
            self.status(Service::Tray, ServiceState::Ready);
        }

        fn finish(mut self) {
            self.send(ToHelper::Shutdown);
            assert_eq!(self.thread.take().unwrap().join().unwrap(), Exit::Normal);
        }
    }

    /// Runs `future` on a runtime of the test's own: a client of the private bus.
    fn block_on<T>(future: impl Future<Output = T>) -> T {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(future)
    }

    /// A property of whatever serves the watcher on the bus at `address`.
    fn watcher_property<T>(address: &str, name: &'static str) -> T
    where
        T: TryFrom<OwnedValue>,
        T::Error: Into<zbus::Error>,
    {
        block_on(async {
            let bus = zbus::connection::Builder::address(address)
                .unwrap()
                .build()
                .await
                .unwrap();
            let proxy = zbus::proxy::Builder::<zbus::Proxy<'_>>::new(&bus)
                .destination(WATCHER)
                .unwrap()
                .path(WATCHER_PATH)
                .unwrap()
                .interface(WATCHER)
                .unwrap()
                .cache_properties(CacheProperties::No)
                .build()
                .await
                .unwrap();
            proxy.get_property::<T>(name).await.unwrap()
        })
    }

    /// Whether the watcher's name has an owner on the bus at `address`.
    fn watcher_owned(address: &str) -> bool {
        block_on(async {
            let bus = zbus::connection::Builder::address(address)
                .unwrap()
                .build()
                .await
                .unwrap();
            has_owner(&bus, WATCHER).await
        })
    }

    fn menu_request(item: &TrayItem) -> Req {
        Req::MenuOpen {
            item: item.id,
            generation: item.generation,
        }
    }

    fn child(node: &MenuNode, id: i32) -> &MenuNode {
        node.children
            .iter()
            .find(|child| child.id == id)
            .unwrap_or_else(|| panic!("no entry {id} in {node:?}"))
    }

    #[test]
    fn items_register_by_name_and_by_path() {
        let Ok(bus) = PrivateBus::session() else {
            return;
        };
        let mut helper = Helper::start(bus.address(), true, WatchSet::empty());
        helper.status(Service::TrayWatcher, ServiceState::Ready);
        helper.ready();

        let named = FakeSniItem::start(
            bus.address(),
            SniOptions {
                icon: SniIcon::Pixmap([255, 0, 0]),
                ..SniOptions::default()
            },
        );
        named.wait_registrations(1);
        let first = helper.item("the item registered by name", |item| {
            item.sni_id == "fixture-tray" && matches!(item.icon, IconRef::Image(_))
        });
        let IconRef::Image(icon) = first.icon else {
            unreachable!()
        };
        let def = helper.images[&icon].clone();
        assert_eq!(
            (def.width, def.height, def.usage),
            (TRAY_SIZE, TRAY_SIZE, ImageUse::TrayIcon)
        );
        assert_eq!(first.title, "Fixture Tray");
        assert_eq!(
            (first.status, first.category),
            (TrayStatus::Active, TrayCategory::ApplicationStatus)
        );
        assert!(first.has_menu && !first.item_is_menu);
        assert_eq!(first.pid, Some(std::process::id()));
        assert_eq!(first.tooltip, None, "tooltips only while watched");

        let by_path = FakeSniItem::start(
            bus.address(),
            SniOptions {
                id: "by-path".into(),
                registration: SniRegistration::ByPath,
                ..SniOptions::default()
            },
        );
        by_path.wait_registrations(1);
        let second = helper.item("the item registered by path", |item| item.sni_id == "by-path");
        assert_eq!(
            second.icon,
            IconRef::Name("fixture-tray".into()),
            "a theme name is Skarn's"
        );
        assert_ne!(second.id, first.id);

        // Listed as KDE's watcher lists them: bus name and path.
        let entries: Vec<String> = watcher_property(bus.address(), "RegisteredStatusNotifierItems");
        assert!(
            entries.contains(&format!("{}{ITEM_PATH}", named.service_name())),
            "{entries:?}"
        );
        let path_entry = format!("{}{}", by_path.service_name(), by_path.path());
        assert!(entries.contains(&path_entry), "{entries:?}");
        assert!(watcher_property::<bool>(
            bus.address(),
            "IsStatusNotifierHostRegistered"
        ));

        // An application that quits takes its item along, from the tray and the watcher.
        drop(by_path);
        helper.gone(second.id);
        let entries: Vec<String> = watcher_property(bus.address(), "RegisteredStatusNotifierItems");
        assert!(!entries.contains(&path_entry), "{entries:?}");
        assert!(helper.items.contains_key(&first.id));
        helper.finish();
    }

    fn png(side: u32, colour: [u8; 4]) -> Vec<u8> {
        let image = RgbaImage::from_pixel(side, side, Rgba(colour));
        let mut bytes = std::io::Cursor::new(Vec::new());
        image.write_to(&mut bytes, image::ImageFormat::Png).unwrap();
        bytes.into_inner()
    }

    #[test]
    fn an_icon_theme_path_is_searched_and_decoded_by_the_helper() {
        let Ok(bus) = PrivateBus::session() else {
            return;
        };
        let mut helper = Helper::start(bus.address(), true, WatchSet::empty());
        helper.ready();
        let theme = helper.dir.path().join("app-icons");
        for (dir, side) in [("hicolor/22x22/apps", 22), ("hicolor/48x48/apps", 48)] {
            std::fs::create_dir_all(theme.join(dir)).unwrap();
            std::fs::write(theme.join(dir).join("fixture-theme.png"), png(side, [0, 0, 255, 255])).unwrap();
        }
        let _item = FakeSniItem::start(
            bus.address(),
            SniOptions {
                id: "themed".into(),
                icon: SniIcon::Name("fixture-theme".into()),
                icon_theme_path: theme.to_str().unwrap().to_owned(),
                ..SniOptions::default()
            },
        );
        let themed = helper.item("the themed item", |item| item.sni_id == "themed");
        let IconRef::Image(icon) = themed.icon else {
            panic!("the helper decodes an IconThemePath icon: {:?}", themed.icon);
        };
        assert_eq!((helper.images[&icon].width, helper.images[&icon].height), (22, 22));

        // A name the directory does not have is left to Skarn's theme.
        let _other = FakeSniItem::start(
            bus.address(),
            SniOptions {
                id: "unthemed".into(),
                icon: SniIcon::Name("not-there".into()),
                icon_theme_path: theme.to_str().unwrap().to_owned(),
                ..SniOptions::default()
            },
        );
        let other = helper.item("the other item", |item| item.sni_id == "unthemed");
        assert_eq!(other.icon, IconRef::Name("not-there".into()));
        helper.finish();
    }

    #[test]
    fn status_title_and_tooltips_follow_the_item() {
        let Ok(bus) = PrivateBus::session() else {
            return;
        };
        let mut helper = Helper::start(bus.address(), true, WatchSet::empty());
        helper.ready();
        let item = FakeSniItem::start(bus.address(), SniOptions::default());
        let first = helper.item("the item", |item| item.sni_id == "fixture-tray");

        item.set_status("NeedsAttention");
        helper.item("the status", |item| item.status == TrayStatus::NeedsAttention);
        item.set_title("Renamed");
        let renamed = helper.item("the title", |item| item.title == "Renamed");
        assert_eq!((renamed.id, renamed.generation), (first.id, first.generation));
        item.set_icon(SniIcon::Pixmap([0, 255, 0]));
        helper.item("the new icon", |item| matches!(item.icon, IconRef::Image(_)));

        helper.send(ToHelper::Watch(WatchSet::TRAY_TOOLTIPS));
        let shown = helper.item("the tooltip", |item| item.tooltip.is_some());
        assert_eq!(
            shown.tooltip,
            Some(Tooltip {
                title: "Renamed".into(),
                body: "A fixture tray item".into()
            })
        );
        helper.send(ToHelper::Watch(WatchSet::empty()));
        helper.item("no tooltip", |item| item.tooltip.is_none());
        helper.finish();
    }

    #[test]
    fn activation_passes_the_token_first() {
        let Ok(bus) = PrivateBus::session() else {
            return;
        };
        let mut helper = Helper::start(bus.address(), true, WatchSet::empty());
        helper.ready();
        let fake = FakeSniItem::start(bus.address(), SniOptions::default());
        let item = helper.item("the item", |item| item.sni_id == "fixture-tray");
        let activate = |kind, x, y, token: &str| Req::TrayActivate {
            item: item.id,
            generation: item.generation,
            kind,
            x,
            y,
            token: token.into(),
        };
        assert_eq!(
            helper.request(1, activate(ActivateKind::Primary, 10, 20, "token-1")),
            Ok(Answer::Ok)
        );
        assert_eq!(
            helper.request(2, activate(ActivateKind::Secondary, 1, 2, "")),
            Ok(Answer::Ok)
        );
        assert_eq!(
            helper.request(3, activate(ActivateKind::ContextMenu, 3, 4, "token-3")),
            Ok(Answer::Ok)
        );
        let scroll = Req::TrayScroll {
            item: item.id,
            generation: item.generation,
            delta: -120,
            horizontal: false,
        };
        assert_eq!(helper.request(4, scroll), Ok(Answer::Ok));
        assert_eq!(
            fake.calls(),
            [
                "ProvideXdgActivationToken token-1",
                "Activate 10 20",
                "SecondaryActivate 1 2",
                "ProvideXdgActivationToken token-3",
                "ContextMenu 3 4",
                "Scroll -120 vertical"
            ]
        );

        // A stale generation or an unknown item is gone, and nothing is called.
        let stale = Req::TrayActivate {
            item: item.id,
            generation: item.generation + 1,
            kind: ActivateKind::Primary,
            x: 0,
            y: 0,
            token: String::new(),
        };
        assert_eq!(helper.request(5, stale), Err(Failure::Gone));
        let unknown = Req::MenuOpen {
            item: ItemId(u64::MAX),
            generation: 1,
        };
        assert_eq!(helper.request(6, unknown), Err(Failure::Gone));
        assert_eq!(fake.calls().len(), 6);
        helper.finish();
    }

    #[test]
    fn menus_have_every_kind_of_entry_and_follow_changes() {
        let Ok(bus) = PrivateBus::session() else {
            return;
        };
        let mut helper = Helper::start(bus.address(), true, WatchSet::empty());
        helper.ready();
        let fake = FakeSniItem::start(bus.address(), SniOptions::default());
        let item = helper.item("the item", |item| item.sni_id == "fixture-tray");

        let Ok(Answer::Menu(tree)) = helper.request(1, menu_request(&item)) else {
            panic!("no menu");
        };
        assert_eq!(fake.calls()[..2], ["AboutToShow 0", "GetLayout 0 2"]);
        assert_eq!(tree.revision, 1);
        let root = &tree.root;
        assert_eq!(
            root.children.iter().map(|node| node.id).collect::<Vec<_>>(),
            [1, 2, 3, 7]
        );
        assert_eq!(child(root, 1).label, "Open");
        assert_eq!(child(root, 2).kind, MenuKind::Separator);
        let more = child(root, 3);
        assert!(more.submenu);
        assert_eq!(child(more, 4).toggle, Toggle::Check(true));
        assert_eq!(child(more, 5).toggle, Toggle::Radio(true));
        assert_eq!(child(more, 6).toggle, Toggle::Radio(false));
        let quit = child(root, 7);
        assert_eq!((quit.label.as_str(), quit.access_key), ("Quit", Some('Q')));

        // The application changes the menu while it is open.
        fake.toggle_check();
        let changed = helper.event("the changed menu", |event| match event {
            Event::MenuChanged {
                item: id,
                generation,
                tree,
            } if *id == item.id && *generation == item.generation && tree.revision == 2 => Some(tree.clone()),
            _ => None,
        });
        assert_eq!(child(child(&changed.root, 3), 4).toggle, Toggle::Check(false));

        // Opening a submenu reads it again and sends the whole menu.
        let opened = Req::MenuEvent {
            item: item.id,
            generation: item.generation,
            node: 3,
            event: MenuEventKind::Opened,
            token: None,
        };
        assert_eq!(helper.request(2, opened), Ok(Answer::Ok));
        helper.event("the submenu read", |event| {
            matches!(event, Event::MenuChanged { item: id, .. } if *id == item.id).then_some(())
        });
        fake.wait_call("Event 3 opened");
        fake.wait_call("AboutToShow 3");
        fake.wait_call("GetLayout 3 1");

        // A click passes the token first.
        let clicked = Req::MenuEvent {
            item: item.id,
            generation: item.generation,
            node: 1,
            event: MenuEventKind::Clicked,
            token: Some("token-2".into()),
        };
        assert_eq!(helper.request(3, clicked), Ok(Answer::Ok));
        let calls = fake.calls();
        let token = calls
            .iter()
            .position(|call| call == "ProvideXdgActivationToken token-2");
        let click = calls.iter().position(|call| call == "Event 1 clicked");
        assert!(token.is_some() && token < click, "{calls:?}");

        assert_eq!(helper.request(4, Req::MenuClosed { item: item.id }), Ok(Answer::Ok));
        fake.wait_call("Event 0 closed");
        // A closed menu is no longer followed.
        fake.toggle_check();
        let late = helper.quiet();
        assert!(
            !late
                .iter()
                .any(|msg| matches!(msg, ToSkarn::Event(Event::MenuChanged { .. }))),
            "{late:?}"
        );
        helper.finish();
    }

    /// Another program's watcher (Plasma's, the Quickshell port's): it lists bare bus names.
    struct Foreign {
        items: Arc<Mutex<Vec<String>>>,
        hosts: Arc<Mutex<Vec<String>>>,
    }

    #[interface(name = "org.kde.StatusNotifierWatcher")]
    impl Foreign {
        async fn register_status_notifier_item(
            &self,
            #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
            service: String,
        ) {
            self.items.lock().unwrap().push(service.clone());
            let _ = Foreign::status_notifier_item_registered(&emitter, &service).await;
        }

        fn register_status_notifier_host(&self, service: String) {
            self.hosts.lock().unwrap().push(service);
        }

        #[zbus(property)]
        fn registered_status_notifier_items(&self) -> Vec<String> {
            self.items.lock().unwrap().clone()
        }

        #[zbus(property)]
        fn is_status_notifier_host_registered(&self) -> bool {
            true
        }

        #[zbus(property)]
        fn protocol_version(&self) -> i32 {
            0
        }

        #[zbus(signal)]
        async fn status_notifier_item_registered(emitter: &SignalEmitter<'_>, service: &str) -> zbus::Result<()>;

        #[zbus(signal)]
        async fn status_notifier_item_unregistered(emitter: &SignalEmitter<'_>, service: &str) -> zbus::Result<()>;
    }

    #[test]
    fn a_foreign_watcher_is_followed_and_replaced_when_it_leaves() {
        let Ok(bus) = PrivateBus::session() else {
            return;
        };
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();
        let hosts = Arc::new(Mutex::new(Vec::new()));
        let foreign = Foreign {
            items: Arc::default(),
            hosts: hosts.clone(),
        };
        let address = bus.address().to_owned();
        let watcher = runtime.block_on(async move {
            zbus::connection::Builder::address(address.as_str())
                .unwrap()
                .name(WATCHER)
                .unwrap()
                .serve_at(WATCHER_PATH, foreign)
                .unwrap()
                .build()
                .await
                .unwrap()
        });
        // One item registered before the helper, one after.
        let early = FakeSniItem::start(
            bus.address(),
            SniOptions {
                id: "early".into(),
                ..SniOptions::default()
            },
        );
        early.wait_registrations(1);

        let mut helper = Helper::start(bus.address(), true, WatchSet::empty());
        helper.ready();
        assert!(
            matches!(
                helper.statuses.get(&Service::TrayWatcher),
                Some(ServiceState::Taken { .. })
            ),
            "{:?}",
            helper.statuses
        );
        let first = helper.item("the early item, read from the watcher", |item| item.sni_id == "early");
        skarn_testkit::wait_until("the host's registration", WAIT, || {
            hosts.lock().unwrap().contains(&host_name()).then_some(())
        });
        let late = FakeSniItem::start(
            bus.address(),
            SniOptions {
                id: "late".into(),
                ..SniOptions::default()
            },
        );
        late.wait_registrations(1);
        let second = helper.item("the late item, from the watcher's signal", |item| item.sni_id == "late");

        // The other program quits: the helper claims the name and becomes the watcher, and the
        // items register again with it, kept with a new generation.
        drop(watcher);
        std::thread::spawn(move || drop(runtime)).join().unwrap();
        helper.status(Service::TrayWatcher, ServiceState::Ready);
        early.wait_registrations(2);
        late.wait_registrations(2);
        helper.item("the early item again", |item| {
            item.id == first.id && item.generation == 2
        });
        helper.item("the late item again", |item| {
            item.id == second.id && item.generation == 2
        });
        assert!(helper.removed.is_empty(), "{:?}", helper.removed);
        let entries: Vec<String> = watcher_property(bus.address(), "RegisteredStatusNotifierItems");
        assert_eq!(entries.len(), 2, "{entries:?}");
        helper.finish();
    }

    /// Serves a [`Foreign`] watcher on `address` from a runtime of its own (kept with it: the
    /// connection's tasks run there); `Err` when the name is not free.
    fn serve_foreign(address: &str, items: Vec<String>) -> zbus::Result<(tokio::runtime::Runtime, zbus::Connection)> {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();
        let foreign = Foreign {
            items: Arc::new(Mutex::new(items)),
            hosts: Arc::default(),
        };
        let connection = runtime.block_on(async move {
            zbus::connection::Builder::address(address)?
                .name(WATCHER)?
                .serve_at(WATCHER_PATH, foreign)?
                .build()
                .await
        })?;
        Ok((runtime, connection))
    }

    #[test]
    fn a_foreign_watcher_with_two_items_shows_both_and_none_when_empty() {
        let Ok(bus) = PrivateBus::session() else {
            return;
        };
        let one = FakeSniItem::start(
            bus.address(),
            SniOptions {
                id: "one".into(),
                ..SniOptions::default()
            },
        );
        let two = FakeSniItem::start(
            bus.address(),
            SniOptions {
                id: "two".into(),
                ..SniOptions::default()
            },
        );
        // The items registered with the watcher that was there first (the fake's own bus name
        // and default path, as Plasma lists them).
        let listed = vec![one.service_name().to_owned(), two.service_name().to_owned()];
        let watcher = serve_foreign(bus.address(), listed).unwrap();
        let mut helper = Helper::start(bus.address(), true, WatchSet::empty());
        helper.ready();
        helper.item("the first item", |item| item.sni_id == "one");
        helper.item("the second item", |item| item.sni_id == "two");
        helper.finish();

        // A foreign watcher that lists nothing: the tray is `Ready` and empty, no error state.
        let bus = PrivateBus::session().unwrap();
        let empty = serve_foreign(bus.address(), Vec::new()).unwrap();
        let mut helper = Helper::start(bus.address(), true, WatchSet::empty());
        helper.ready();
        let late = helper.quiet();
        assert!(
            !late
                .iter()
                .any(|msg| matches!(msg, ToSkarn::Upsert(_))),
            "{late:?}"
        );
        assert!(helper.items.is_empty());
        helper.finish();
        drop(watcher);
        drop(empty);
    }

    /// An item that leaves a foreign watcher and comes back at once (an application making its
    /// icon anew) is in the tray: the watcher's two signals are read in the order they came.
    /// Read from a stream each, they were taken in either order, and the item that had come back
    /// was gone as often as not.
    #[test]
    fn an_item_that_leaves_a_foreign_watcher_and_comes_back_at_once_stays() {
        let Ok(bus) = PrivateBus::session() else {
            return;
        };
        let one = FakeSniItem::start(
            bus.address(),
            SniOptions {
                id: "one".into(),
                ..SniOptions::default()
            },
        );
        let name = one.service_name().to_owned();
        let (runtime, connection) = serve_foreign(bus.address(), vec![name.clone()]).unwrap();
        let mut helper = Helper::start(bus.address(), true, WatchSet::empty());
        helper.ready();
        helper.item("the item", |item| item.sni_id == "one");
        for round in 0..6 {
            runtime.block_on(async {
                for _ in 0..3 {
                    for member in ["StatusNotifierItemUnregistered", "StatusNotifierItemRegistered"] {
                        connection
                            .emit_signal(None::<&str>, WATCHER_PATH, WATCHER, member, &(name.as_str(),))
                            .await
                            .unwrap();
                    }
                }
            });
            // Whatever it was told in between, it ends with the item.
            helper.quiet();
            helper.quiet();
            assert!(
                helper.items.values().any(|item| item.sni_id == "one"),
                "round {round}: the item that came back is gone"
            );
        }
        helper.finish();
    }

    #[test]
    fn a_foreign_watcher_that_appears_later_does_not_take_the_name() {
        let Ok(bus) = PrivateBus::session() else {
            return;
        };
        let mut helper = Helper::start(bus.address(), true, WatchSet::empty());
        helper.ready();
        let _fake = FakeSniItem::start(bus.address(), SniOptions::default());
        let shown = helper.item("the item", |item| item.sni_id == "fixture-tray");

        // Names are asked for without replacement: the latecomer is refused, and the helper keeps
        // the watcher and its items.
        assert!(serve_foreign(bus.address(), Vec::new()).is_err());
        let after = helper.quiet();
        assert!(
            !after
                .iter()
                .any(|msg| matches!(msg, ToSkarn::Remove(_) | ToSkarn::Status { .. })),
            "{after:?}"
        );
        assert!(watcher_owned(bus.address()));
        let entries: Vec<String> = watcher_property(bus.address(), "RegisteredStatusNotifierItems");
        assert_eq!(entries.len(), 1, "{entries:?}");
        assert!(helper.items.contains_key(&shown.id));
        helper.finish();
    }

    #[test]
    fn a_restarted_helper_gets_its_items_back() {
        let Ok(bus) = PrivateBus::session() else {
            return;
        };
        let mut helper = Helper::start(bus.address(), true, WatchSet::empty());
        helper.ready();
        let item = FakeSniItem::start(bus.address(), SniOptions::default());
        helper.item("the item", |item| item.sni_id == "fixture-tray");
        helper.finish();

        // The item registers again the moment the new helper claims the name, before its tray
        // service runs: the watcher is there to answer.
        let mut helper = Helper::start(bus.address(), true, WatchSet::empty());
        item.wait_registrations(2);
        helper.item("the item after the restart", |item| item.sni_id == "fixture-tray");
        helper.finish();
    }

    #[test]
    fn a_tray_switched_off_serves_nothing_until_switched_on() {
        let Ok(bus) = PrivateBus::session() else {
            return;
        };
        let mut helper = Helper::start(bus.address(), false, WatchSet::empty());
        helper.status(Service::Tray, ServiceState::Disabled);
        helper.status(Service::TrayWatcher, ServiceState::Disabled);
        assert!(!watcher_owned(bus.address()));
        let open = Req::MenuOpen {
            item: ItemId(1),
            generation: 1,
        };
        assert_eq!(
            helper.request(1, open.clone()),
            Err(Failure::Unavailable(Service::Tray))
        );

        helper.send(ToHelper::Config(config(helper.dir.path(), true)));
        helper.status(Service::TrayWatcher, ServiceState::Ready);
        helper.ready();
        let _item = FakeSniItem::start(bus.address(), SniOptions::default());
        let shown = helper.item("the item", |item| item.sni_id == "fixture-tray");

        helper.send(ToHelper::Config(config(helper.dir.path(), false)));
        helper.status(Service::Tray, ServiceState::Disabled);
        helper.until("the emptied tray", |msg| {
            matches!(msg, ToSkarn::Snapshot { domain: Domain::Tray }).then_some(())
        });
        assert!(!helper.items.contains_key(&shown.id));
        skarn_testkit::wait_until("the name given back", WAIT, || {
            (!watcher_owned(bus.address())).then_some(())
        });
        assert_eq!(helper.request(2, open), Err(Failure::Unavailable(Service::Tray)));
        helper.finish();
    }

    // -----------------------------------------------------------------------------------------
    // Units
    // -----------------------------------------------------------------------------------------

    #[test]
    fn addresses_are_parsed_in_either_form() {
        assert_eq!(
            Address::parse("org.kde.StatusNotifierItem-1-1/StatusNotifierItem"),
            Some(Address {
                service: "org.kde.StatusNotifierItem-1-1".into(),
                path: ITEM_PATH.into()
            })
        );
        let by_path = Address::parse(":1.42/org/ayatana/NotificationItem/app").unwrap();
        assert_eq!(
            (by_path.service.as_str(), by_path.path.as_str()),
            (":1.42", "/org/ayatana/NotificationItem/app")
        );
        assert_eq!(by_path.entry(), ":1.42/org/ayatana/NotificationItem/app");
        assert_eq!(Address::parse("org.example.App").unwrap().path, ITEM_PATH);
        for bad in [
            "",
            "/org/ayatana/x",
            "not a name/x",
            "org.example.App/bad path",
            "org.example.App//x",
        ] {
            assert_eq!(Address::parse(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn the_watcher_counts_registrations_and_forgets_what_leaves() {
        let watcher = Watcher::new();
        assert_eq!(watcher.add_item(":1.5/a".into()), Some(true));
        assert_eq!(watcher.add_item(":1.5/a".into()), Some(false));
        assert_eq!(watcher.add_item("org.x.Item/StatusNotifierItem".into()), Some(true));
        assert_eq!(
            *watcher.items.borrow(),
            [
                (":1.5/a".to_owned(), 2),
                ("org.x.Item/StatusNotifierItem".to_owned(), 1)
            ]
        );
        assert_eq!(watcher.forget(":1.5"), (vec![":1.5/a".to_owned()], false));
        assert_eq!(watcher.entries(), ["org.x.Item/StatusNotifierItem"]);
        // Its own host goes only with the helper's name.
        assert_eq!(watcher.forget(&host_name()), (Vec::new(), true));
        assert!(watcher.add_host("org.kde.StatusNotifierHost-9".into()));
        for n in 0..WATCHER_ITEMS {
            watcher.add_item(format!(":1.{n}/x"));
        }
        assert_eq!(watcher.add_item(":2.0/x".into()), None, "the list is bounded");
    }

    #[test]
    fn the_pixmap_is_the_smallest_large_enough_else_the_largest() {
        let pixmap = |side: i32| (side, side, vec![0; (side * side * 4) as usize]);
        let pixmaps = [pixmap(16), pixmap(64), pixmap(24), pixmap(32)];
        assert_eq!(pick_pixmap(&pixmaps, 22).unwrap().0, 24);
        assert_eq!(pick_pixmap(&pixmaps, 32).unwrap().0, 32);
        assert_eq!(pick_pixmap(&pixmaps, 100).unwrap().0, 64);
        // Bytes that do not match the size, and empty ones, are skipped.
        let broken = [(48, 48, vec![0; 10]), (0, 0, Vec::new()), pixmap(16)];
        assert_eq!(pick_pixmap(&broken, 22).unwrap().0, 16);
        assert_eq!(pick_pixmap(&[], 22), None);
    }

    #[test]
    fn tooltip_markup_becomes_plain_text() {
        assert_eq!(plain_text("<b>Bold</b> &amp; <i>it</i>"), "Bold & it");
        assert_eq!(plain_text("one<br/>two<BR>three"), "one\ntwo\nthree");
        assert_eq!(
            plain_text("&lt;tag&gt; &#65;&#x42; &unknown; & alone"),
            "<tag> AB &unknown; & alone"
        );
        assert_eq!(plain_text("  cut <a href='x"), "cut");
    }

    #[test]
    fn theme_directory_sizes_are_read() {
        assert_eq!(directory_size("22x22"), Some(22));
        assert_eq!(directory_size("22x22@2"), Some(44));
        assert_eq!(directory_size("48"), Some(48));
        assert_eq!(directory_size("scalable"), None);
        assert_eq!(directory_size("16x24"), None);
    }

    #[test]
    fn icons_are_found_below_an_icon_theme_path() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let put = |path: &str| {
            let path = root.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, b"x").unwrap();
        };
        put("hicolor/16x16/apps/app.png");
        put("hicolor/24x24/apps/app.png");
        put("hicolor/64x64/apps/app.png");
        put("hicolor/scalable/apps/app.svg");
        put("other.png");
        put("deep/a/b/c/d/e/hidden.png");
        assert_eq!(
            find_icon(root, "app", 22),
            Some(root.join("hicolor/24x24/apps/app.png")),
            "the smallest large enough"
        );
        assert_eq!(
            find_icon(root, "app", 128),
            Some(root.join("hicolor/scalable/apps/app.svg")),
            "scalable before too small"
        );
        assert_eq!(find_icon(root, "other", 22), Some(root.join("other.png")));
        assert_eq!(find_icon(root, "other.png", 22), Some(root.join("other.png")));
        assert_eq!(find_icon(root, "hidden", 22), None, "deeper than it looks");
        for bad in ["", "../app", "a/b", ".hidden"] {
            assert_eq!(find_icon(root, bad, 22), None, "{bad:?}");
        }
        assert_eq!(find_icon(Path::new("relative"), "app", 22), None);
    }

    #[test]
    fn a_fifo_is_not_read_as_an_icon() {
        let dir = tempfile::tempdir().unwrap();
        let fifo = dir.path().join("icon.png");
        rustix::fs::mkfifoat(rustix::fs::CWD, &fifo, rustix::fs::Mode::RUSR | rustix::fs::Mode::WUSR).unwrap();
        assert_eq!(read_icon_file(&fifo), Err(DecodeError::Unsupported));
        let big = dir.path().join("big.png");
        std::fs::write(&big, vec![0; Limits::ICON.input + 1]).unwrap();
        assert_eq!(read_icon_file(&big), Err(DecodeError::TooLarge("input bytes")));
    }

    #[test]
    fn properties_are_read_leniently() {
        let mut map = HashMap::new();
        let owned = |value: zbus::zvariant::Value<'_>| OwnedValue::try_from(value).unwrap();
        map.insert("Id".to_owned(), owned("app".into()));
        map.insert("Status".to_owned(), owned("NeedsAttention".into()));
        map.insert("Category".to_owned(), owned("Hardware".into()));
        map.insert("Menu".to_owned(), owned("/NO_DBUSMENU".into()));
        map.insert("ItemIsMenu".to_owned(), owned(7i32.into()));
        let props = Props::parse(&map);
        assert_eq!(props.id, "app");
        assert_eq!(status(&props.status), TrayStatus::NeedsAttention);
        assert_eq!(category(&props.category), TrayCategory::Hardware);
        assert_eq!(props.menu, None, "libappindicator's no-menu path");
        assert!(!props.item_is_menu, "a mistyped property reads as unset");
        assert_eq!(category("Nonsense"), TrayCategory::ApplicationStatus);
        assert_eq!(status(""), TrayStatus::Active);
    }
}
