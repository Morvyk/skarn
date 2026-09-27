//! `FakeSniItem` against an in-process watcher and host on a private session bus.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use futures_util::StreamExt;
use skarn_testkit::sni::{MENU_PATH, PIXMAP_SIDE, WATCHER, WATCHER_PATH};
use skarn_testkit::{FakeSniItem, PATIENCE, PrivateBus, SniIcon, SniOptions, SniRegistration};
use zbus::Proxy;
use zbus::interface;
use zbus::message::Header;
use zbus::zvariant::{OwnedObjectPath, OwnedValue, Structure};

/// A watcher that records who registered what.
struct Watcher {
    registered: Arc<Mutex<Vec<(String, String)>>>,
}

#[interface(name = "org.kde.StatusNotifierWatcher")]
impl Watcher {
    fn register_status_notifier_item(&self, #[zbus(header)] header: Header<'_>, service: String) {
        let sender = header.sender().map(|sender| sender.to_string()).unwrap_or_default();
        self.registered.lock().unwrap().push((sender, service));
    }

    fn register_status_notifier_host(&self, _service: String) {}

    #[zbus(property)]
    fn is_status_notifier_host_registered(&self) -> bool {
        true
    }

    #[zbus(property)]
    fn protocol_version(&self) -> i32 {
        0
    }
}

async fn watcher(bus: &PrivateBus) -> (zbus::Connection, Arc<Mutex<Vec<(String, String)>>>) {
    let registered = Arc::new(Mutex::new(Vec::new()));
    let connection = zbus::connection::Builder::address(bus.address())
        .unwrap()
        .name(WATCHER)
        .unwrap()
        .serve_at(
            WATCHER_PATH,
            Watcher {
                registered: registered.clone(),
            },
        )
        .unwrap()
        .build()
        .await
        .unwrap();
    (connection, registered)
}

async fn wait_registered(registered: &Arc<Mutex<Vec<(String, String)>>>, count: usize) -> Vec<(String, String)> {
    tokio::time::timeout(PATIENCE, async {
        loop {
            let now = registered.lock().unwrap().clone();
            if now.len() >= count {
                return now;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("no registration")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_item_registers_by_name_and_records_its_calls() {
    let Ok(bus) = PrivateBus::session() else {
        return;
    };
    let (_watcher, registered) = watcher(&bus).await;
    let item = FakeSniItem::start(
        bus.address(),
        SniOptions {
            icon: SniIcon::Pixmap([255, 0, 0]),
            ..SniOptions::default()
        },
    );
    let registrations = wait_registered(&registered, 1).await;
    assert_eq!(registrations[0].1, item.service_name());
    assert!(
        item.service_name()
            .starts_with(&format!("org.kde.StatusNotifierItem-{}-", std::process::id()))
    );

    let host = bus.connect().await;
    // A host reads the properties again after each `New*` signal, which carries no value: no
    // property cache.
    let proxy: Proxy<'_> = zbus::proxy::Builder::new(&host)
        .destination(item.service_name().to_owned())
        .unwrap()
        .path(item.path().to_owned())
        .unwrap()
        .interface("org.kde.StatusNotifierItem")
        .unwrap()
        .cache_properties(zbus::proxy::CacheProperties::No)
        .build()
        .await
        .unwrap();
    let id: String = proxy.get_property("Id").await.unwrap();
    assert_eq!(id, "fixture-tray");
    let status: String = proxy.get_property("Status").await.unwrap();
    assert_eq!(status, "Active");
    let pixmaps: Vec<(i32, i32, Vec<u8>)> = proxy.get_property("IconPixmap").await.unwrap();
    assert_eq!((pixmaps[0].0, pixmaps[0].1), (PIXMAP_SIDE, PIXMAP_SIDE));
    assert_eq!(&pixmaps[0].2[..4], &[255, 255, 0, 0], "ARGB32 in network order");
    let menu: OwnedObjectPath = proxy.get_property("Menu").await.unwrap();
    assert_eq!(menu.as_str(), MENU_PATH);
    let tooltip: ToolTip = proxy.get_property("ToolTip").await.unwrap();
    assert_eq!(tooltip.2, "Fixture Tray");

    let () = proxy.call("ProvideXdgActivationToken", &("token-1",)).await.unwrap();
    let () = proxy.call("Activate", &(10i32, 20i32)).await.unwrap();
    let () = proxy.call("SecondaryActivate", &(1i32, 2i32)).await.unwrap();
    let () = proxy.call("ContextMenu", &(3i32, 4i32)).await.unwrap();
    let () = proxy.call("Scroll", &(-120i32, "vertical")).await.unwrap();
    assert_eq!(
        item.calls(),
        [
            "ProvideXdgActivationToken token-1",
            "Activate 10 20",
            "SecondaryActivate 1 2",
            "ContextMenu 3 4",
            "Scroll -120 vertical"
        ]
    );

    // Status and icon changes come with their signals.
    let mut statuses = proxy.receive_signal("NewStatus").await.unwrap();
    let mut icons = proxy.receive_signal("NewIcon").await.unwrap();
    let item = tokio::task::spawn_blocking(move || {
        item.set_status("NeedsAttention");
        item.set_icon(SniIcon::Name("dialog-warning".into()));
        item
    })
    .await
    .unwrap();
    let message = tokio::time::timeout(PATIENCE, statuses.next()).await.unwrap().unwrap();
    let status: String = message.body().deserialize().unwrap();
    assert_eq!(status, "NeedsAttention");
    tokio::time::timeout(PATIENCE, icons.next()).await.unwrap().unwrap();
    let name: String = proxy.get_property("IconName").await.unwrap();
    assert_eq!(name, "dialog-warning");
    drop(item);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_item_registers_by_path_on_its_unique_name() {
    let Ok(bus) = PrivateBus::session() else {
        return;
    };
    let (_watcher, registered) = watcher(&bus).await;
    let item = FakeSniItem::start(
        bus.address(),
        SniOptions {
            registration: SniRegistration::ByPath,
            ..SniOptions::default()
        },
    );
    let registrations = wait_registered(&registered, 1).await;
    // The watcher sees the path, from the item's unique name.
    assert_eq!(registrations[0].1, item.path());
    assert_eq!(registrations[0].0, item.service_name());
    assert!(item.service_name().starts_with(':'));
    assert!(item.path().starts_with("/org/ayatana/NotificationItem/"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_item_registers_again_with_a_new_watcher() {
    let Ok(bus) = PrivateBus::session() else {
        return;
    };
    // No watcher yet: the item waits for one.
    let item = FakeSniItem::start(bus.address(), SniOptions::default());
    assert_eq!(item.registrations(), 0);
    let (first, registered) = watcher(&bus).await;
    wait_registered(&registered, 1).await;
    drop(first);
    let (_second, registered) = watcher(&bus).await;
    let registrations = wait_registered(&registered, 1).await;
    assert_eq!(registrations[0].1, item.service_name());
    let item = tokio::task::spawn_blocking(move || {
        item.wait_registrations(2);
        item
    })
    .await
    .unwrap();
    // It goes away as an application that quits.
    let mut item = item;
    let dbus = zbus::fdo::DBusProxy::new(&bus.connect().await).await.unwrap();
    let name = zbus::names::BusName::try_from(item.service_name().to_owned()).unwrap();
    assert!(dbus.name_has_owner(name.clone()).await.unwrap());
    tokio::task::spawn_blocking(move || item.unregister()).await.unwrap();
    assert!(!dbus.name_has_owner(name).await.unwrap());
}

/// `ToolTip`: icon name, pixmaps, title, text.
type ToolTip = (String, Vec<(i32, i32, Vec<u8>)>, String, String);

/// A menu node as dbusmenu sends it: `(ia{sv}av)`.
type Node = (i32, HashMap<String, OwnedValue>, Vec<OwnedValue>);

fn label(properties: &HashMap<String, OwnedValue>) -> Option<String> {
    properties
        .get("label")
        .and_then(|value| String::try_from(value.try_clone().unwrap()).ok())
}

/// The children of a nested node: their ids and properties.
fn children(values: &[OwnedValue]) -> Vec<(i32, HashMap<String, OwnedValue>, Vec<OwnedValue>)> {
    values
        .iter()
        .map(|value| {
            let structure = Structure::try_from(value.try_clone().unwrap()).unwrap();
            <(i32, HashMap<String, OwnedValue>, Vec<OwnedValue>)>::try_from(structure).unwrap()
        })
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_menu_has_every_kind_of_entry() {
    let Ok(bus) = PrivateBus::session() else {
        return;
    };
    let item = FakeSniItem::start(bus.address(), SniOptions::default());
    let host = bus.connect().await;
    let menu = Proxy::new(
        &host,
        item.service_name().to_owned(),
        MENU_PATH,
        "com.canonical.dbusmenu",
    )
    .await
    .unwrap();
    let (revision, (root, root_properties, top)): (u32, Node) = menu
        .call("GetLayout", &(0i32, -1i32, Vec::<String>::new()))
        .await
        .unwrap();
    assert_eq!(revision, 1);
    assert_eq!(root, 0);
    assert!(root_properties.contains_key("children-display"));
    let top = children(&top);
    let ids: Vec<i32> = top.iter().map(|node| node.0).collect();
    assert_eq!(ids, [1, 2, 3, 7]);
    assert_eq!(label(&top[0].1).as_deref(), Some("Open"));
    assert_eq!(
        String::try_from(top[1].1["type"].try_clone().unwrap()).unwrap(),
        "separator"
    );
    assert_eq!(label(&top[3].1).as_deref(), Some("_Quit"));
    let more = children(&top[2].2);
    let labels: Vec<_> = more.iter().map(|node| label(&node.1).unwrap()).collect();
    assert_eq!(labels, ["Check", "Radio A", "Radio B"]);
    let toggle = |node: &(i32, HashMap<String, OwnedValue>, Vec<OwnedValue>)| {
        (
            String::try_from(node.1["toggle-type"].try_clone().unwrap()).unwrap(),
            i32::try_from(node.1["toggle-state"].try_clone().unwrap()).unwrap(),
        )
    };
    assert_eq!(toggle(&more[0]), ("checkmark".to_owned(), 1));
    assert_eq!(toggle(&more[1]), ("radio".to_owned(), 1));
    assert_eq!(toggle(&more[2]), ("radio".to_owned(), 0));

    // A depth of one leaves the submenu's children out.
    let (_, (_, _, shallow)): (u32, Node) = menu
        .call("GetLayout", &(0i32, 1i32, vec!["label".to_owned()]))
        .await
        .unwrap();
    let shallow = children(&shallow);
    assert!(shallow[2].2.is_empty());
    assert!(shallow[1].1.is_empty(), "only the label was asked for");

    let groups: Vec<(i32, HashMap<String, OwnedValue>)> = menu
        .call("GetGroupProperties", &(vec![1i32, 4], Vec::<String>::new()))
        .await
        .unwrap();
    assert_eq!(groups.len(), 2);

    let _: bool = menu.call("AboutToShow", &(3i32,)).await.unwrap();
    let data = zbus::zvariant::Value::from("");
    let () = menu.call("Event", &(1i32, "clicked", data, 0u32)).await.unwrap();
    assert_eq!(
        item.calls(),
        ["GetLayout 0 -1", "GetLayout 0 1", "AboutToShow 3", "Event 1 clicked"]
    );

    // A change while open.
    let mut updates = menu.receive_signal("LayoutUpdated").await.unwrap();
    let item = tokio::task::spawn_blocking(move || {
        item.toggle_check();
        item
    })
    .await
    .unwrap();
    let message = tokio::time::timeout(PATIENCE, updates.next()).await.unwrap().unwrap();
    let (revision, parent): (u32, i32) = message.body().deserialize().unwrap();
    assert_eq!((revision, parent), (2, 0));
    let checked: OwnedValue = menu.call("GetProperty", &(4i32, "toggle-state")).await.unwrap();
    assert_eq!(i32::try_from(checked).unwrap(), 0);
    drop(item);
}
