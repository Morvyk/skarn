//! `FakeSniItem`: a system-tray item (`org.kde.StatusNotifierItem`) with its menu
//! (`com.canonical.dbusmenu`) on a private session bus (04 §2.6.1; 01's `FakeSni`).
//!
//! The item registers itself with `org.kde.StatusNotifierWatcher` the way real items do: by its
//! well-known name `org.kde.StatusNotifierItem-<pid>-<n>` (KDE's, Qt's and ksni's way) or by its
//! object path alone (libappindicator's and Electron's way, [`SniRegistration::ByPath`]), and
//! again whenever the watcher's owner changes ([HS §1.3]). Its menu is a fixed tree with a
//! separator, a submenu, a checkmark, a radio pair and a mnemonic, so a host's menu code meets
//! each kind of entry. Calls are recorded as text: `Activate 10 20`, `ProvideXdgActivationToken
//! <token>`, `Event 1 clicked`, `AboutToShow 3`, …
//!
//! It is written on zbus directly rather than with ksni: the test needs to record every call,
//! choose how the item registers and re-register on demand, which a library item hides.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

use futures_util::StreamExt;
use zbus::interface;
use zbus::object_server::SignalEmitter;
use zbus::zvariant::{Array, Dict, OwnedObjectPath, OwnedValue, Signature, StructureBuilder, Value};

use crate::service::Service;
use crate::{Calls, PATIENCE};

/// The watcher's bus name, object and interface.
pub const WATCHER: &str = "org.kde.StatusNotifierWatcher";
pub const WATCHER_PATH: &str = "/StatusNotifierWatcher";
/// Where an item registered by name serves itself.
pub const ITEM_PATH: &str = "/StatusNotifierItem";
/// Where its menu is.
pub const MENU_PATH: &str = "/MenuBar";

/// The item's icon.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SniIcon {
    /// `IconName`, looked up in the icon theme.
    Name(String),
    /// `IconPixmap`: a 22×22 square of one opaque colour (red, green, blue).
    Pixmap([u8; 3]),
}

/// How the item registers with the watcher.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SniRegistration {
    /// By its well-known name, serving at `/StatusNotifierItem`.
    ByName,
    /// By an object path on its unique name, as libappindicator does.
    ByPath,
}

/// What the item shows.
#[derive(Clone, Debug)]
pub struct SniOptions {
    pub id: String,
    pub title: String,
    /// `Passive`, `Active` or `NeedsAttention`.
    pub status: String,
    pub icon: SniIcon,
    pub tooltip: String,
    pub item_is_menu: bool,
    pub icon_theme_path: String,
    pub registration: SniRegistration,
}

impl Default for SniOptions {
    fn default() -> Self {
        SniOptions {
            id: "fixture-tray".into(),
            title: "Fixture Tray".into(),
            status: "Active".into(),
            icon: SniIcon::Name("fixture-tray".into()),
            tooltip: "A fixture tray item".into(),
            item_is_menu: false,
            icon_theme_path: String::new(),
            registration: SniRegistration::ByName,
        }
    }
}

/// The side of a pixmap icon.
pub const PIXMAP_SIDE: i32 = 22;

static NEXT_ITEM: AtomicU32 = AtomicU32::new(1);

struct State {
    calls: Calls,
    options: Mutex<SniOptions>,
    /// Successful registrations with a watcher.
    registrations: Mutex<u32>,
    /// The menu's revision and the checkmark's state.
    menu: Mutex<(u32, bool)>,
}

/// A fake tray item. Stopped, with its name, when dropped.
pub struct FakeSniItem {
    service: Option<Service>,
    state: Arc<State>,
    service_name: String,
    path: String,
}

impl FakeSniItem {
    /// Serves an item on the session bus at `address` and registers it with the watcher, now if
    /// there is one and whenever one appears.
    pub fn start(address: &str, options: SniOptions) -> FakeSniItem {
        let n = NEXT_ITEM.fetch_add(1, Ordering::Relaxed);
        let registration = options.registration;
        let state = Arc::new(State {
            calls: Calls::default(),
            options: Mutex::new(options),
            registrations: Mutex::new(0),
            menu: Mutex::new((1, true)),
        });
        let (name, path) = match registration {
            SniRegistration::ByName => (
                Some(format!("org.kde.StatusNotifierItem-{}-{n}", std::process::id())),
                ITEM_PATH.to_owned(),
            ),
            SniRegistration::ByPath => (None, format!("/org/ayatana/NotificationItem/skarn_fake_{n}")),
        };
        let item = Item { state: state.clone() };
        let menu = Menu { state: state.clone() };
        let (build_name, build_path) = (name.clone(), path.clone());
        let mut service = Service::start(address, "the fake tray item", move |builder| {
            let builder = match build_name {
                Some(name) => builder.name(name)?,
                None => builder,
            };
            builder.serve_at(build_path, item)?.serve_at(MENU_PATH, menu)
        });
        if let Some(name) = &name {
            service.owns(name);
        }
        let service_name = match &name {
            Some(name) => name.clone(),
            None => service
                .connection()
                .unique_name()
                .map(|name| name.to_string())
                .unwrap_or_default(),
        };
        // Registers now if a watcher runs, and again whenever its owner changes.
        let argument = match registration {
            SniRegistration::ByName => service_name.clone(),
            SniRegistration::ByPath => path.clone(),
        };
        let connection = service.connection().clone();
        let registered = state.clone();
        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        service.spawn(async move {
            let changes = async {
                let dbus = zbus::fdo::DBusProxy::new(&connection).await?;
                dbus.receive_name_owner_changed_with_args(&[(0, WATCHER)]).await
            }
            .await;
            register(&connection, &argument, &registered).await;
            let _ = ready_tx.send(());
            let Ok(mut changes) = changes else {
                return;
            };
            while let Some(change) = changes.next().await {
                if change.args().is_ok_and(|args| args.new_owner().is_some()) {
                    register(&connection, &argument, &registered).await;
                }
            }
        });
        let _ = ready_rx.recv_timeout(PATIENCE);
        FakeSniItem {
            service: Some(service),
            state,
            service_name,
            path,
        }
    }

    /// The service it registered: its well-known name, or its unique name when it registered by
    /// path.
    pub fn service_name(&self) -> &str {
        &self.service_name
    }

    /// The item's object path.
    pub fn path(&self) -> &str {
        &self.path
    }

    /// The calls so far.
    pub fn calls(&self) -> Vec<String> {
        self.state.calls.all()
    }

    pub fn wait_call(&self, prefix: &str) -> String {
        self.state.calls.wait(prefix, PATIENCE)
    }

    /// How many times a watcher accepted its registration.
    pub fn registrations(&self) -> u32 {
        *self.state.registrations.lock().unwrap()
    }

    /// Waits until a watcher accepted `count` registrations in all.
    pub fn wait_registrations(&self, count: u32) {
        crate::wait_until(&format!("{count} registrations"), PATIENCE, || {
            (self.registrations() >= count).then_some(())
        });
    }

    /// Changes `Status` and emits `NewStatus`.
    pub fn set_status(&self, status: &str) {
        self.state.options.lock().unwrap().status = status.to_owned();
        let status = status.to_owned();
        self.emit(move |emitter| async move { Item::new_status(&emitter, &status).await });
    }

    /// Changes the icon and emits `NewIcon`.
    pub fn set_icon(&self, icon: SniIcon) {
        self.state.options.lock().unwrap().icon = icon;
        self.emit(|emitter| async move { Item::new_icon(&emitter).await });
    }

    /// Changes `Title` and emits `NewTitle`.
    pub fn set_title(&self, title: &str) {
        self.state.options.lock().unwrap().title = title.to_owned();
        self.emit(|emitter| async move { Item::new_title(&emitter).await });
    }

    /// Flips the menu's checkmark, bumps the revision and emits `LayoutUpdated(revision, 0)`, as
    /// an application whose menu changed while it was open.
    pub fn toggle_check(&self) {
        let revision = {
            let mut menu = self.state.menu.lock().unwrap();
            menu.0 += 1;
            menu.1 = !menu.1;
            menu.0
        };
        let Some(service) = &self.service else {
            return;
        };
        let connection = service.connection().clone();
        service
            .run(async move {
                let emitter = SignalEmitter::new(&connection, MENU_PATH)?;
                Menu::layout_updated(&emitter, revision, 0).await
            })
            .expect("cannot emit LayoutUpdated");
    }

    /// Goes away as an application that quits: its connection closes, so its names vanish.
    pub fn unregister(&mut self) {
        self.service = None;
    }

    fn emit<F, Fut>(&self, signal: F)
    where
        F: FnOnce(SignalEmitter<'static>) -> Fut + Send + 'static,
        Fut: Future<Output = zbus::Result<()>> + Send,
    {
        let Some(service) = &self.service else {
            return;
        };
        let connection = service.connection().clone();
        let path = self.path.clone();
        service
            .run(async move {
                let emitter = SignalEmitter::new(&connection, path)?.into_owned();
                signal(emitter).await
            })
            .expect("cannot emit a tray item's signal");
    }
}

async fn register(connection: &zbus::Connection, argument: &str, state: &State) {
    let reply = connection
        .call_method(
            Some(WATCHER),
            WATCHER_PATH,
            Some(WATCHER),
            "RegisterStatusNotifierItem",
            &(argument,),
        )
        .await;
    if reply.is_ok() {
        *state.registrations.lock().unwrap() += 1;
    }
}

type Pixmap = (i32, i32, Vec<u8>);

/// A square of one opaque colour, ARGB32 in network byte order as the specification wants.
fn pixmap([red, green, blue]: [u8; 3]) -> Pixmap {
    let pixels = (PIXMAP_SIDE * PIXMAP_SIDE) as usize;
    let data = [255, red, green, blue].repeat(pixels);
    (PIXMAP_SIDE, PIXMAP_SIDE, data)
}

struct Item {
    state: Arc<State>,
}

#[interface(name = "org.kde.StatusNotifierItem")]
impl Item {
    fn activate(&self, x: i32, y: i32) {
        self.state.calls.push(format!("Activate {x} {y}"));
    }

    fn secondary_activate(&self, x: i32, y: i32) {
        self.state.calls.push(format!("SecondaryActivate {x} {y}"));
    }

    fn context_menu(&self, x: i32, y: i32) {
        self.state.calls.push(format!("ContextMenu {x} {y}"));
    }

    fn scroll(&self, delta: i32, orientation: String) {
        self.state.calls.push(format!("Scroll {delta} {orientation}"));
    }

    fn provide_xdg_activation_token(&self, token: String) {
        self.state.calls.push(format!("ProvideXdgActivationToken {token}"));
    }

    #[zbus(property)]
    fn category(&self) -> String {
        "ApplicationStatus".to_owned()
    }

    #[zbus(property)]
    fn id(&self) -> String {
        self.state.options.lock().unwrap().id.clone()
    }

    #[zbus(property)]
    fn title(&self) -> String {
        self.state.options.lock().unwrap().title.clone()
    }

    #[zbus(property)]
    fn status(&self) -> String {
        self.state.options.lock().unwrap().status.clone()
    }

    #[zbus(property)]
    fn window_id(&self) -> i32 {
        0
    }

    #[zbus(property)]
    fn icon_name(&self) -> String {
        match &self.state.options.lock().unwrap().icon {
            SniIcon::Name(name) => name.clone(),
            SniIcon::Pixmap(_) => String::new(),
        }
    }

    #[zbus(property)]
    fn icon_pixmap(&self) -> Vec<Pixmap> {
        match &self.state.options.lock().unwrap().icon {
            SniIcon::Name(_) => Vec::new(),
            SniIcon::Pixmap(colour) => vec![pixmap(*colour)],
        }
    }

    #[zbus(property)]
    fn icon_theme_path(&self) -> String {
        self.state.options.lock().unwrap().icon_theme_path.clone()
    }

    #[zbus(property)]
    fn overlay_icon_name(&self) -> String {
        String::new()
    }

    #[zbus(property)]
    fn overlay_icon_pixmap(&self) -> Vec<Pixmap> {
        Vec::new()
    }

    #[zbus(property)]
    fn attention_icon_name(&self) -> String {
        String::new()
    }

    #[zbus(property)]
    fn attention_icon_pixmap(&self) -> Vec<Pixmap> {
        Vec::new()
    }

    #[zbus(property)]
    fn attention_movie_name(&self) -> String {
        String::new()
    }

    #[zbus(property)]
    fn tool_tip(&self) -> (String, Vec<Pixmap>, String, String) {
        let options = self.state.options.lock().unwrap();
        (
            String::new(),
            Vec::new(),
            options.title.clone(),
            options.tooltip.clone(),
        )
    }

    #[zbus(property)]
    fn item_is_menu(&self) -> bool {
        self.state.options.lock().unwrap().item_is_menu
    }

    #[zbus(property)]
    fn menu(&self) -> OwnedObjectPath {
        OwnedObjectPath::try_from(MENU_PATH).unwrap()
    }

    #[zbus(signal)]
    async fn new_title(emitter: &SignalEmitter<'_>) -> zbus::Result<()>;

    #[zbus(signal)]
    async fn new_icon(emitter: &SignalEmitter<'_>) -> zbus::Result<()>;

    #[zbus(signal)]
    async fn new_attention_icon(emitter: &SignalEmitter<'_>) -> zbus::Result<()>;

    #[zbus(signal)]
    async fn new_overlay_icon(emitter: &SignalEmitter<'_>) -> zbus::Result<()>;

    #[zbus(signal)]
    async fn new_tool_tip(emitter: &SignalEmitter<'_>) -> zbus::Result<()>;

    #[zbus(signal)]
    async fn new_status(emitter: &SignalEmitter<'_>, status: &str) -> zbus::Result<()>;
}

/// One entry of the fixed menu.
struct Entry {
    id: i32,
    label: &'static str,
    separator: bool,
    /// `checkmark` or `radio`.
    toggle: Option<&'static str>,
    children: &'static [i32],
}

/// The menu: `Open`, a separator, `More` → {`Check` (a checkmark), `Radio A`, `Radio B`}, `_Quit`.
const ENTRIES: &[Entry] = &[
    Entry {
        id: 0,
        label: "",
        separator: false,
        toggle: None,
        children: &[1, 2, 3, 7],
    },
    Entry {
        id: 1,
        label: "Open",
        separator: false,
        toggle: None,
        children: &[],
    },
    Entry {
        id: 2,
        label: "",
        separator: true,
        toggle: None,
        children: &[],
    },
    Entry {
        id: 3,
        label: "More",
        separator: false,
        toggle: None,
        children: &[4, 5, 6],
    },
    Entry {
        id: 4,
        label: "Check",
        separator: false,
        toggle: Some("checkmark"),
        children: &[],
    },
    Entry {
        id: 5,
        label: "Radio A",
        separator: false,
        toggle: Some("radio"),
        children: &[],
    },
    Entry {
        id: 6,
        label: "Radio B",
        separator: false,
        toggle: Some("radio"),
        children: &[],
    },
    Entry {
        id: 7,
        label: "_Quit",
        separator: false,
        toggle: None,
        children: &[],
    },
];

fn entry(id: i32) -> Option<&'static Entry> {
    ENTRIES.iter().find(|entry| entry.id == id)
}

struct Menu {
    state: Arc<State>,
}

impl Menu {
    /// An entry's properties, only those named in `names` when it is not empty.
    fn properties(&self, entry: &Entry, names: &[String]) -> Vec<(String, Value<'static>)> {
        let checked = self.state.menu.lock().unwrap().1;
        let mut properties: Vec<(String, Value<'static>)> = Vec::new();
        if entry.separator {
            properties.push(("type".into(), Value::from("separator")));
        } else if entry.id != 0 {
            properties.push(("label".into(), Value::from(entry.label)));
        }
        if !entry.children.is_empty() {
            properties.push(("children-display".into(), Value::from("submenu")));
        }
        if let Some(toggle) = entry.toggle {
            let state = match entry.id {
                4 => i32::from(checked),
                5 => 1,
                _ => 0,
            };
            properties.push(("toggle-type".into(), Value::from(toggle)));
            properties.push(("toggle-state".into(), Value::from(state)));
        }
        properties.retain(|(name, _)| names.is_empty() || names.contains(name));
        properties
    }

    fn owned_properties(&self, entry: &Entry, names: &[String]) -> HashMap<String, OwnedValue> {
        self.properties(entry, names)
            .into_iter()
            .filter_map(|(name, value)| OwnedValue::try_from(value).ok().map(|value| (name, value)))
            .collect()
    }

    /// A child as dbusmenu nests it: a variant holding `(ia{sv}av)`.
    fn node(&self, entry: &Entry, depth: i32, names: &[String]) -> Value<'static> {
        let mut properties = Dict::new(&Signature::Str, &Signature::Variant);
        for (name, value) in self.properties(entry, names) {
            properties
                .append(Value::from(name), Value::Value(Box::new(value)))
                .expect("a string-to-variant entry");
        }
        let mut children = Array::new(&Signature::Variant);
        if depth != 0 {
            for child in entry.children.iter().filter_map(|id| self::entry(*id)) {
                children
                    .append(Value::Value(Box::new(self.node(child, depth - 1, names))))
                    .expect("a variant element");
            }
        }
        let structure = StructureBuilder::new()
            .append_field(Value::I32(entry.id))
            .append_field(Value::Dict(properties))
            .append_field(Value::Array(children))
            .build()
            .expect("a menu node");
        Value::Structure(structure)
    }
}

type Layout = (i32, HashMap<String, OwnedValue>, Vec<OwnedValue>);

#[interface(name = "com.canonical.dbusmenu")]
impl Menu {
    fn get_layout(
        &self,
        parent_id: i32,
        recursion_depth: i32,
        property_names: Vec<String>,
    ) -> zbus::fdo::Result<(u32, Layout)> {
        self.state
            .calls
            .push(format!("GetLayout {parent_id} {recursion_depth}"));
        let parent = entry(parent_id).ok_or_else(|| zbus::fdo::Error::InvalidArgs(format!("no entry {parent_id}")))?;
        let revision = self.state.menu.lock().unwrap().0;
        let mut children = Vec::new();
        if recursion_depth != 0 {
            for child in parent.children.iter().filter_map(|id| entry(*id)) {
                let node = self.node(child, recursion_depth - 1, &property_names);
                children.push(OwnedValue::try_from(node).expect("a menu node"));
            }
        }
        Ok((
            revision,
            (parent.id, self.owned_properties(parent, &property_names), children),
        ))
    }

    fn get_group_properties(
        &self,
        ids: Vec<i32>,
        property_names: Vec<String>,
    ) -> Vec<(i32, HashMap<String, OwnedValue>)> {
        ENTRIES
            .iter()
            .filter(|entry| ids.is_empty() || ids.contains(&entry.id))
            .map(|entry| (entry.id, self.owned_properties(entry, &property_names)))
            .collect()
    }

    fn get_property(&self, id: i32, name: String) -> zbus::fdo::Result<OwnedValue> {
        let entry = entry(id).ok_or_else(|| zbus::fdo::Error::InvalidArgs(format!("no entry {id}")))?;
        self.owned_properties(entry, std::slice::from_ref(&name))
            .remove(&name)
            .ok_or_else(|| zbus::fdo::Error::InvalidArgs(format!("no property {name}")))
    }

    fn event(&self, id: i32, event_id: String, _data: OwnedValue, _timestamp: u32) {
        self.state.calls.push(format!("Event {id} {event_id}"));
    }

    fn event_group(&self, events: Vec<(i32, String, OwnedValue, u32)>) -> Vec<i32> {
        let mut unknown = Vec::new();
        for (id, event_id, _, _) in events {
            if entry(id).is_some() {
                self.state.calls.push(format!("Event {id} {event_id}"));
            } else {
                unknown.push(id);
            }
        }
        unknown
    }

    fn about_to_show(&self, id: i32) -> bool {
        self.state.calls.push(format!("AboutToShow {id}"));
        false
    }

    fn about_to_show_group(&self, ids: Vec<i32>) -> (Vec<i32>, Vec<i32>) {
        let mut unknown = Vec::new();
        for id in ids {
            self.state.calls.push(format!("AboutToShow {id}"));
            if entry(id).is_none() {
                unknown.push(id);
            }
        }
        (Vec::new(), unknown)
    }

    #[zbus(property)]
    fn version(&self) -> u32 {
        3
    }

    #[zbus(property)]
    fn text_direction(&self) -> String {
        "ltr".to_owned()
    }

    #[zbus(property)]
    fn status(&self) -> String {
        "normal".to_owned()
    }

    #[zbus(property)]
    fn icon_theme_path(&self) -> Vec<String> {
        Vec::new()
    }

    #[zbus(signal)]
    async fn layout_updated(emitter: &SignalEmitter<'_>, revision: u32, parent: i32) -> zbus::Result<()>;
}
