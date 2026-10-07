//! `FakeNetworkManager` against an in-process client on a private system bus: the objects and
//! their property names, the activation state machine and its wrong-password sequence, scans and
//! their throttle, `Update` with and without kept secrets, the radio, the cable, and a restart.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::StreamExt;
use skarn_testkit::networkmanager::{
    AGENT_MANAGER_PATH, AGENT_PATH, ApChange, ApSpec, FakeNetworkManager, MANAGER_PATH, NAME, ProfileSpec, ROOT_PATH,
    SECURITY, SETTINGS_PATH, WIFI_CAPS, WIRELESS, active_state, device_path, device_state, reason, secret_flags,
};
use skarn_testkit::{PATIENCE, PrivateBus, TEST_PASSWORD};
use zbus::Proxy;
use zbus::fdo::ObjectManagerProxy;
use zbus::interface;
use zbus::zvariant::{ObjectPath, OwnedObjectPath, OwnedValue, Value};

type Dict = HashMap<String, HashMap<String, OwnedValue>>;

async fn proxy(connection: &zbus::Connection, path: &str, interface: &str) -> Proxy<'static> {
    // No property cache: a test reads what the fake holds now, not what a signal said last.
    zbus::proxy::Builder::<Proxy<'static>>::new(connection)
        .destination(NAME)
        .unwrap()
        .path(path.to_owned())
        .unwrap()
        .interface(interface.to_owned())
        .unwrap()
        .cache_properties(zbus::proxy::CacheProperties::No)
        .build()
        .await
        .unwrap()
}

fn value<'a>(value: impl Into<Value<'a>>) -> OwnedValue {
    value.into().try_to_owned().unwrap()
}

/// What a test secret agent answers, in order; `Err(name)` is a D-Bus error of that name.
#[derive(Clone, Default)]
struct TestAgent {
    asked: Arc<Mutex<Vec<(String, u32)>>>,
    answers: Arc<Mutex<VecDeque<Result<String, &'static str>>>>,
    cancelled: Arc<Mutex<Vec<String>>>,
    hold: Arc<Mutex<Option<Duration>>>,
}

#[derive(Debug, zbus::DBusError)]
#[zbus(prefix = "org.freedesktop.NetworkManager.SecretAgent")]
enum AgentError {
    #[zbus(error)]
    ZBus(zbus::Error),
    UserCanceled(String),
    NoSecrets(String),
}

#[interface(name = "org.freedesktop.NetworkManager.SecretAgent")]
impl TestAgent {
    async fn get_secrets(
        &self,
        _connection: Dict,
        _path: ObjectPath<'_>,
        setting_name: String,
        _hints: Vec<String>,
        flags: u32,
    ) -> Result<Dict, AgentError> {
        self.asked.lock().unwrap().push((setting_name.clone(), flags));
        let hold = *self.hold.lock().unwrap();
        if let Some(hold) = hold {
            tokio::time::sleep(hold).await;
        }
        let answer = self.answers.lock().unwrap().pop_front();
        match answer {
            Some(Ok(secret)) => Ok(Dict::from([(
                setting_name,
                HashMap::from([("psk".to_owned(), value(secret.as_str()))]),
            )])),
            Some(Err("UserCanceled")) => Err(AgentError::UserCanceled("cancelled".into())),
            _ => Err(AgentError::NoSecrets("none".into())),
        }
    }

    fn cancel_get_secrets(&self, _path: ObjectPath<'_>, setting_name: String) {
        self.cancelled.lock().unwrap().push(setting_name);
    }
}

async fn agent_client(bus: &PrivateBus, agent: TestAgent) -> zbus::Connection {
    let connection = zbus::connection::Builder::address(bus.address())
        .unwrap()
        .serve_at(AGENT_PATH, agent)
        .unwrap()
        .build()
        .await
        .unwrap();
    let manager = proxy(
        &connection,
        AGENT_MANAGER_PATH,
        "org.freedesktop.NetworkManager.AgentManager",
    )
    .await;
    let () = manager
        .call("RegisterWithCapabilities", &("org.skarn.test-agent", 0u32))
        .await
        .unwrap();
    connection
}

async fn wait_for<T>(what: &str, mut check: impl FnMut() -> Option<T>) -> T {
    let deadline = std::time::Instant::now() + PATIENCE;
    loop {
        if let Some(found) = check() {
            return found;
        }
        assert!(std::time::Instant::now() < deadline, "timed out waiting for {what}");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

fn new_wifi_settings(ssid: &str, psk: Option<&str>) -> Dict {
    let mut dict = Dict::from([
        (
            "connection".to_owned(),
            HashMap::from([
                ("id".to_owned(), value(ssid)),
                ("uuid".to_owned(), value("11111111-2222-4333-8444-555555555555")),
                ("type".to_owned(), value(WIRELESS)),
                ("autoconnect".to_owned(), value(true)),
            ]),
        ),
        (
            WIRELESS.to_owned(),
            HashMap::from([
                ("ssid".to_owned(), value(ssid.as_bytes().to_vec())),
                ("mode".to_owned(), value("infrastructure")),
            ]),
        ),
    ]);
    let mut security = HashMap::from([("key-mgmt".to_owned(), value("wpa-psk"))]);
    if let Some(psk) = psk {
        security.insert("psk".to_owned(), value(psk));
    }
    dict.insert(SECURITY.to_owned(), security);
    dict
}

#[test]
fn the_fake_refuses_the_real_system_bus() {
    for address in [
        "unix:path=/run/dbus/system_bus_socket",
        "unix:path=/var/run/dbus/system_bus_socket",
    ] {
        assert!(FakeNetworkManager::try_start(address).is_err(), "{address}");
    }
    if std::env::var_os("DBUS_SYSTEM_BUS_ADDRESS").is_none() {
        assert!(FakeNetworkManager::try_start("").is_err());
    }
}

/// The names and types of what the helper reads, written out by hand from the documentation of
/// NetworkManager's D-Bus API. The fake's introspection must have every one.
const TABLE: &[(&str, &[&str])] = &[
    (
        "org.freedesktop.NetworkManager",
        &[
            "Devices",
            "NetworkingEnabled",
            "WirelessEnabled",
            "WirelessHardwareEnabled",
            "ActiveConnections",
            "PrimaryConnection",
            "State",
            "Connectivity",
            "ConnectivityCheckUri",
            "ActivateConnection",
            "AddAndActivateConnection",
            "AddAndActivateConnection2",
            "DeactivateConnection",
            "GetAllDevices",
        ],
    ),
    (
        "org.freedesktop.NetworkManager.Device",
        &[
            "Interface",
            "DeviceType",
            "State",
            "StateReason",
            "Managed",
            "ActiveConnection",
            "AvailableConnections",
            "Ip4Config",
            "Ip6Config",
            "Disconnect",
            "StateChanged",
        ],
    ),
    (
        "org.freedesktop.NetworkManager.Device.Wired",
        &["HwAddress", "Speed", "Carrier"],
    ),
    (
        "org.freedesktop.NetworkManager.Device.Wireless",
        &[
            "HwAddress",
            "Bitrate",
            "AccessPoints",
            "ActiveAccessPoint",
            "WirelessCapabilities",
            "LastScan",
            "RequestScan",
            "GetAllAccessPoints",
        ],
    ),
    (
        "org.freedesktop.NetworkManager.AccessPoint",
        &[
            "Flags",
            "WpaFlags",
            "RsnFlags",
            "Ssid",
            "Frequency",
            "HwAddress",
            "Strength",
            "LastSeen",
        ],
    ),
    (
        "org.freedesktop.NetworkManager.Connection.Active",
        &[
            "Connection",
            "SpecificObject",
            "Id",
            "Uuid",
            "Type",
            "Devices",
            "State",
            "Ip4Config",
            "Ip6Config",
            "StateChanged",
        ],
    ),
    (
        "org.freedesktop.NetworkManager.IP4Config",
        &["AddressData", "Gateway", "NameserverData"],
    ),
    (
        "org.freedesktop.NetworkManager.IP6Config",
        &["AddressData", "Gateway", "Nameservers"],
    ),
    (
        "org.freedesktop.NetworkManager.Settings",
        &[
            "Connections",
            "ListConnections",
            "AddConnection",
            "NewConnection",
            "ConnectionRemoved",
        ],
    ),
    (
        "org.freedesktop.NetworkManager.Settings.Connection",
        &[
            "Unsaved",
            "Flags",
            "GetSettings",
            "GetSecrets",
            "Update",
            "UpdateUnsaved",
            "Update2",
            "Delete",
            "Updated",
            "Removed",
        ],
    ),
    (
        "org.freedesktop.NetworkManager.AgentManager",
        &["Register", "RegisterWithCapabilities", "Unregister"],
    ),
];

/// The paths of one of everything, to introspect.
struct Paths {
    wifi: String,
    wired: String,
    ap: String,
    active: String,
    ip4: String,
    ip6: String,
    profile: String,
}

impl Paths {
    fn of(&self, interface: &str) -> String {
        match interface {
            "org.freedesktop.NetworkManager" => MANAGER_PATH.to_owned(),
            "org.freedesktop.NetworkManager.AgentManager" => AGENT_MANAGER_PATH.to_owned(),
            "org.freedesktop.NetworkManager.Settings" => SETTINGS_PATH.to_owned(),
            "org.freedesktop.NetworkManager.Settings.Connection" => self.profile.clone(),
            "org.freedesktop.NetworkManager.Device" | "org.freedesktop.NetworkManager.Device.Wireless" => {
                self.wifi.clone()
            }
            "org.freedesktop.NetworkManager.Device.Wired" => self.wired.clone(),
            "org.freedesktop.NetworkManager.AccessPoint" => self.ap.clone(),
            "org.freedesktop.NetworkManager.Connection.Active" => self.active.clone(),
            "org.freedesktop.NetworkManager.IP4Config" => self.ip4.clone(),
            "org.freedesktop.NetworkManager.IP6Config" => self.ip6.clone(),
            other => panic!("{other}"),
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn the_objects_have_the_names_and_types_of_networkmanager() {
    let Ok(bus) = PrivateBus::system() else { return };
    let nm = FakeNetworkManager::start(bus.address());
    let wired = nm.add_ethernet("eno1");
    let wifi = nm.add_wifi("wlan0", WIFI_CAPS);
    let ap = nm.add_ap(ApSpec::new(wifi, "HomeNet", 80).wpa2_psk());
    nm.add_profile(ProfileSpec::wifi("HomeNet").psk(TEST_PASSWORD));
    nm.add_profile(ProfileSpec::wired("Wired connection 1"));
    let connection = bus.connect().await;
    let profile = nm.profile("HomeNet").unwrap();
    let wired_profile = nm.profile("Wired connection 1").unwrap();
    let _ = (ap, wired_profile);

    // Activate the wired one so that an active connection and IP configurations exist.
    let manager = proxy(&connection, MANAGER_PATH, "org.freedesktop.NetworkManager").await;
    let _: OwnedObjectPath = manager
        .call(
            "ActivateConnection",
            &(
                ObjectPath::try_from(skarn_testkit::networkmanager::profile_path(wired_profile.0)).unwrap(),
                ObjectPath::try_from(device_path(wired.0)).unwrap(),
                ObjectPath::try_from("/").unwrap(),
            ),
        )
        .await
        .unwrap();
    nm.wait_active("Wired connection 1", active_state::ACTIVATED);
    let active = nm.active_connections();
    assert_eq!(active.len(), 1);

    let objects = ObjectManagerProxy::builder(&connection)
        .destination(NAME)
        .unwrap()
        .path(ROOT_PATH)
        .unwrap()
        .build()
        .await
        .unwrap()
        .get_managed_objects()
        .await
        .unwrap();
    let find = |wanted: &str| -> String {
        objects
            .iter()
            .find(|(_, interfaces)| interfaces.keys().any(|name| name.as_str() == wanted))
            .map(|(path, _)| path.to_string())
            .unwrap_or_else(|| panic!("no object has {wanted}"))
    };
    let paths = Paths {
        wifi: device_path(wifi.0),
        wired: device_path(wired.0),
        ap: find("org.freedesktop.NetworkManager.AccessPoint"),
        active: find("org.freedesktop.NetworkManager.Connection.Active"),
        ip4: find("org.freedesktop.NetworkManager.IP4Config"),
        ip6: find("org.freedesktop.NetworkManager.IP6Config"),
        profile: skarn_testkit::networkmanager::profile_path(profile.0),
    };
    for (interface, names) in TABLE {
        let path = &paths.of(interface);
        let introspectable = proxy(&connection, path, "org.freedesktop.DBus.Introspectable").await;
        let xml: String = introspectable.call("Introspect", &()).await.unwrap();
        let start = xml
            .find(&format!("<interface name=\"{interface}\">"))
            .unwrap_or_else(|| panic!("{path} has no {interface}"));
        let end = xml[start..].find("</interface>").unwrap() + start;
        let section = &xml[start..end];
        for name in *names {
            assert!(
                section.contains(&format!("name=\"{name}\"")),
                "{interface} on {path} lacks {name}\n{section}"
            );
        }
    }

    // Types, read the way the helper reads them.
    let device = proxy(
        &connection,
        &device_path(wifi.0),
        "org.freedesktop.NetworkManager.Device",
    )
    .await;
    let reason: (u32, u32) = device.get_property("StateReason").await.unwrap();
    assert_eq!(reason.0, device_state::DISCONNECTED);
    let kind: u32 = device.get_property("DeviceType").await.unwrap();
    assert_eq!(kind, 2);
    let ap_proxy = proxy(
        &connection,
        &find("org.freedesktop.NetworkManager.AccessPoint"),
        "org.freedesktop.NetworkManager.AccessPoint",
    )
    .await;
    let ssid: Vec<u8> = ap_proxy.get_property("Ssid").await.unwrap();
    assert_eq!(ssid, b"HomeNet");
    let strength: u8 = ap_proxy.get_property("Strength").await.unwrap();
    assert_eq!(strength, 80);
    let seen: i32 = ap_proxy.get_property("LastSeen").await.unwrap();
    assert!(seen >= 0);
    let ip4 = proxy(
        &connection,
        &find("org.freedesktop.NetworkManager.IP4Config"),
        "org.freedesktop.NetworkManager.IP4Config",
    )
    .await;
    let addresses: Vec<HashMap<String, OwnedValue>> = ip4.get_property("AddressData").await.unwrap();
    assert_eq!(addresses.len(), 1);
    assert_eq!(
        String::try_from(addresses[0]["address"].try_clone().unwrap()).unwrap(),
        "192.168.11.23"
    );
    let prefix: u32 = addresses[0]["prefix"].try_clone().unwrap().try_into().unwrap();
    assert_eq!(prefix, 24);
    let speed: u32 = proxy(
        &connection,
        &device_path(wired.0),
        "org.freedesktop.NetworkManager.Device.Wired",
    )
    .await
    .get_property("Speed")
    .await
    .unwrap();
    assert_eq!(speed, 1000);
}

/// The fake's introspection against NetworkManager's own XML, when it is installed (read only;
/// the files are never copied here).
#[tokio::test(flavor = "multi_thread")]
async fn the_names_match_the_installed_interface_files_when_there_are_any() {
    let dir = std::path::Path::new("/usr/share/dbus-1/interfaces");
    for (interface, names) in TABLE {
        let Ok(xml) = std::fs::read_to_string(dir.join(format!("{interface}.xml"))) else {
            continue;
        };
        for name in *names {
            // Properties and methods the fake offers on top of NetworkManager's are fine; the
            // ones the helper reads must exist upstream, with the same spelling.
            assert!(
                xml.contains(&format!("name=\"{name}\"")),
                "the table lists {name} on {interface}, which NetworkManager's own file lacks"
            );
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_known_profile_activates_and_the_device_walks_through_the_states() {
    let Ok(bus) = PrivateBus::system() else { return };
    let nm = FakeNetworkManager::start(bus.address());
    let wifi = nm.add_wifi("wlan0", WIFI_CAPS);
    nm.add_ap(ApSpec::new(wifi, "HomeNet", 80).wpa2_psk());
    let profile = nm.add_profile(ProfileSpec::wifi("HomeNet").psk(TEST_PASSWORD).autoconnect(false));
    nm.set_expected_psk("HomeNet", TEST_PASSWORD);
    let connection = bus.connect().await;
    let device = proxy(
        &connection,
        &device_path(wifi.0),
        "org.freedesktop.NetworkManager.Device",
    )
    .await;
    let mut changes = device.receive_signal("StateChanged").await.unwrap();
    let manager = proxy(&connection, MANAGER_PATH, "org.freedesktop.NetworkManager").await;
    let active: OwnedObjectPath = manager
        .call(
            "ActivateConnection",
            &(
                ObjectPath::try_from(skarn_testkit::networkmanager::profile_path(profile.0)).unwrap(),
                ObjectPath::try_from(device_path(wifi.0)).unwrap(),
                ObjectPath::try_from("/").unwrap(),
            ),
        )
        .await
        .unwrap();
    assert!(active.as_str().contains("ActiveConnection"));
    let mut states = Vec::new();
    while states.last() != Some(&device_state::ACTIVATED) {
        let message = tokio::time::timeout(PATIENCE, changes.next()).await.unwrap().unwrap();
        let (new, _old, _reason): (u32, u32, u32) = message.body().deserialize().unwrap();
        states.push(new);
    }
    assert_eq!(
        states,
        [
            device_state::PREPARE,
            device_state::CONFIG,
            device_state::IP_CONFIG,
            device_state::ACTIVATED
        ]
    );
    let active_proxy = proxy(
        &connection,
        active.as_str(),
        "org.freedesktop.NetworkManager.Connection.Active",
    )
    .await;
    let state: u32 = active_proxy.get_property("State").await.unwrap();
    assert_eq!(state, active_state::ACTIVATED);
    // A successful activation stamps the profile.
    let settings = proxy(
        &connection,
        &skarn_testkit::networkmanager::profile_path(profile.0),
        "org.freedesktop.NetworkManager.Settings.Connection",
    )
    .await;
    let settings: Dict = settings.call("GetSettings", &()).await.unwrap();
    let timestamp: u64 = settings["connection"]["timestamp"]
        .try_clone()
        .unwrap()
        .try_into()
        .unwrap();
    assert!(timestamp > 1_000_000_000);
    assert!(
        !settings.contains_key("802-11-wireless-security") || !settings["802-11-wireless-security"].contains_key("psk")
    );
    assert_eq!(
        nm.calls()
            .iter()
            .filter(|call| call.starts_with("ActivateConnection"))
            .count(),
        1
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_wrong_password_asks_the_agent_again_and_the_right_one_connects() {
    let Ok(bus) = PrivateBus::system() else { return };
    let nm = FakeNetworkManager::start(bus.address());
    let wifi = nm.add_wifi("wlan0", WIFI_CAPS);
    let ap = nm.add_ap(ApSpec::new(wifi, "Cafe", 60).wpa2_psk());
    nm.set_expected_psk("Cafe", TEST_PASSWORD);
    let agent = TestAgent::default();
    agent
        .answers
        .lock()
        .unwrap()
        .extend([Ok("not-the-password".to_owned()), Ok(TEST_PASSWORD.to_owned())]);
    let _agent_connection = agent_client(&bus, agent.clone()).await;
    assert_eq!(nm.agents(), ["org.skarn.test-agent"]);
    let connection = bus.connect().await;
    let manager = proxy(&connection, MANAGER_PATH, "org.freedesktop.NetworkManager").await;
    let (profile, _active): (OwnedObjectPath, OwnedObjectPath) = manager
        .call(
            "AddAndActivateConnection",
            &(
                new_wifi_settings("Cafe", Some("typed-and-wrong")),
                ObjectPath::try_from(device_path(wifi.0)).unwrap(),
                ObjectPath::try_from(skarn_testkit::networkmanager::ap_path(ap.0)).unwrap(),
            ),
        )
        .await
        .unwrap();
    assert!(profile.as_str().contains("/Settings/"));
    nm.wait_active("Cafe", active_state::ACTIVATED);
    let asked = agent.asked.lock().unwrap().clone();
    assert_eq!(asked.len(), 2, "{asked:?}");
    for (setting, flags) in asked {
        assert_eq!(setting, SECURITY);
        assert_eq!(
            flags,
            secret_flags::ALLOW_INTERACTION | secret_flags::REQUEST_NEW | secret_flags::USER_REQUESTED
        );
    }
    assert!(
        nm.profile_secret_is("Cafe", TEST_PASSWORD),
        "the right password was stored"
    );
    let calls = nm.calls();
    assert!(
        calls.iter().any(|call| call == "DeviceState wlan0 60 7"),
        "NeedAuth with NoSecrets: {calls:?}"
    );
    let add = calls
        .iter()
        .find(|call| call.starts_with("AddAndActivateConnection "))
        .unwrap();
    assert!(
        add.contains("key-mgmt=wpa-psk") && add.contains("secret=set") && add.contains("autoconnect=true"),
        "{add}"
    );
    for call in &calls {
        assert!(
            !call.contains("typed-and-wrong") && !call.contains(TEST_PASSWORD),
            "{call}"
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_cancelled_prompt_or_three_wrong_answers_fail_with_no_secrets() {
    let Ok(bus) = PrivateBus::system() else { return };
    let nm = FakeNetworkManager::start(bus.address());
    let wifi = nm.add_wifi("wlan0", WIFI_CAPS);
    let ap = nm.add_ap(ApSpec::new(wifi, "Cafe", 60).wpa2_psk());
    nm.set_expected_psk("Cafe", TEST_PASSWORD);
    let agent = TestAgent::default();
    let _agent_connection = agent_client(&bus, agent.clone()).await;
    let connection = bus.connect().await;
    let manager = proxy(&connection, MANAGER_PATH, "org.freedesktop.NetworkManager").await;
    let device = proxy(
        &connection,
        &device_path(wifi.0),
        "org.freedesktop.NetworkManager.Device",
    )
    .await;
    let mut changes = device.receive_signal("StateChanged").await.unwrap();
    let add = |psk: &'static str| {
        let manager = manager.clone();
        let ap = ap.0;
        async move {
            manager
                .call::<_, _, (OwnedObjectPath, OwnedObjectPath)>(
                    "AddAndActivateConnection",
                    &(
                        new_wifi_settings("Cafe", Some(psk)),
                        ObjectPath::try_from(device_path(wifi.0)).unwrap(),
                        ObjectPath::try_from(skarn_testkit::networkmanager::ap_path(ap)).unwrap(),
                    ),
                )
                .await
                .unwrap()
        }
    };

    // The user cancels the prompt.
    agent.answers.lock().unwrap().push_back(Err("UserCanceled"));
    let (profile, _) = add("typed-and-wrong").await;
    let failed = loop {
        let message = tokio::time::timeout(PATIENCE, changes.next()).await.unwrap().unwrap();
        let (new, _old, reason): (u32, u32, u32) = message.body().deserialize().unwrap();
        if new == device_state::FAILED {
            break reason;
        }
    };
    assert_eq!(failed, reason::NO_SECRETS);
    nm.wait_device_state(wifi, device_state::DISCONNECTED);
    assert!(
        nm.profile("Cafe").is_some(),
        "NetworkManager keeps the profile; the client deletes it"
    );

    // Delete it, then three wrong answers.
    let settings = proxy(
        &connection,
        profile.as_str(),
        "org.freedesktop.NetworkManager.Settings.Connection",
    )
    .await;
    let () = settings.call("Delete", &()).await.unwrap();
    assert!(nm.profile("Cafe").is_none());
    agent
        .answers
        .lock()
        .unwrap()
        .extend(["a", "b", "c", "d"].map(|wrong| Ok(wrong.to_owned())));
    let _ = add("typed-and-wrong").await;
    loop {
        let message = tokio::time::timeout(PATIENCE, changes.next()).await.unwrap().unwrap();
        let (new, _old, reason): (u32, u32, u32) = message.body().deserialize().unwrap();
        if new == device_state::FAILED {
            assert_eq!(reason, reason::NO_SECRETS);
            break;
        }
    }
    assert_eq!(agent.asked.lock().unwrap().len(), 1 + 3, "one cancel, then three asks");
    assert_eq!(nm.active_connections(), []);
}

#[tokio::test(flavor = "multi_thread")]
async fn without_an_agent_a_missing_secret_fails_at_once() {
    let Ok(bus) = PrivateBus::system() else { return };
    let nm = FakeNetworkManager::start(bus.address());
    let wifi = nm.add_wifi("wlan0", WIFI_CAPS);
    let ap = nm.add_ap(ApSpec::new(wifi, "Cafe", 60).wpa2_psk());
    let connection = bus.connect().await;
    let manager = proxy(&connection, MANAGER_PATH, "org.freedesktop.NetworkManager").await;
    let _: (OwnedObjectPath, OwnedObjectPath) = manager
        .call(
            "AddAndActivateConnection",
            &(
                new_wifi_settings("Cafe", None),
                ObjectPath::try_from(device_path(wifi.0)).unwrap(),
                ObjectPath::try_from(skarn_testkit::networkmanager::ap_path(ap.0)).unwrap(),
            ),
        )
        .await
        .unwrap();
    wait_for("the failure", || {
        nm.calls()
            .iter()
            .any(|call| call == "DeviceState wlan0 120 7")
            .then_some(())
    })
    .await;
    nm.wait_device_state(wifi, device_state::DISCONNECTED);
}

#[tokio::test(flavor = "multi_thread")]
async fn cancelling_an_activation_cancels_the_agents_prompt() {
    let Ok(bus) = PrivateBus::system() else { return };
    let nm = FakeNetworkManager::start(bus.address());
    let wifi = nm.add_wifi("wlan0", WIFI_CAPS);
    let ap = nm.add_ap(ApSpec::new(wifi, "Cafe", 60).wpa2_psk());
    let agent = TestAgent::default();
    *agent.hold.lock().unwrap() = Some(Duration::from_secs(2));
    let _agent_connection = agent_client(&bus, agent.clone()).await;
    let connection = bus.connect().await;
    let manager = proxy(&connection, MANAGER_PATH, "org.freedesktop.NetworkManager").await;
    let _: (OwnedObjectPath, OwnedObjectPath) = manager
        .call(
            "AddAndActivateConnection",
            &(
                new_wifi_settings("Cafe", None),
                ObjectPath::try_from(device_path(wifi.0)).unwrap(),
                ObjectPath::try_from(skarn_testkit::networkmanager::ap_path(ap.0)).unwrap(),
            ),
        )
        .await
        .unwrap();
    wait_for("the agent to be asked", || {
        (!agent.asked.lock().unwrap().is_empty()).then_some(())
    })
    .await;
    let device = proxy(
        &connection,
        &device_path(wifi.0),
        "org.freedesktop.NetworkManager.Device",
    )
    .await;
    let () = device.call("Disconnect", &()).await.unwrap();
    wait_for("CancelGetSecrets", || {
        (!agent.cancelled.lock().unwrap().is_empty()).then_some(())
    })
    .await;
    assert_eq!(agent.cancelled.lock().unwrap()[0], SECURITY);
    nm.wait_device_state(wifi, device_state::DISCONNECTED);
}

#[tokio::test(flavor = "multi_thread")]
async fn an_update_keeps_or_drops_a_stored_secret_as_the_switch_says() {
    let Ok(bus) = PrivateBus::system() else { return };
    let nm = FakeNetworkManager::start(bus.address());
    nm.add_profile(ProfileSpec::wifi("HomeNet").psk(TEST_PASSWORD));
    let connection = bus.connect().await;
    let profile = nm.profile("HomeNet").unwrap();
    let settings = proxy(
        &connection,
        &skarn_testkit::networkmanager::profile_path(profile.0),
        "org.freedesktop.NetworkManager.Settings.Connection",
    )
    .await;
    for keep in [true, false] {
        nm.keep_secrets_on_update(keep);
        let mut dict: Dict = settings.call("GetSettings", &()).await.unwrap();
        assert!(
            !dict[SECURITY].contains_key("psk"),
            "GetSettings never returns a secret"
        );
        dict.get_mut("connection")
            .unwrap()
            .insert("autoconnect".to_owned(), value(false));
        let () = settings.call("Update", &(dict,)).await.unwrap();
        assert_eq!(nm.profile_autoconnect("HomeNet"), Some(false));
        assert_eq!(nm.profile_secret_is("HomeNet", TEST_PASSWORD), keep, "keep = {keep}");
        if !keep {
            // Putting the secret into the update brings it back.
            let mut dict: Dict = settings.call("GetSettings", &()).await.unwrap();
            dict.get_mut(SECURITY)
                .unwrap()
                .insert("psk".to_owned(), value(TEST_PASSWORD));
            let () = settings.call("Update", &(dict,)).await.unwrap();
            assert!(nm.profile_secret_is("HomeNet", TEST_PASSWORD));
        }
    }
    // GetSecrets returns it, and only on request.
    let secrets: Dict = settings.call("GetSecrets", &(SECURITY,)).await.unwrap();
    assert!(secrets[SECURITY].contains_key("psk"));
    for call in nm.calls() {
        assert!(!call.contains(TEST_PASSWORD), "{call}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn scans_are_throttled_and_scripted_access_points_appear() {
    let Ok(bus) = PrivateBus::system() else { return };
    let nm = FakeNetworkManager::start(bus.address());
    let wifi = nm.add_wifi("wlan0", WIFI_CAPS);
    nm.script_scan(vec![ApChange::Appear(ApSpec::new(wifi, "Neighbour", 40).wpa2_psk())]);
    let connection = bus.connect().await;
    let wireless = proxy(
        &connection,
        &device_path(wifi.0),
        "org.freedesktop.NetworkManager.Device.Wireless",
    )
    .await;
    let before: i64 = wireless.get_property("LastScan").await.unwrap();
    assert_eq!(before, -1);
    let aps: Vec<OwnedObjectPath> = wireless.get_property("AccessPoints").await.unwrap();
    assert!(aps.is_empty());
    let () = wireless
        .call("RequestScan", &(HashMap::<String, OwnedValue>::new(),))
        .await
        .unwrap();
    let scanned = {
        let deadline = std::time::Instant::now() + PATIENCE;
        loop {
            let last: i64 = wireless.get_property("LastScan").await.unwrap();
            if last > 0 {
                break last;
            }
            assert!(std::time::Instant::now() < deadline);
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    };
    assert!(scanned <= skarn_testkit::networkmanager::boottime_millis());
    let aps: Vec<OwnedObjectPath> = wireless.get_property("AccessPoints").await.unwrap();
    assert_eq!(aps.len(), 1, "the scripted access point appeared");

    // A second request inside the throttle is refused with a real error name.
    let error = wireless
        .call::<_, _, ()>("RequestScan", &(HashMap::<String, OwnedValue>::new(),))
        .await
        .unwrap_err();
    let zbus::Error::MethodError(name, _, _) = error else {
        panic!("{error:?}");
    };
    assert_eq!(name.as_str(), "org.freedesktop.NetworkManager.Device.NotAllowed");
    assert_eq!(nm.count_calls("RequestScan"), 2);
}

#[tokio::test(flavor = "multi_thread")]
async fn the_wifi_radio_hides_access_points_and_a_cable_unplug_deactivates() {
    let Ok(bus) = PrivateBus::system() else { return };
    let nm = FakeNetworkManager::start(bus.address());
    let wired = nm.add_ethernet("eno1");
    let wifi = nm.add_wifi("wlan0", WIFI_CAPS);
    nm.add_ap(ApSpec::new(wifi, "HomeNet", 80));
    nm.add_profile(ProfileSpec::wired("Wired connection 1"));
    let connection = bus.connect().await;
    let manager = proxy(&connection, MANAGER_PATH, "org.freedesktop.NetworkManager").await;
    let wireless = proxy(
        &connection,
        &device_path(wifi.0),
        "org.freedesktop.NetworkManager.Device.Wireless",
    )
    .await;

    // The cable: NetworkManager's own autoconnect brings the wired profile up on a replug.
    nm.autoconnect_now();
    nm.wait_active("Wired connection 1", active_state::ACTIVATED);
    nm.set_carrier(wired, false);
    nm.wait_device_state(wired, device_state::UNAVAILABLE);
    assert_eq!(nm.active_connections(), []);
    let carrier: bool = proxy(
        &connection,
        &device_path(wired.0),
        "org.freedesktop.NetworkManager.Device.Wired",
    )
    .await
    .get_property("Carrier")
    .await
    .unwrap();
    assert!(!carrier);
    nm.set_carrier(wired, true);
    nm.wait_active("Wired connection 1", active_state::ACTIVATED);

    // The radio.
    let aps: Vec<OwnedObjectPath> = wireless.get_property("AccessPoints").await.unwrap();
    assert_eq!(aps.len(), 1);
    manager.set_property("WirelessEnabled", false).await.unwrap();
    nm.wait_device_state(wifi, device_state::UNAVAILABLE);
    let aps: Vec<OwnedObjectPath> = wireless.get_property("AccessPoints").await.unwrap();
    assert!(aps.is_empty());
    manager.set_property("WirelessEnabled", true).await.unwrap();
    nm.wait_device_state(wifi, device_state::DISCONNECTED);
    // The hardware switch: the property does not move.
    nm.set_wifi_radio(true, false);
    let hardware: bool = manager.get_property("WirelessHardwareEnabled").await.unwrap();
    assert!(!hardware);
    manager.set_property("WirelessEnabled", true).await.unwrap();
    assert!(!nm.wifi_enabled());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_restart_changes_the_name_owner_and_forgets_the_agents() {
    let Ok(bus) = PrivateBus::system() else { return };
    let nm = FakeNetworkManager::start(bus.address());
    let _agent = agent_client(&bus, TestAgent::default()).await;
    assert_eq!(nm.agent_registrations(), ["org.skarn.test-agent"]);
    let connection = bus.connect().await;
    let dbus = zbus::fdo::DBusProxy::new(&connection).await.unwrap();
    let mut owners = dbus.receive_name_owner_changed_with_args(&[(0, NAME)]).await.unwrap();
    nm.stop();
    let change = tokio::time::timeout(PATIENCE, owners.next()).await.unwrap().unwrap();
    assert!(change.args().unwrap().new_owner().is_none());
    assert!(nm.agents().is_empty());
    nm.start_again();
    let change = tokio::time::timeout(PATIENCE, owners.next()).await.unwrap().unwrap();
    assert!(change.args().unwrap().new_owner().is_some());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_refusal_is_a_permission_error_and_agents_can_be_refused() {
    let Ok(bus) = PrivateBus::system() else { return };
    let nm = FakeNetworkManager::start(bus.address());
    nm.add_profile(ProfileSpec::wifi("HomeNet"));
    let connection = bus.connect().await;
    let profile = nm.profile("HomeNet").unwrap();
    let settings = proxy(
        &connection,
        &skarn_testkit::networkmanager::profile_path(profile.0),
        "org.freedesktop.NetworkManager.Settings.Connection",
    )
    .await;
    nm.deny_next("Delete");
    let error = settings.call::<_, _, ()>("Delete", &()).await.unwrap_err();
    let zbus::Error::MethodError(name, _, _) = error else {
        panic!("{error:?}");
    };
    assert_eq!(
        name.as_str(),
        "org.freedesktop.NetworkManager.Settings.PermissionDenied"
    );
    assert!(nm.profile("HomeNet").is_some());
    let () = settings.call("Delete", &()).await.unwrap();
    assert!(nm.profile("HomeNet").is_none());

    nm.refuse_agents(true);
    let manager = proxy(
        &connection,
        AGENT_MANAGER_PATH,
        "org.freedesktop.NetworkManager.AgentManager",
    )
    .await;
    let error = manager
        .call::<_, _, ()>("RegisterWithCapabilities", &("org.skarn.test-agent", 0u32))
        .await
        .unwrap_err();
    let zbus::Error::MethodError(name, _, _) = error else {
        panic!("{error:?}");
    };
    assert_eq!(
        name.as_str(),
        "org.freedesktop.NetworkManager.AgentManager.PermissionDenied"
    );
    nm.refuse_agents(false);
    let error = manager
        .call::<_, _, ()>("Register", &("bad identifier!",))
        .await
        .unwrap_err();
    let zbus::Error::MethodError(name, _, _) = error else {
        panic!("{error:?}");
    };
    assert_eq!(
        name.as_str(),
        "org.freedesktop.NetworkManager.AgentManager.InvalidIdentifier"
    );
}
