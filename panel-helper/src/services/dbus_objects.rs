//! What the network and Bluetooth services share (05 §2.1): a cache of a daemon's objects, kept
//! current from its ObjectManager and `PropertiesChanged` signals, and whether the daemon is on
//! the bus at all.
//!
//! NetworkManager serves an ObjectManager at `/org/freedesktop` and BlueZ one at `/`; both announce
//! every object with its interfaces and properties in one `GetManagedObjects` call and every
//! change after that as a signal. One signal stream per daemon keeps the cache current, instead of
//! a proxy and a property cache per object.
//!
//! * [`ObjectCache`] is plain data with a pure [`ObjectCache::apply`]: the models of the two
//!   services read it and are tested without a bus.
//! * [`ObjectWatcher`] feeds one from a connection: it subscribes first, then loads, so a change
//!   that lands in between is replayed after the load (a replay converges: the signals are in
//!   order and the last one wins). In order they are because they come from one stream: an
//!   object's arrival and the change that follows it must not be read from two.
//! * [`presence`] and [`owner_changes`] say whether the daemon is installed and running, without
//!   polling and without ever starting it (05 ND2, §4.3).

use std::collections::{BTreeMap, HashMap};

use futures_util::StreamExt;
use futures_util::stream::BoxStream;
use skarn_panel_proto::common::Unavailable;
use zbus::fdo::{DBusProxy, ObjectManagerProxy};
use zbus::message::Type as MessageType;
use zbus::zvariant::{OwnedObjectPath, OwnedValue};
use zbus::{Connection, MatchRule, MessageStream};

/// An interface's properties, by name.
pub type Properties = HashMap<String, OwnedValue>;

/// An object's interfaces, by name.
pub type Interfaces = HashMap<String, Properties>;

/// The standard interface every object's properties travel on.
pub const PROPERTIES: &str = "org.freedesktop.DBus.Properties";

/// One change of the daemon's objects, as the bus delivered it.
#[derive(Clone, Debug)]
pub enum Change {
    /// `InterfacesAdded`: the object gained these interfaces (it is new when it had none).
    Added {
        path: OwnedObjectPath,
        interfaces: Interfaces,
    },
    /// `InterfacesRemoved`: the object lost these interfaces (it is gone when none are left).
    Removed {
        path: OwnedObjectPath,
        interfaces: Vec<String>,
    },
    /// `PropertiesChanged`: `changed` are the new values, `invalidated` the names whose value must
    /// be read again (the cache forgets them rather than keep a stale value).
    Properties {
        path: OwnedObjectPath,
        interface: String,
        changed: Properties,
        invalidated: Vec<String>,
    },
}

impl Change {
    /// The object it is about.
    pub fn path(&self) -> &OwnedObjectPath {
        match self {
            Change::Added { path, .. } | Change::Removed { path, .. } | Change::Properties { path, .. } => path,
        }
    }
}

/// The daemon's objects: path -> interface -> property -> value.
#[derive(Clone, Debug, Default)]
pub struct ObjectCache {
    objects: BTreeMap<String, Interfaces>,
}

impl ObjectCache {
    pub fn new() -> ObjectCache {
        ObjectCache::default()
    }

    /// Replaces everything with `managed` (a `GetManagedObjects` answer).
    pub fn load(&mut self, managed: impl IntoIterator<Item = (OwnedObjectPath, Interfaces)>) {
        self.objects = managed
            .into_iter()
            .map(|(path, interfaces)| (path.to_string(), interfaces))
            .collect();
    }

    /// Forgets everything (the daemon went away).
    pub fn clear(&mut self) {
        self.objects.clear();
    }

    pub fn is_empty(&self) -> bool {
        self.objects.is_empty()
    }

    /// Applies one change. Properties of an object or an interface the cache does not know are
    /// ignored: they belong to something the daemon has not announced (or has removed already),
    /// and a later `InterfacesAdded` brings the whole object.
    pub fn apply(&mut self, change: Change) {
        match change {
            Change::Added { path, interfaces } => {
                let object = self.objects.entry(path.to_string()).or_default();
                for (name, properties) in interfaces {
                    object.entry(name).or_default().extend(properties);
                }
            }
            Change::Removed { path, interfaces } => {
                if let Some(object) = self.objects.get_mut(path.as_str()) {
                    for name in interfaces {
                        object.remove(&name);
                    }
                    if object.is_empty() {
                        self.objects.remove(path.as_str());
                    }
                }
            }
            Change::Properties {
                path,
                interface,
                changed,
                invalidated,
            } => {
                let Some(properties) = self
                    .objects
                    .get_mut(path.as_str())
                    .and_then(|object| object.get_mut(&interface))
                else {
                    return;
                };
                for name in invalidated {
                    properties.remove(&name);
                }
                properties.extend(changed);
            }
        }
    }

    /// Every object, in path order.
    pub fn objects(&self) -> impl Iterator<Item = (&str, &Interfaces)> {
        self.objects
            .iter()
            .map(|(path, interfaces)| (path.as_str(), interfaces))
    }

    /// The objects that have `interface`, in path order, with its properties.
    pub fn with_interface<'a>(&'a self, interface: &'a str) -> impl Iterator<Item = (&'a str, &'a Properties)> + 'a {
        self.objects
            .iter()
            .filter_map(move |(path, object)| Some((path.as_str(), object.get(interface)?)))
    }

    /// The properties of `interface` on `path`.
    pub fn interface(&self, path: &str, interface: &str) -> Option<&Properties> {
        self.objects.get(path)?.get(interface)
    }

    /// One property.
    pub fn property(&self, path: &str, interface: &str, name: &str) -> Option<&OwnedValue> {
        self.interface(path, interface)?.get(name)
    }

    /// Whether `path` is known.
    pub fn contains(&self, path: &str) -> bool {
        self.objects.contains_key(path)
    }
}

/// A property as the type `T` it is declared as; `None` when it is absent or of another type, so
/// a daemon of another version never panics a model (05 §4.3).
pub fn get<T>(properties: &Properties, name: &str) -> Option<T>
where
    T: TryFrom<OwnedValue>,
{
    properties.get(name)?.try_clone().ok()?.try_into().ok()
}

/// Where the daemon stands on the bus.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Presence {
    Running,
    /// The name is activatable (installed) but nobody owns it.
    NotRunning,
    /// Neither owned nor activatable.
    NotInstalled,
}

impl Presence {
    /// The state a service reports for a daemon that is not running, `None` when it is.
    pub fn unavailable(self) -> Option<Unavailable> {
        match self {
            Presence::Running => None,
            Presence::NotRunning => Some(Unavailable::NotRunning),
            Presence::NotInstalled => Some(Unavailable::NotInstalled),
        }
    }
}

/// Whether `name` is on the bus: `NameHasOwner`, and when it is not, whether `ListActivatableNames`
/// has it. Read-only: nothing is started (`StartServiceByName` is never called).
pub async fn presence(bus: &Connection, name: &str) -> zbus::Result<Presence> {
    let dbus = DBusProxy::new(bus).await?;
    let bus_name = zbus::names::BusName::try_from(name)?;
    if dbus.name_has_owner(bus_name).await? {
        return Ok(Presence::Running);
    }
    let activatable = dbus.list_activatable_names().await?;
    Ok(if activatable.iter().any(|candidate| candidate.as_str() == name) {
        Presence::NotRunning
    } else {
        Presence::NotInstalled
    })
}

/// `true` each time `name` gains an owner and `false` each time it loses its last one: the daemon
/// started or stopped. Subscribed before the call returns, so a [`presence`] taken after it misses
/// nothing.
pub async fn owner_changes(bus: &Connection, name: &'static str) -> zbus::Result<BoxStream<'static, bool>> {
    let dbus = DBusProxy::new(bus).await?;
    let stream = dbus.receive_name_owner_changed_with_args(&[(0, name)]).await?;
    Ok(stream
        .filter_map(|signal| async move { signal.args().ok().map(|args| args.new_owner().is_some()) })
        .boxed())
}

/// A daemon's objects and the signals that keep them current.
pub struct ObjectWatcher {
    cache: ObjectCache,
    changes: BoxStream<'static, Change>,
}

impl ObjectWatcher {
    /// Subscribes to the ObjectManager signals at `root` and the `PropertiesChanged` signals
    /// beneath `namespace` that `name`'s owner sends, then loads `root`'s `GetManagedObjects`.
    /// `namespace` is `root` or beneath it.
    ///
    /// The two kinds of signal come from one stream, of everything the owner signals at `root`
    /// and beneath, and are picked out of it here. A stream for each, merged, hands them out in
    /// turns rather than in the order they came: a device's access points, told right after the
    /// device itself, were then a change of an object the cache had not heard of, which it
    /// ignores, and the device stayed without them.
    pub async fn start(
        bus: &Connection,
        name: &'static str,
        root: &str,
        namespace: &str,
    ) -> zbus::Result<ObjectWatcher> {
        let manager_rule = MatchRule::builder()
            .msg_type(MessageType::Signal)
            .sender(name)?
            .interface("org.freedesktop.DBus.ObjectManager")?
            .path(root)?
            .build()
            .into_owned();
        let properties_rule = MatchRule::builder()
            .msg_type(MessageType::Signal)
            .sender(name)?
            .interface(PROPERTIES)?
            .member("PropertiesChanged")?
            .path_namespace(namespace)?
            .build()
            .into_owned();
        let everything = MatchRule::builder()
            .msg_type(MessageType::Signal)
            .sender(name)?
            .path_namespace(root)?
            .build();
        let changes = MessageStream::for_match_rule(everything, bus, None)
            .await?
            .filter_map(move |message| {
                let change = message.ok().and_then(|message| {
                    let wanted = [&manager_rule, &properties_rule]
                        .into_iter()
                        .any(|rule| rule.matches(&message).unwrap_or(false));
                    wanted.then(|| change_of(&message)).flatten()
                });
                async move { change }
            })
            .boxed();

        let proxy = ObjectManagerProxy::builder(bus)
            .destination(name)?
            .path(root)?
            .build()
            .await?;
        let managed = proxy.get_managed_objects().await?;
        let mut cache = ObjectCache::new();
        cache.load(managed.into_iter().map(|(path, interfaces)| {
            let interfaces = interfaces
                .into_iter()
                .map(|(name, properties)| (name.to_string(), properties))
                .collect();
            (path, interfaces)
        }));
        Ok(ObjectWatcher { cache, changes })
    }

    pub fn cache(&self) -> &ObjectCache {
        &self.cache
    }

    /// Applies the next change to the cache and returns it; `None` when the stream ended (the bus
    /// connection closed).
    pub async fn next(&mut self) -> Option<Change> {
        let change = self.changes.next().await?;
        self.cache.apply(change.clone());
        Some(change)
    }
}

/// The change a signal message announces; `None` for anything else, or a body of another shape.
fn change_of(message: &zbus::Message) -> Option<Change> {
    let header = message.header();
    let member = header.member()?.as_str();
    let body = message.body();
    match member {
        "InterfacesAdded" => {
            let (path, interfaces): (OwnedObjectPath, HashMap<String, Properties>) = body.deserialize().ok()?;
            Some(Change::Added { path, interfaces })
        }
        "InterfacesRemoved" => {
            let (path, interfaces): (OwnedObjectPath, Vec<String>) = body.deserialize().ok()?;
            Some(Change::Removed { path, interfaces })
        }
        "PropertiesChanged" => {
            let path = OwnedObjectPath::from(header.path()?.to_owned());
            let (interface, changed, invalidated): (String, Properties, Vec<String>) = body.deserialize().ok()?;
            Some(Change::Properties {
                path,
                interface,
                changed,
                invalidated,
            })
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use zbus::zvariant::{ObjectPath, Value};

    use super::*;

    fn path(path: &str) -> OwnedObjectPath {
        ObjectPath::try_from(path.to_owned()).unwrap().into()
    }

    fn value<'a>(value: impl Into<Value<'a>>) -> OwnedValue {
        value.into().try_to_owned().unwrap()
    }

    fn device(path_: &str, powered: bool) -> Change {
        Change::Added {
            path: path(path_),
            interfaces: HashMap::from([(
                "org.bluez.Device1".to_owned(),
                Properties::from([
                    ("Alias".to_owned(), value("Kitchen")),
                    ("Connected".to_owned(), value(powered)),
                ]),
            )]),
        }
    }

    #[test]
    fn objects_are_added_changed_and_removed() {
        let mut cache = ObjectCache::new();
        cache.apply(device("/org/bluez/hci0/dev_A", false));
        cache.apply(device("/org/bluez/hci0/dev_B", true));
        assert!(cache.contains("/org/bluez/hci0/dev_A"));
        let connected = |cache: &ObjectCache, path: &str| {
            get::<bool>(cache.interface(path, "org.bluez.Device1").unwrap(), "Connected")
        };
        assert_eq!(connected(&cache, "/org/bluez/hci0/dev_A"), Some(false));

        cache.apply(Change::Properties {
            path: path("/org/bluez/hci0/dev_A"),
            interface: "org.bluez.Device1".into(),
            changed: Properties::from([("Connected".to_owned(), value(true))]),
            invalidated: vec!["Alias".into()],
        });
        assert_eq!(connected(&cache, "/org/bluez/hci0/dev_A"), Some(true));
        assert_eq!(
            cache.property("/org/bluez/hci0/dev_A", "org.bluez.Device1", "Alias"),
            None,
            "an invalidated property is forgotten, not kept stale"
        );
        assert_eq!(
            get::<String>(
                cache.interface("/org/bluez/hci0/dev_B", "org.bluez.Device1").unwrap(),
                "Alias"
            )
            .as_deref(),
            Some("Kitchen")
        );

        // An object that loses only some interfaces stays; one that loses all of them goes.
        cache.apply(Change::Added {
            path: path("/org/bluez/hci0/dev_B"),
            interfaces: HashMap::from([("org.bluez.Battery1".to_owned(), Properties::new())]),
        });
        cache.apply(Change::Removed {
            path: path("/org/bluez/hci0/dev_B"),
            interfaces: vec!["org.bluez.Battery1".into()],
        });
        assert!(cache.contains("/org/bluez/hci0/dev_B"));
        cache.apply(Change::Removed {
            path: path("/org/bluez/hci0/dev_B"),
            interfaces: vec!["org.bluez.Device1".into()],
        });
        assert!(!cache.contains("/org/bluez/hci0/dev_B"));
        assert_eq!(cache.with_interface("org.bluez.Device1").count(), 1);
    }

    #[test]
    fn a_change_to_something_unknown_is_ignored() {
        let mut cache = ObjectCache::new();
        cache.apply(Change::Properties {
            path: path("/nowhere"),
            interface: "x.Y".into(),
            changed: Properties::from([("A".to_owned(), value(1u32))]),
            invalidated: Vec::new(),
        });
        cache.apply(Change::Removed {
            path: path("/nowhere"),
            interfaces: vec!["x.Y".into()],
        });
        assert!(cache.is_empty());
        cache.apply(device("/a", true));
        cache.apply(Change::Properties {
            path: path("/a"),
            interface: "another.Interface".into(),
            changed: Properties::from([("A".to_owned(), value(1u32))]),
            invalidated: Vec::new(),
        });
        assert!(cache.interface("/a", "another.Interface").is_none());
    }

    #[test]
    fn a_property_of_another_type_reads_as_absent() {
        let properties = Properties::from([("Strength".to_owned(), value(77u8)), ("Name".to_owned(), value("x"))]);
        assert_eq!(get::<u8>(&properties, "Strength"), Some(77));
        assert_eq!(get::<String>(&properties, "Strength"), None);
        assert_eq!(get::<u8>(&properties, "Missing"), None);
    }

    #[test]
    fn load_replaces_and_clear_empties() {
        let mut cache = ObjectCache::new();
        cache.apply(device("/a", true));
        cache.load([(path("/b"), Interfaces::from([("x.Y".to_owned(), Properties::new())]))]);
        assert!(!cache.contains("/a") && cache.contains("/b"));
        cache.clear();
        assert!(cache.is_empty());
    }

    #[test]
    fn a_running_daemon_is_not_unavailable() {
        assert_eq!(Presence::Running.unavailable(), None);
        assert_eq!(Presence::NotRunning.unavailable(), Some(Unavailable::NotRunning));
        assert_eq!(Presence::NotInstalled.unavailable(), Some(Unavailable::NotInstalled));
    }
}
