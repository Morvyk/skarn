//! The shared object cache against a daemon of its own on a private system bus (05 §2.1): an
//! ObjectManager at `/` with objects that come, change and go, as NetworkManager's and BlueZ's do.
//! No real bus is reachable from here: the bus is `PrivateBus::system()` and the daemon is a few
//! lines of zbus.

use std::time::Duration;

use futures_util::StreamExt;
use skarn_panel_helper::services::dbus_objects::{Change, ObjectWatcher, Presence, get, owner_changes, presence};
use skarn_testkit::PrivateBus;
use zbus::connection::Builder;
use zbus::fdo::ObjectManager;
use zbus::interface;

const NAME: &str = "org.skarn.test.Daemon";
const INTERFACE: &str = "org.skarn.test.Thing";
const PATIENCE: Duration = Duration::from_secs(10);

struct Thing {
    alias: String,
}

#[interface(name = "org.skarn.test.Thing")]
impl Thing {
    #[zbus(property)]
    fn alias(&self) -> String {
        self.alias.clone()
    }
}

async fn connect(address: &str) -> zbus::Connection {
    Builder::address(address).unwrap().build().await.unwrap()
}

/// The daemon: `/org/skarn/test/A` exists from the start.
async fn daemon(address: &str) -> zbus::Connection {
    Builder::address(address)
        .unwrap()
        .name(NAME)
        .unwrap()
        .serve_at("/", ObjectManager)
        .unwrap()
        .serve_at("/org/skarn/test/A", Thing { alias: "first".into() })
        .unwrap()
        .build()
        .await
        .unwrap()
}

async fn next(watcher: &mut ObjectWatcher) -> Change {
    tokio::time::timeout(PATIENCE, watcher.next())
        .await
        .expect("a change within the patience")
        .expect("the stream is open")
}

#[tokio::test]
async fn the_cache_follows_a_daemons_objects() {
    let Ok(bus) = PrivateBus::system() else { return };
    let daemon = daemon(bus.address()).await;
    let client = connect(bus.address()).await;

    let mut watcher = ObjectWatcher::start(&client, NAME, "/", "/org/skarn/test")
        .await
        .unwrap();
    let alias =
        |watcher: &ObjectWatcher, path: &str| get::<String>(watcher.cache().interface(path, INTERFACE)?, "Alias");
    assert_eq!(alias(&watcher, "/org/skarn/test/A").as_deref(), Some("first"), "loaded");

    // A new object: InterfacesAdded.
    daemon
        .object_server()
        .at("/org/skarn/test/B", Thing { alias: "second".into() })
        .await
        .unwrap();
    let Change::Added { path, .. } = next(&mut watcher).await else {
        panic!("InterfacesAdded comes first");
    };
    assert_eq!(path.as_str(), "/org/skarn/test/B");
    assert_eq!(alias(&watcher, "/org/skarn/test/B").as_deref(), Some("second"));

    // A property change: PropertiesChanged, applied to the cache.
    let iface = daemon
        .object_server()
        .interface::<_, Thing>("/org/skarn/test/A")
        .await
        .unwrap();
    iface.get_mut().await.alias = "renamed".into();
    iface.get().await.alias_changed(iface.signal_emitter()).await.unwrap();
    let Change::Properties { path, interface, .. } = next(&mut watcher).await else {
        panic!("PropertiesChanged follows");
    };
    assert_eq!((path.as_str(), interface.as_str()), ("/org/skarn/test/A", INTERFACE));
    assert_eq!(alias(&watcher, "/org/skarn/test/A").as_deref(), Some("renamed"));

    // An object that goes: InterfacesRemoved.
    daemon
        .object_server()
        .remove::<Thing, _>("/org/skarn/test/B")
        .await
        .unwrap();
    let Change::Removed { path, .. } = next(&mut watcher).await else {
        panic!("InterfacesRemoved follows");
    };
    assert_eq!(path.as_str(), "/org/skarn/test/B");
    assert!(!watcher.cache().contains("/org/skarn/test/B"));
    assert_eq!(watcher.cache().with_interface(INTERFACE).count(), 1);
}

/// A daemon that is not there is `NotInstalled` (nothing owns or can activate it); one that is
/// there is `Running`, and its name changing hands is seen as a stop and a start, with no polling.
#[tokio::test]
async fn presence_follows_the_name() {
    let Ok(bus) = PrivateBus::system() else { return };
    let client = connect(bus.address()).await;
    assert_eq!(presence(&client, NAME).await.unwrap(), Presence::NotInstalled);

    let mut changes = owner_changes(&client, NAME).await.unwrap();
    let daemon = daemon(bus.address()).await;
    assert_eq!(presence(&client, NAME).await.unwrap(), Presence::Running);
    assert_eq!(
        tokio::time::timeout(PATIENCE, changes.next()).await.unwrap(),
        Some(true)
    );

    daemon.release_name(NAME).await.unwrap();
    assert_eq!(
        tokio::time::timeout(PATIENCE, changes.next()).await.unwrap(),
        Some(false)
    );
    assert_eq!(presence(&client, NAME).await.unwrap(), Presence::NotInstalled);
}
