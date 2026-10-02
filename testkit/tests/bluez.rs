//! `FakeBluez` against an in-process client on a private system bus: the fidelity checks of
//! 05 §5.3 (names, session counting, errors) and the pairing scripts.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::StreamExt;
use skarn_testkit::bluez::{adapter_path, device_path, NAME};
use skarn_testkit::{AdapterSpec, DeviceSpec, FakeBluez, PairScript, PrivateBus, PATIENCE};
use tokio::sync::Notify;
use zbus::zvariant::{ObjectPath, OwnedObjectPath, OwnedValue};
use zbus::{interface, Connection, Proxy};

const HCI: &str = "hci0";
const NAMED: &str = "AA:BB:CC:00:00:01";
const UNNAMED: &str = "AA:BB:CC:00:00:02";

async fn proxy<'a>(connection: &Connection, path: &str, interface: &'static str) -> Proxy<'a> {
    Proxy::new(connection, NAME, path.to_owned(), interface).await.unwrap()
}

fn fake(bus: &PrivateBus) -> FakeBluez {
    let bluez = FakeBluez::start(bus.address());
    bluez.add_adapter(AdapterSpec::new(HCI));
    bluez.add_device(DeviceSpec::new(HCI, NAMED).name("Speaker").rssi(-60));
    bluez.add_device(DeviceSpec::new(HCI, UNNAMED));
    bluez
}

fn is_error<T: std::fmt::Debug>(result: &zbus::Result<T>, wanted: &str) -> bool {
    matches!(result, Err(zbus::Error::MethodError(name, ..)) if name.as_str() == wanted)
}

/// What the test's agent answers, and what it was asked.
#[derive(Default)]
struct AgentLog {
    calls: Mutex<Vec<String>>,
    reject: AtomicBool,
    release: Notify,
    hold: AtomicBool,
}

struct TestAgent(Arc<AgentLog>);

impl TestAgent {
    async fn wait(&self) {
        if self.0.hold.load(Ordering::SeqCst) {
            self.0.release.notified().await;
        }
    }

    fn verdict(&self) -> zbus::fdo::Result<()> {
        if self.0.reject.load(Ordering::SeqCst) {
            Err(zbus::fdo::Error::Failed("rejected".into()))
        } else {
            Ok(())
        }
    }
}

#[interface(name = "org.bluez.Agent1")]
impl TestAgent {
    async fn request_confirmation(&self, device: OwnedObjectPath, _passkey: u32) -> zbus::fdo::Result<()> {
        self.0
            .calls
            .lock()
            .unwrap()
            .push(format!("RequestConfirmation {}", device.as_str()));
        self.wait().await;
        self.verdict()
    }

    async fn request_passkey(&self, _device: OwnedObjectPath) -> zbus::fdo::Result<u32> {
        self.0.calls.lock().unwrap().push("RequestPasskey".into());
        self.wait().await;
        Ok(123456)
    }

    async fn display_passkey(&self, _device: OwnedObjectPath, _passkey: u32, entered: u16) {
        self.0.calls.lock().unwrap().push(format!("DisplayPasskey {entered}"));
    }

    async fn cancel(&self) {
        self.0.calls.lock().unwrap().push("Cancel".into());
        self.0.release.notify_waiters();
    }
}

async fn register_agent(connection: &Connection, capability: &str) -> (Arc<AgentLog>, zbus::Result<()>) {
    let log = Arc::new(AgentLog::default());
    connection
        .object_server()
        .at("/test/agent", TestAgent(log.clone()))
        .await
        .unwrap();
    let manager = proxy(connection, "/org/bluez", "org.bluez.AgentManager1").await;
    let path = ObjectPath::try_from("/test/agent").unwrap();
    let registered: zbus::Result<()> = manager.call("RegisterAgent", &(&path, capability)).await;
    if registered.is_ok() {
        let () = manager.call("RequestDefaultAgent", &(&path,)).await.unwrap();
    }
    (log, registered)
}

type Managed = HashMap<OwnedObjectPath, HashMap<String, HashMap<String, OwnedValue>>>;

#[tokio::test]
async fn managed_objects_carry_bluezs_names_and_leave_out_what_is_absent() {
    let Ok(bus) = PrivateBus::system() else {
        return;
    };
    let _bluez = fake(&bus);
    let connection = bus.connect().await;
    let manager = proxy(&connection, "/", "org.freedesktop.DBus.ObjectManager").await;
    let managed: Managed = manager.call("GetManagedObjects", &()).await.unwrap();
    let adapter = &managed[&OwnedObjectPath::try_from(adapter_path(HCI)).unwrap()]["org.bluez.Adapter1"];
    for name in ["Address", "Alias", "Powered", "Discovering", "Pairable", "Discoverable"] {
        assert!(adapter.contains_key(name), "{name}");
    }
    let named = &managed[&OwnedObjectPath::try_from(device_path(HCI, NAMED)).unwrap()]["org.bluez.Device1"];
    for name in [
        "Address",
        "Name",
        "Alias",
        "Paired",
        "Trusted",
        "Connected",
        "Blocked",
        "RSSI",
        "UUIDs",
        "Adapter",
    ] {
        assert!(named.contains_key(name), "{name} in {:?}", named.keys());
    }
    assert!(!named.contains_key("Rssi"), "zbus's own spelling is not served");
    let unnamed = &managed[&OwnedObjectPath::try_from(device_path(HCI, UNNAMED)).unwrap()]["org.bluez.Device1"];
    assert!(
        !unnamed.contains_key("Name") && !unnamed.contains_key("RSSI"),
        "absent stays absent"
    );
    let alias: String = unnamed["Alias"].clone().try_into().unwrap();
    assert_eq!(alias, "AA-BB-CC-00-00-02", "the fallback alias is the dashed address");
}

#[tokio::test]
async fn discovery_is_counted_per_caller_and_ends_with_the_caller() {
    let Ok(bus) = PrivateBus::system() else {
        return;
    };
    let bluez = fake(&bus);
    let a = bus.connect().await;
    let b = bus.connect().await;
    let path = adapter_path(HCI);
    let adapter_a = proxy(&a, &path, "org.bluez.Adapter1").await;
    let adapter_b = proxy(&b, &path, "org.bluez.Adapter1").await;

    let stopped: zbus::Result<()> = adapter_b.call("StopDiscovery", &()).await;
    assert!(is_error(&stopped, "org.bluez.Error.Failed"), "{stopped:?}");

    let () = adapter_a.call("StartDiscovery", &()).await.unwrap();
    assert!(bluez.discovering(HCI));
    assert_eq!(bluez.sessions(HCI), [a.unique_name().unwrap().to_string()]);
    let () = adapter_b.call("StartDiscovery", &()).await.unwrap();
    let () = adapter_a.call("StopDiscovery", &()).await.unwrap();
    assert!(bluez.discovering(HCI), "b's session keeps it on");
    drop(adapter_b);
    b.graceful_shutdown().await;
    skarn_testkit::wait_until("the dropped caller's session to end", PATIENCE, || {
        (!bluez.discovering(HCI)).then_some(())
    });
    assert!(bluez.sessions(HCI).is_empty());
}

#[tokio::test]
async fn property_changes_and_removals_are_announced() {
    let Ok(bus) = PrivateBus::system() else {
        return;
    };
    let bluez = fake(&bus);
    let connection = bus.connect().await;
    let path = device_path(HCI, NAMED);
    let device = proxy(&connection, &path, "org.bluez.Device1").await;
    let mut changes = zbus::MessageStream::for_match_rule(
        zbus::MatchRule::builder()
            .msg_type(zbus::message::Type::Signal)
            .interface("org.freedesktop.DBus.Properties")
            .unwrap()
            .path(path.as_str())
            .unwrap()
            .build(),
        &connection,
        None,
    )
    .await
    .unwrap();
    bluez.set_rssi(&path, Some(-71));
    let signal = tokio::time::timeout(PATIENCE, changes.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let body = signal.body();
    let (interface, changed, _): (String, HashMap<String, OwnedValue>, Vec<String>) = body.deserialize().unwrap();
    assert_eq!(interface, "org.bluez.Device1");
    assert!(changed.contains_key("RSSI"), "{:?}", changed.keys());
    let rssi: i16 = device.get_property("RSSI").await.unwrap();
    assert_eq!(rssi, -71);

    let adapter = proxy(&connection, &adapter_path(HCI), "org.bluez.Adapter1").await;
    let object = OwnedObjectPath::try_from(path.clone()).unwrap();
    let () = adapter.call("RemoveDevice", &(&object,)).await.unwrap();
    assert!(!bluez.has_device(&path));
    let again: zbus::Result<()> = adapter.call("RemoveDevice", &(&object,)).await;
    assert!(is_error(&again, "org.bluez.Error.DoesNotExist"), "{again:?}");
}

#[tokio::test]
async fn registering_an_agent_twice_is_refused_and_a_leaving_caller_loses_it() {
    let Ok(bus) = PrivateBus::system() else {
        return;
    };
    let bluez = fake(&bus);
    let connection = bus.connect().await;
    let (_log, first) = register_agent(&connection, "KeyboardDisplay").await;
    first.unwrap();
    let agents = bluez.agents();
    assert_eq!(agents.len(), 1);
    assert!(agents[0].default && agents[0].capability == "KeyboardDisplay");
    let manager = proxy(&connection, "/org/bluez", "org.bluez.AgentManager1").await;
    let path = ObjectPath::try_from("/test/agent").unwrap();
    let again: zbus::Result<()> = manager.call("RegisterAgent", &(&path, "KeyboardDisplay")).await;
    assert!(is_error(&again, "org.bluez.Error.AlreadyExists"), "{again:?}");
    let bad: zbus::Result<()> = manager.call("RegisterAgent", &(&path, "Nonsense")).await;
    assert!(is_error(&bad, "org.bluez.Error.InvalidArguments"), "{bad:?}");
    drop(manager);
    connection.graceful_shutdown().await;
    skarn_testkit::wait_until("the agent to be forgotten", PATIENCE, || {
        bluez.agents().is_empty().then_some(())
    });
}

#[tokio::test]
async fn a_restart_releases_the_name_and_brings_the_objects_back() {
    let Ok(bus) = PrivateBus::system() else {
        return;
    };
    let bluez = fake(&bus);
    let connection = bus.connect().await;
    let dbus = zbus::fdo::DBusProxy::new(&connection).await.unwrap();
    let name = zbus::names::BusName::try_from(NAME).unwrap();
    assert!(dbus.name_has_owner(name.clone()).await.unwrap());
    bluez.stop();
    assert!(!dbus.name_has_owner(name.clone()).await.unwrap());
    bluez.start_again();
    assert!(dbus.name_has_owner(name).await.unwrap());
    let manager = proxy(&connection, "/", "org.freedesktop.DBus.ObjectManager").await;
    let managed: Managed = manager.call("GetManagedObjects", &()).await.unwrap();
    for path in [adapter_path(HCI), device_path(HCI, NAMED), device_path(HCI, UNNAMED)] {
        assert!(
            managed.contains_key(&OwnedObjectPath::try_from(path.clone()).unwrap()),
            "{path}"
        );
    }
}

#[tokio::test]
async fn connect_and_pair_failures_have_real_error_names() {
    let Ok(bus) = PrivateBus::system() else {
        return;
    };
    let bluez = fake(&bus);
    let connection = bus.connect().await;
    let path = device_path(HCI, NAMED);
    let device = proxy(&connection, &path, "org.bluez.Device1").await;
    bluez.fail_connect(&path, "org.bluez.Error.NotReady");
    let failed: zbus::Result<()> = device.call("Connect", &()).await;
    assert!(is_error(&failed, "org.bluez.Error.NotReady"), "{failed:?}");
    let () = device.call("Connect", &()).await.unwrap();
    assert!(bluez.device(&path).unwrap().connected);
    let again: zbus::Result<()> = device.call("Connect", &()).await;
    assert!(is_error(&again, "org.bluez.Error.AlreadyConnected"), "{again:?}");
    bluez.fail_pair(&path, "org.bluez.Error.AuthenticationTimeout");
    let pair: zbus::Result<()> = device.call("Pair", &()).await;
    assert!(is_error(&pair, "org.bluez.Error.AuthenticationTimeout"), "{pair:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn numeric_comparison_holds_the_call_until_the_agent_answers() {
    let Ok(bus) = PrivateBus::system() else {
        return;
    };
    let bluez = fake(&bus);
    let connection = bus.connect().await;
    let (log, registered) = register_agent(&connection, "KeyboardDisplay").await;
    registered.unwrap();
    log.hold.store(true, Ordering::SeqCst);
    let path = device_path(HCI, NAMED);
    bluez.set_pair_script(&path, PairScript::NumericComparison { passkey: 123456 });
    let device = proxy(&connection, &path, "org.bluez.Device1").await;
    let pairing = tokio::spawn({
        let device = device.clone();
        async move { device.call::<_, _, ()>("Pair", &()).await }
    });
    bluez.wait_call("agent.RequestConfirmation");
    assert!(!pairing.is_finished(), "Pair() waits for the agent");
    assert!(!bluez.device(&path).unwrap().paired);
    log.release.notify_waiters();
    pairing.await.unwrap().unwrap();
    assert!(bluez.device(&path).unwrap().paired);
    assert!(
        bluez.calls().iter().all(|call| !call.contains("123456")),
        "no passkey in the calls: {:?}",
        bluez.calls()
    );
}

#[tokio::test]
async fn a_rejection_fails_the_pairing_and_a_slow_agent_times_out() {
    let Ok(bus) = PrivateBus::system() else {
        return;
    };
    let bluez = fake(&bus);
    let connection = bus.connect().await;
    let (log, registered) = register_agent(&connection, "KeyboardDisplay").await;
    registered.unwrap();
    let path = device_path(HCI, NAMED);
    bluez.set_pair_script(&path, PairScript::NumericComparison { passkey: 1 });
    let device = proxy(&connection, &path, "org.bluez.Device1").await;
    log.reject.store(true, Ordering::SeqCst);
    let rejected: zbus::Result<()> = device.call("Pair", &()).await;
    assert!(
        is_error(&rejected, "org.bluez.Error.AuthenticationFailed"),
        "{rejected:?}"
    );

    log.reject.store(false, Ordering::SeqCst);
    log.hold.store(true, Ordering::SeqCst);
    bluez.set_agent_timeout(Duration::from_millis(200));
    let timed_out: zbus::Result<()> = device.call("Pair", &()).await;
    assert!(
        is_error(&timed_out, "org.bluez.Error.AuthenticationTimeout"),
        "{timed_out:?}"
    );
    assert!(
        log.calls.lock().unwrap().iter().any(|call| call == "Cancel"),
        "the agent is told to cancel"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn bluetoothd_can_cancel_a_pairing_and_a_remote_pairing_runs_without_pair() {
    let Ok(bus) = PrivateBus::system() else {
        return;
    };
    let bluez = fake(&bus);
    let connection = bus.connect().await;
    let (log, registered) = register_agent(&connection, "KeyboardDisplay").await;
    registered.unwrap();
    log.hold.store(true, Ordering::SeqCst);
    let path = device_path(HCI, NAMED);
    bluez.set_pair_script(&path, PairScript::Passkey { expect: 123456 });
    let device = proxy(&connection, &path, "org.bluez.Device1").await;
    let pairing = tokio::spawn({
        let device = device.clone();
        async move { device.call::<_, _, ()>("Pair", &()).await }
    });
    bluez.wait_call("agent.RequestPasskey");
    bluez.cancel_from_bluetoothd();
    let result = pairing.await.unwrap();
    assert!(
        is_error(&result, "org.bluez.Error.AuthenticationCanceled"),
        "{result:?}"
    );

    log.hold.store(false, Ordering::SeqCst);
    let other = device_path(HCI, UNNAMED);
    bluez.remote_pairing(&other, PairScript::DisplayPasskey { passkey: 42, steps: 2 });
    bluez.wait_remote_result(&other).unwrap();
    let shown: Vec<String> = log
        .calls
        .lock()
        .unwrap()
        .iter()
        .filter(|call| call.starts_with("DisplayPasskey"))
        .cloned()
        .collect();
    assert_eq!(shown, ["DisplayPasskey 0", "DisplayPasskey 1", "DisplayPasskey 2"]);
    assert!(
        bluez.device(&other).unwrap().paired,
        "a remote pairing that succeeds pairs"
    );
}

#[tokio::test]
async fn powered_follows_the_rfkill_file() {
    let Ok(bus) = PrivateBus::system() else {
        return;
    };
    let bluez = fake(&bus);
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("rfkill");
    bluez.use_rfkill(file.clone());
    let connection = bus.connect().await;
    let adapter = proxy(&connection, &adapter_path(HCI), "org.bluez.Adapter1").await;
    bluez.set_rfkill(true, false);
    assert!(!bluez.powered(HCI));
    let blocked = adapter.set_property("Powered", true).await;
    assert!(blocked.is_err(), "powering on through a block is refused");
    // What the helper's unblock leaves in the file.
    let mut bytes = std::fs::read(&file).unwrap();
    bytes.extend_from_slice(&[0, 0, 0, 0, 2, 3, 0, 0]);
    std::fs::write(&file, bytes).unwrap();
    adapter.set_property("Powered", true).await.unwrap();
    assert!(bluez.powered(HCI));
}

#[test]
fn the_fake_refuses_the_real_system_bus() {
    for address in [
        "unix:path=/run/dbus/system_bus_socket",
        "unix:path=/var/run/dbus/system_bus_socket",
    ] {
        assert!(FakeBluez::try_start(address).is_err(), "{address}");
    }
}
