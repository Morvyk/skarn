//! The network service against a `FakeNetworkManager` on a private system bus (05 §5.4): the
//! helper's core runs on a thread of its own with a fake Skarn (`Peer`) at the other end of the
//! link, and the test reads what Skarn would replicate. No real bus, no real network, no real
//! rfkill: the system bus is `PrivateBus::system()`, `SKARN_PANEL_RFKILL` is a temporary file.

use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::thread::JoinHandle;
use std::time::Duration;

use skarn_panel_helper::services::{network, rfkill};
use skarn_panel_helper::{BusAddresses, Dirs, Environment, Exit, Seams, serve};
use skarn_panel_proto::BUILD_ID;
use skarn_panel_proto::common::Unavailable;
use skarn_panel_proto::panel::{
    Answer, ConnState, DeviceState, Domain, Event, Failure, ImageSizes, NetDevice, NetDeviceId, NetFailure, NetPrompt,
    NetRow, NetRowId, NetStatus, NetworkSettings, Object, ObjectRef, PanelHelperConfig, PrimaryLink, PromptId,
    PromptRef, Req, ReqId, Secret, Service, ServiceState, SkarnHello, ToHelper, ToSkarn, WatchSet, WifiRadio,
    WifiSecurity,
};
use skarn_panel_proto::testing::Peer;
use skarn_testkit::networkmanager::{ApSpec, FakeNetworkManager, ProfileSpec, WIFI_CAPS, active_state, reason};
use skarn_testkit::{BusOptions, PrivateBus, TEST_PASSWORD};

const WAIT: Duration = Duration::from_secs(15);

fn config(dir: &std::path::Path, network: Option<NetworkSettings>) -> PanelHelperConfig {
    PanelHelperConfig {
        favourites_file: dir.join("favourites.json"),
        calculator: Default::default(),
        currency_rates: false,
        weather: None,
        notifications: None,
        clipboard: None,
        wallpaper_folder: dir.join("wallpapers"),
        tray: false,
        gpu: Default::default(),
        sandbox: false,
        icon_theme: "breeze".into(),
        lock_on_sleep: false,
        lock_on_logind_request: false,
        network,
        bluetooth: None,
    }
}

fn settings() -> NetworkSettings {
    NetworkSettings {
        scan_seconds: 10,
        agent: true,
    }
}

/// What Skarn's replica of the network domain holds.
#[derive(Default)]
struct Replica {
    service: Option<ServiceState>,
    status: Option<NetStatus>,
    devices: BTreeMap<NetDeviceId, NetDevice>,
    rows: BTreeMap<NetRowId, NetRow>,
    prompts: BTreeMap<PromptId, NetPrompt>,
    events: Vec<Event>,
    replies: HashMap<ReqId, Result<Answer, Failure>>,
    /// How many `NetRow` upserts arrived.
    row_upserts: usize,
    /// What a batch staged so far: it applies at the batch's `Done`, as in Skarn.
    staged: Vec<ToSkarn>,
}

impl Replica {
    fn apply(&mut self, message: ToSkarn) {
        match message {
            ToSkarn::Done { .. } => {
                for staged in std::mem::take(&mut self.staged) {
                    self.apply_now(staged);
                }
            }
            staged @ (ToSkarn::Snapshot { .. } | ToSkarn::Upsert(_) | ToSkarn::Remove(_) | ToSkarn::Event(_)) => {
                self.staged.push(staged);
            }
            other => self.apply_now(other),
        }
    }

    fn apply_now(&mut self, message: ToSkarn) {
        match message {
            ToSkarn::Status {
                service: Service::Network,
                state,
            } => self.service = Some(state),
            ToSkarn::Snapshot {
                domain: Domain::Network,
            } => {
                self.status = None;
                self.devices.clear();
                self.rows.clear();
                self.prompts.clear();
            }
            ToSkarn::Upsert(Object::NetStatus(status)) => self.status = Some(status),
            ToSkarn::Upsert(Object::NetDevice(device)) => {
                self.devices.insert(device.id, device);
            }
            ToSkarn::Upsert(Object::NetPrompt(prompt)) => {
                self.prompts.insert(prompt.id, prompt);
            }
            ToSkarn::Remove(ObjectRef::NetPrompt(id)) => {
                self.prompts.remove(&id);
            }
            ToSkarn::Upsert(Object::NetRow(row)) => {
                self.row_upserts += 1;
                self.rows.insert(row.id, row);
            }
            ToSkarn::Remove(ObjectRef::NetDevice(id)) => {
                self.devices.remove(&id);
            }
            ToSkarn::Remove(ObjectRef::NetRow(id)) => {
                self.rows.remove(&id);
            }
            ToSkarn::Event(event) => self.events.push(event),
            ToSkarn::Reply { req, result } => {
                self.replies.insert(req, result);
            }
            _ => {}
        }
    }

    fn row(&self, name: &str) -> Option<&NetRow> {
        self.rows.values().find(|row| row.name == name)
    }

    fn unavailable(&self) -> Option<Unavailable> {
        match &self.service {
            Some(ServiceState::Unavailable { reason, .. }) => Some(*reason),
            _ => None,
        }
    }

    fn ready(&self) -> bool {
        self.service == Some(ServiceState::Ready) && self.status.is_some()
    }
}

struct Harness {
    peer: Peer,
    thread: Option<JoinHandle<Exit>>,
    replica: Replica,
    dir: tempfile::TempDir,
    next_req: u32,
    rfkill: PathBuf,
    // Dropped in this order: the fake before its bus.
    nm: Option<FakeNetworkManager>,
    _bus: PrivateBus,
    _services: tempfile::TempDir,
}

impl Harness {
    /// A helper on a private system bus; `nm` says whether the fake NetworkManager is on it.
    /// `None` when `dbus-daemon` is missing.
    fn start(nm: bool, installed: bool, setup: impl FnOnce(&FakeNetworkManager)) -> Option<Harness> {
        let services = tempfile::tempdir().unwrap();
        if installed {
            std::fs::write(
                services.path().join("org.freedesktop.NetworkManager.service"),
                "[D-BUS Service]\nName=org.freedesktop.NetworkManager\nExec=/bin/false\nUser=root\n",
            )
            .unwrap();
        }
        let mut options = BusOptions::new(skarn_testkit::BusKind::System);
        options.services = Some(services.path().to_owned());
        let bus = PrivateBus::start(options).ok()?;
        let fake = nm.then(|| {
            let fake = FakeNetworkManager::start(bus.address());
            setup(&fake);
            fake
        });
        let dir = tempfile::tempdir().unwrap();
        let rfkill = dir.path().join("rfkill");
        std::fs::write(&rfkill, []).unwrap();
        let (mut peer, theirs) = Peer::pair().unwrap();
        peer.set_timeout(WAIT);
        let root = dir.path().to_owned();
        let env = Environment {
            seams: Seams {
                rfkill: Some(rfkill.clone()),
                offline: true,
                ..Seams::default()
            }
            .into(),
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
                session: None,
                system: Some(bus.address().to_owned()),
            },
        };
        let hello = SkarnHello {
            build: BUILD_ID,
            skarn_pid: std::process::id(),
            config: config(dir.path(), Some(settings())),
            sizes: ImageSizes::default(),
            held_images: Vec::new(),
            locked: false,
            watch: WatchSet::empty(),
        };
        let thread = std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            runtime.block_on(serve(theirs, hello, env, vec![network::spec()], std::future::pending()))
        });
        let mut harness = Harness {
            peer,
            thread: Some(thread),
            replica: Replica::default(),
            dir,
            next_req: 0,
            rfkill,
            nm: fake,
            _bus: bus,
            _services: services,
        };
        let ToSkarn::Hello(_) = harness.peer.recv::<ToSkarn>().expect("the Hello").0 else {
            panic!("the Hello comes first");
        };
        Some(harness)
    }

    fn nm(&self) -> &FakeNetworkManager {
        self.nm.as_ref().expect("the fake is on the bus")
    }

    /// Reads until `check` gives something.
    fn wait<T>(&mut self, what: &str, mut check: impl FnMut(&Replica) -> Option<T>) -> T {
        loop {
            if let Some(found) = check(&self.replica) {
                return found;
            }
            match self.peer.recv::<ToSkarn>() {
                Ok((message, _)) => self.replica.apply(message),
                Err(err) => panic!("waiting for {what}: {err}"),
            }
        }
    }

    /// Everything the helper sends within `time`.
    fn quiet(&mut self, time: Duration) {
        std::thread::sleep(time);
        while let Some((message, _)) = self.peer.try_recv::<ToSkarn>().unwrap() {
            self.replica.apply(message);
        }
    }

    fn send(&self, message: ToHelper) {
        self.peer.send(&message, Vec::new()).unwrap();
    }

    fn watch(&self, set: WatchSet) {
        self.send(ToHelper::Watch(set));
    }

    fn request(&mut self, body: Req) -> Result<Answer, Failure> {
        self.next_req += 1;
        let req = ReqId(self.next_req);
        self.send(ToHelper::Request { req, body });
        self.wait("the reply", |replica| replica.replies.get(&req).cloned())
    }

    fn row_id(&self, name: &str) -> NetRowId {
        self.replica.row(name).unwrap_or_else(|| panic!("no row {name}")).id
    }

    fn finish(mut self) {
        self.send(ToHelper::Shutdown);
        assert_eq!(self.thread.take().unwrap().join().unwrap(), Exit::Normal);
        drop(self.dir);
    }
}

/// A Wi-Fi device with `HomeNet` (WPA2, saved with a stored password, autoconnect off), `Cafe`
/// (open) and `Neighbour` (WPA2, unknown), and an Ethernet device.
fn lab(nm: &FakeNetworkManager) {
    nm.add_ethernet("eno1");
    let wifi = nm.add_wifi("wlan0", WIFI_CAPS);
    nm.add_ap(ApSpec::new(wifi, "HomeNet", 80).wpa2_psk());
    nm.add_ap(ApSpec::new(wifi, "Cafe", 55));
    nm.add_ap(ApSpec::new(wifi, "Neighbour", 35).wpa2_psk());
    nm.add_profile(
        ProfileSpec::wifi("HomeNet")
            .psk(TEST_PASSWORD)
            .autoconnect(false)
            .timestamp(1_700_000_000),
    );
    nm.set_expected_psk("HomeNet", TEST_PASSWORD);
}

#[test]
fn the_service_follows_networkmanagers_presence() {
    // Installed but not running: NotRunning, and the helper does not start it.
    let Some(mut helper) = Harness::start(false, true, |_| {}) else {
        return;
    };
    helper.wait("NotRunning", |r| {
        (r.unavailable() == Some(Unavailable::NotRunning)).then_some(())
    });
    // It starts: a snapshot with its devices and rows.
    let nm = FakeNetworkManager::start(helper._bus.address());
    lab(&nm);
    helper.nm = Some(nm);
    helper.wait("the rows", |r| (r.ready() && r.rows.len() == 4).then_some(()));
    let r = &helper.replica;
    assert_eq!(r.devices.len(), 2);
    assert_eq!(
        r.rows.len(),
        4,
        "Ethernet, HomeNet, Cafe, Neighbour: {:?}",
        r.rows.values().map(|r| &r.name).collect::<Vec<_>>()
    );
    assert_eq!(
        r.status.as_ref().unwrap().wifi,
        WifiRadio::Present {
            enabled: true,
            hardware_enabled: true
        }
    );
    let home = r.row("HomeNet").unwrap();
    assert!(home.known.is_some() && home.in_range && home.signal == 80);
    assert_eq!(home.security, WifiSecurity::Wpa2Psk);
    assert_eq!(r.row("Cafe").unwrap().security, WifiSecurity::None);
    helper.finish();
}

#[test]
fn a_daemon_that_is_not_installed_is_not_installed() {
    let Some(mut helper) = Harness::start(false, false, |_| {}) else {
        return;
    };
    helper.wait("NotInstalled", |r| {
        (r.unavailable() == Some(Unavailable::NotInstalled)).then_some(())
    });
    // Requests are answered Unavailable.
    assert_eq!(
        helper.request(Req::NetScan),
        Err(Failure::Unavailable(Service::Network))
    );
    helper.finish();
}

#[test]
fn no_system_bus_means_unavailable() {
    // The harness always has a bus; this test starts the helper with none.
    let (mut peer, theirs) = Peer::pair().unwrap();
    peer.set_timeout(WAIT);
    let dir = tempfile::tempdir().unwrap();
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
        buses: BusAddresses::default(),
    };
    let hello = SkarnHello {
        build: BUILD_ID,
        skarn_pid: std::process::id(),
        config: config(dir.path(), Some(settings())),
        sizes: ImageSizes::default(),
        held_images: Vec::new(),
        locked: false,
        watch: WatchSet::empty(),
    };
    let thread = std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(serve(theirs, hello, env, vec![network::spec()], std::future::pending()))
    });
    let mut replica = Replica::default();
    while replica.unavailable().is_none() {
        replica.apply(peer.recv::<ToSkarn>().unwrap().0);
    }
    assert_eq!(replica.unavailable(), Some(Unavailable::NoSystemBus));
    peer.send(&ToHelper::Shutdown, Vec::new()).unwrap();
    assert_eq!(thread.join().unwrap(), Exit::Normal);
}

#[test]
fn a_known_network_is_activated_against_its_reference_access_point() {
    let Some(mut helper) = Harness::start(true, true, lab) else {
        return;
    };
    helper.wait("the rows", |r| (r.ready() && r.row("HomeNet").is_some()).then_some(()));
    let home = helper.row_id("HomeNet");
    assert_eq!(helper.request(Req::NetActivate { row: home }), Ok(Answer::Ok));
    let calls = helper.nm().calls();
    let activate = calls
        .iter()
        .find(|call| call.starts_with("ActivateConnection"))
        .expect("ActivateConnection");
    assert!(
        activate.starts_with("ActivateConnection HomeNet wlan0 ap"),
        "{activate}"
    );

    // NetworkManager says "activated" first and tells the rest after: the addresses, the link,
    // and last the profile's new timestamp. Each reaches the row when the helper has read it.
    helper.wait("Activated, with its details and the activation's stamp", |r| {
        let row = r.rows.get(&home).filter(|row| row.conn == ConnState::Activated)?;
        let info = row.active.as_ref()?;
        let told = !info.ipv4.is_empty() && info.link_mbps.is_some() && info.channel.is_some();
        let stamped = row.known.as_ref()?.last_used? > 1_700_000_000;
        (told && stamped).then_some(())
    });
    let row = helper.replica.rows[&home].clone();
    let info = row.active.expect("details while activated");
    assert!(info.ipv4.iter().any(|a| a.ends_with("/24")), "{info:?}");
    assert!(info.gateway4.is_some() && !info.dns.is_empty());
    assert_eq!(info.link_mbps, Some(866));
    assert_eq!(info.channel, Some(36));
    let status = helper.replica.status.clone().unwrap();
    assert_eq!(status.primary, PrimaryLink::Wifi);
    let device = helper
        .replica
        .devices
        .values()
        .find(|device| device.iface == "wlan0")
        .unwrap();
    assert_eq!(device.state, DeviceState::Activated);

    // A second request while it is connected is allowed (it is a re-activation); a disconnect
    // brings the row back to Idle and NetworkManager does not reconnect it.
    assert_eq!(helper.request(Req::NetDisconnect { row: home }), Ok(Answer::Ok));
    helper.wait("Idle", |r| {
        r.rows.get(&home).filter(|row| row.conn == ConnState::Idle).map(|_| ())
    });
    helper.nm().autoconnect_now();
    helper.quiet(Duration::from_millis(300));
    assert_eq!(helper.replica.rows[&home].conn, ConnState::Idle);
    helper.finish();
}

#[test]
fn an_open_network_is_added_and_activated_without_security() {
    let Some(mut helper) = Harness::start(true, true, lab) else {
        return;
    };
    helper.wait("the rows", |r| (r.ready() && r.row("Cafe").is_some()).then_some(()));
    let cafe = helper.row_id("Cafe");
    assert_eq!(helper.request(Req::NetActivate { row: cafe }), Ok(Answer::Ok));
    let calls = helper.nm().calls();
    let add = calls
        .iter()
        .find(|call| call.starts_with("AddAndActivateConnection "))
        .expect("a new profile");
    assert!(
        add.contains("ssid=Cafe")
            && add.contains("key-mgmt=-")
            && add.contains("secret=none")
            && add.contains("autoconnect=true"),
        "{add}"
    );
    assert!(
        add.contains("permissions=none") && add.contains("hidden=-"),
        "system-wide, not hidden: {add}"
    );
    helper.wait("Cafe known and activated", |r| {
        r.rows
            .get(&cafe)
            .filter(|row| row.conn == ConnState::Activated && row.known.is_some())
            .map(|_| ())
    });
    assert_eq!(
        helper.row_id("Cafe"),
        cafe,
        "the row keeps its id when it gains a profile"
    );
    assert_eq!(helper.nm().profile_autoconnect("Cafe"), Some(true));

    // A secured unknown network needs a password: not a plain activation.
    let neighbour = helper.row_id("Neighbour");
    assert!(matches!(
        helper.request(Req::NetActivate { row: neighbour }),
        Err(Failure::Invalid(_))
    ));
    // A row that does not exist.
    assert_eq!(
        helper.request(Req::NetActivate { row: NetRowId(9999) }),
        Err(Failure::Gone)
    );
    helper.finish();
}

#[test]
fn a_failed_activation_is_reported_once_and_kept_on_the_row() {
    let Some(mut helper) = Harness::start(true, true, lab) else {
        return;
    };
    helper.wait("the rows", |r| (r.ready() && r.row("HomeNet").is_some()).then_some(()));
    let home = helper.row_id("HomeNet");
    helper.nm().fail_next_activation(reason::DHCP_FAILED);
    assert_eq!(helper.request(Req::NetActivate { row: home }), Ok(Answer::Ok));
    helper.wait("the failure", |r| r.rows.get(&home).and_then(|row| row.failure.clone()));
    assert_eq!(helper.replica.rows[&home].failure, Some(NetFailure::Dhcp));
    let events: Vec<_> = helper.replica.events.iter().collect();
    assert_eq!(
        events,
        [&Event::NetAttemptFailed {
            name: "HomeNet".into(),
            failure: NetFailure::Dhcp
        }]
    );
    assert!(
        helper.nm().profile("HomeNet").is_some(),
        "a DHCP failure keeps the profile"
    );
    // The next attempt clears the failure, and success keeps it clear.
    assert_eq!(helper.request(Req::NetActivate { row: home }), Ok(Answer::Ok));
    helper.wait("Activated", |r| {
        r.rows
            .get(&home)
            .filter(|row| row.conn == ConnState::Activated)
            .map(|_| ())
    });
    assert_eq!(helper.replica.rows[&home].failure, None);
    assert_eq!(helper.replica.events.len(), 1);
    helper.finish();
}

#[test]
fn a_polkit_refusal_is_denied() {
    let Some(mut helper) = Harness::start(true, true, lab) else {
        return;
    };
    helper.wait("the rows", |r| (r.ready() && r.row("HomeNet").is_some()).then_some(()));
    let home = helper.row_id("HomeNet");
    helper.nm().deny_next("ActivateConnection");
    assert_eq!(helper.request(Req::NetActivate { row: home }), Err(Failure::Denied));
    helper.nm().deny_next("SetWirelessEnabled");
    assert_eq!(helper.request(Req::NetSetWifi { on: false }), Err(Failure::Denied));
    helper.finish();
}

/// 05 §6 risk 1, both answers: the autoconnect switch rewrites the profile, and the stored
/// password survives whether or not NetworkManager keeps secrets across an `Update`.
#[test]
fn the_autoconnect_switch_keeps_the_stored_password_either_way() {
    for keep in [true, false] {
        let Some(mut helper) = Harness::start(true, true, lab) else {
            return;
        };
        helper.nm().keep_secrets_on_update(keep);
        helper.wait("the rows", |r| (r.ready() && r.row("HomeNet").is_some()).then_some(()));
        let home = helper.row_id("HomeNet");
        assert!(!helper.replica.rows[&home].known.as_ref().unwrap().autoconnect);

        assert_eq!(
            helper.request(Req::NetSetAutoconnect { row: home, on: true }),
            Ok(Answer::Ok)
        );
        assert_eq!(helper.nm().profile_autoconnect("HomeNet"), Some(true));
        assert!(
            helper.nm().profile_secret_is("HomeNet", TEST_PASSWORD),
            "keep = {keep}: the password survived"
        );
        helper.wait("the row follows", |r| {
            r.rows
                .get(&home)
                .filter(|row| row.known.as_ref().is_some_and(|k| k.autoconnect))
                .map(|_| ())
        });
        let calls = helper.nm().calls();
        assert!(calls.iter().any(|call| call == "Update HomeNet"), "{calls:?}");
        assert!(
            calls.iter().any(|call| call.starts_with("GetSecrets HomeNet")),
            "the password is carried across"
        );
        for call in &calls {
            assert!(!call.contains(TEST_PASSWORD), "{call}");
        }
        // And off again.
        assert_eq!(
            helper.request(Req::NetSetAutoconnect { row: home, on: false }),
            Ok(Answer::Ok)
        );
        assert_eq!(helper.nm().profile_autoconnect("HomeNet"), Some(false));
        assert!(helper.nm().profile_secret_is("HomeNet", TEST_PASSWORD));
        helper.finish();
    }
}

#[test]
fn forgetting_deletes_the_profile_and_the_row_stays_as_an_unknown_network() {
    let Some(mut helper) = Harness::start(true, true, |nm| {
        lab(nm);
        nm.add_profile(ProfileSpec::wifi("Office").psk("an-obviously-fake-psk"));
    }) else {
        return;
    };
    helper.wait("the rows", |r| (r.ready() && r.row("Office").is_some()).then_some(()));
    // "Office" is saved but out of range: a row on the first Wi-Fi device, so it can be forgotten.
    let office = helper.replica.row("Office").unwrap().clone();
    assert!(!office.in_range && office.known.is_some());
    assert_eq!(helper.request(Req::NetForget { row: office.id }), Ok(Answer::Ok));
    helper.wait("the row to go", |r| r.row("Office").is_none().then_some(()));
    assert!(helper.nm().profile("Office").is_none());

    let home = helper.row_id("HomeNet");
    assert_eq!(helper.request(Req::NetForget { row: home }), Ok(Answer::Ok));
    helper.wait("HomeNet unknown", |r| {
        r.row("HomeNet").filter(|row| row.known.is_none()).map(|_| ())
    });
    assert!(
        helper.replica.rows[&home].in_range,
        "still in range, now an unknown network"
    );
    // An unknown row has no profile to forget.
    assert_eq!(helper.request(Req::NetForget { row: home }), Err(Failure::Gone));
    helper.finish();
}

#[test]
fn the_wifi_radio_and_its_hardware_switch() {
    let Some(mut helper) = Harness::start(true, true, lab) else {
        return;
    };
    helper.wait("the rows", |r| (r.ready() && r.row("HomeNet").is_some()).then_some(()));
    assert_eq!(helper.request(Req::NetSetWifi { on: false }), Ok(Answer::Ok));
    helper.wait("Wi-Fi off", |r| {
        let off = r.status.as_ref().is_some_and(|s| {
            s.wifi
                == WifiRadio::Present {
                    enabled: false,
                    hardware_enabled: true,
                }
        });
        (off && r.row("HomeNet").is_none_or(|row| !row.in_range)).then_some(())
    });
    assert!(
        helper
            .replica
            .rows
            .values()
            .all(|row| row.kind == skarn_panel_proto::panel::RowKind::Wired || !row.in_range)
    );
    assert_eq!(helper.request(Req::NetSetWifi { on: true }), Ok(Answer::Ok));
    helper.wait("Wi-Fi on", |r| r.row("Cafe").filter(|row| row.in_range).map(|_| ()));

    // The hardware switch: the request is refused and the status says why.
    helper.nm().set_wifi_radio(true, false);
    helper.wait("hardware off", |r| {
        r.status
            .as_ref()
            .is_some_and(|s| {
                matches!(
                    s.wifi,
                    WifiRadio::Present {
                        hardware_enabled: false,
                        ..
                    }
                )
            })
            .then_some(())
    });
    assert!(matches!(
        helper.request(Req::NetSetWifi { on: true }),
        Err(Failure::Invalid(_))
    ));
    helper.finish();
}

#[test]
fn a_cable_unplug_and_replug_follow_on_the_ethernet_row() {
    let Some(mut helper) = Harness::start(true, true, |nm| {
        let wired = nm.add_ethernet("eno1");
        nm.add_profile(ProfileSpec::wired("Wired connection 1"));
        nm.autoconnect_now();
        nm.wait_active("Wired connection 1", active_state::ACTIVATED);
        let _ = wired;
    }) else {
        return;
    };
    helper.wait("connected Ethernet", |r| {
        r.row("Wired connection 1")
            .filter(|row| row.conn == ConnState::Activated)
            .map(|_| ())
    });
    let wired_id = helper.row_id("Wired connection 1");
    assert_eq!(helper.replica.status.as_ref().unwrap().primary, PrimaryLink::Wired);
    let device = helper.replica.devices.values().next().unwrap().clone();
    assert_eq!((device.carrier, device.speed_mbps), (Some(true), Some(1000)));

    let wired = skarn_testkit::networkmanager::DeviceId(1);
    helper.nm().set_carrier(wired, false);
    helper.wait("cable unplugged", |r| {
        let row = r.rows.values().next()?;
        let device = r.devices.values().next()?;
        (device.carrier == Some(false) && row.conn == ConnState::Idle && !row.in_range).then_some(())
    });
    assert_eq!(
        helper.replica.rows.values().next().unwrap().id.0,
        wired_id.0,
        "the same row"
    );
    assert_eq!(helper.replica.status.as_ref().unwrap().primary, PrimaryLink::None);

    helper.nm().set_carrier(wired, true);
    helper.wait("reconnected", |r| {
        r.rows
            .values()
            .next()
            .filter(|row| row.conn == ConnState::Activated)
            .map(|_| ())
    });
    assert_eq!(helper.replica.rows.values().next().unwrap().id, wired_id);
    helper.finish();
}

#[test]
fn a_networkmanager_restart_empties_the_domain_and_the_rows_come_back() {
    let Some(mut helper) = Harness::start(true, true, lab) else {
        return;
    };
    helper.wait("the rows", |r| (r.ready() && r.row("HomeNet").is_some()).then_some(()));
    let home = helper.row_id("HomeNet");
    helper.nm().stop();
    helper.wait("NotRunning", |r| {
        (r.unavailable() == Some(Unavailable::NotRunning) && r.rows.is_empty() && r.devices.is_empty()).then_some(())
    });
    helper.nm().start_again();
    helper.wait("the rows again", |r| {
        (r.ready() && r.row("HomeNet").is_some()).then_some(())
    });
    assert_eq!(
        helper.row_id("HomeNet"),
        home,
        "ids are never reused, and the row is the same row"
    );
    helper.finish();
}

#[test]
fn a_scan_adds_a_row_and_a_jitter_is_not_published() {
    let Some(mut helper) = Harness::start(true, true, |nm| {
        lab(nm);
    }) else {
        return;
    };
    helper.wait("the rows", |r| (r.ready() && r.row("HomeNet").is_some()).then_some(()));
    let wifi = skarn_testkit::networkmanager::DeviceId(2);
    let ap = helper.nm().add_ap(ApSpec::new(wifi, "Late", 50));
    helper.wait("the new network", |r| r.row("Late").map(|_| ()));

    // Strengths: 50 -> 52 is a jitter; 50 -> 58 is published.
    let before = helper.replica.row_upserts;
    helper.nm().set_strength(ap, 52);
    helper.quiet(Duration::from_millis(300));
    assert_eq!(helper.replica.row_upserts, before, "no upsert for a 2 point change");
    assert_eq!(helper.replica.row("Late").unwrap().signal, 50);
    helper.nm().set_strength(ap, 58);
    helper.wait("the new strength", |r| {
        r.row("Late").filter(|row| row.signal == 58).map(|_| ())
    });
    // A vanished access point removes the row (an unknown network out of range is not listed).
    helper.nm().remove_ap(ap);
    helper.wait("the row to go", |r| r.row("Late").is_none().then_some(()));
    helper.finish();
}

/// 05 §2.7: no scan while the popup is closed; one when it opens; one more after the limit while
/// it stays open; none after it closes. Real time: NetworkManager's own limit is ten seconds.
#[test]
fn scans_run_only_while_the_popup_is_open() {
    let Some(mut helper) = Harness::start(true, true, lab) else {
        return;
    };
    helper.wait("the rows", |r| (r.ready() && r.row("HomeNet").is_some()).then_some(()));
    helper.quiet(Duration::from_millis(500));
    assert_eq!(
        helper.nm().count_calls("RequestScan"),
        0,
        "nothing scans while the popup is closed"
    );

    helper.watch(WatchSet::NETWORK);
    helper.nm().wait_call("RequestScan wlan0");
    // The indicator comes and goes with the scan.
    helper.wait("scanning to end", |r| {
        r.status.as_ref().is_some_and(|s| !s.scanning).then_some(())
    });
    // Closed and opened again inside the limit: the helper does not send what would be refused.
    helper.watch(WatchSet::empty());
    helper.watch(WatchSet::NETWORK);
    helper.quiet(Duration::from_millis(800));
    assert_eq!(helper.nm().count_calls("RequestScan"), 1, "{:?}", helper.nm().calls());

    // Still open: the next one comes about ten seconds after the first, and is not refused.
    skarn_testkit::wait_until("the second scan", Duration::from_secs(14), || {
        (helper.nm().count_calls("RequestScan") == 2).then_some(())
    });
    helper.watch(WatchSet::empty());
    helper.quiet(Duration::from_secs(12));
    assert_eq!(helper.nm().count_calls("RequestScan"), 2, "none after the close");

    // A locked session scans nothing either.
    helper.watch(WatchSet::NETWORK);
    helper.send(ToHelper::LockState { locked: true });
    helper.quiet(Duration::from_millis(500));
    assert_eq!(helper.nm().count_calls("RequestScan"), 2);
    helper.finish();
}

#[test]
fn airplane_mode_is_an_rfkill_write_and_its_state_is_derived() {
    let Some(mut helper) = Harness::start(true, true, lab) else {
        return;
    };
    // The seam holds one Wi-Fi and one Bluetooth switch, both unblocked.
    let events: Vec<u8> = [(0u32, rfkill::Kind::Wlan), (1, rfkill::Kind::Bluetooth)]
        .into_iter()
        .flat_map(|(idx, kind)| {
            rfkill::encode(&rfkill::Event {
                idx,
                kind,
                op: rfkill::Op::Add,
                soft: false,
                hard: false,
            })
        })
        .collect();
    std::fs::write(&helper.rfkill, events).unwrap();
    helper.send(ToHelper::Config(config(
        helper.dir.path(),
        Some(NetworkSettings {
            scan_seconds: 10,
            agent: true,
        }),
    )));
    helper.wait("the rows", |r| (r.ready() && r.row("HomeNet").is_some()).then_some(()));
    helper.wait("rfkill read", |r| {
        r.status.as_ref().is_some_and(|s| s.rfkill.is_some()).then_some(())
    });
    assert!(!helper.replica.status.as_ref().unwrap().rfkill.unwrap().all_soft_blocked);

    assert_eq!(helper.request(Req::NetSetAirplane { on: true }), Ok(Answer::Ok));
    helper.wait("airplane", |r| {
        r.status
            .as_ref()
            .is_some_and(|s| s.rfkill.is_some_and(|a| a.all_soft_blocked))
            .then_some(())
    });
    let written = std::fs::read(&helper.rfkill).unwrap();
    assert_eq!(
        written.len(),
        2 * rfkill::EVENT_SIZE + 3 * rfkill::EVENT_SIZE,
        "three CHANGE_ALL events were appended"
    );
    assert_eq!(helper.request(Req::NetSetAirplane { on: false }), Ok(Answer::Ok));
    helper.wait("airplane off", |r| {
        r.status
            .as_ref()
            .is_some_and(|s| s.rfkill.is_some_and(|a| !a.all_soft_blocked))
            .then_some(())
    });
    helper.finish();
}

#[test]
fn a_disabled_table_publishes_nothing_and_asks_nothing() {
    let Some(mut helper) = Harness::start(true, true, lab) else {
        return;
    };
    helper.wait("the rows", |r| (r.ready() && r.row("HomeNet").is_some()).then_some(()));
    let dir = helper.dir.path().to_owned();
    helper.send(ToHelper::Config(config(&dir, None)));
    helper.wait("disabled", |r| {
        (r.service == Some(ServiceState::Disabled) && r.rows.is_empty()).then_some(())
    });
    let calls_before = helper.nm().calls().len();
    helper.quiet(Duration::from_millis(300));
    assert_eq!(helper.nm().calls().len(), calls_before);
    helper.send(ToHelper::Config(config(&dir, Some(settings()))));
    helper.wait("back", |r| (r.ready() && r.row("HomeNet").is_some()).then_some(()));
    helper.finish();
}

// ---- NET.3: passwords, the secret agent, hidden networks ----------------------------------------

fn secret(text: &str) -> Secret {
    Secret::from_bytes(text.as_bytes()).unwrap()
}

fn lab_with_passwords(nm: &FakeNetworkManager) {
    lab(nm);
    nm.set_expected_psk("Neighbour", TEST_PASSWORD);
    let wifi = skarn_testkit::networkmanager::DeviceId(2);
    nm.add_ap(ApSpec::new(wifi, "Modern", 70).sae());
    nm.set_expected_psk("Modern", TEST_PASSWORD);
}

#[test]
fn a_typed_password_makes_a_system_wide_profile_that_autoconnects() {
    let Some(mut helper) = Harness::start(true, true, lab_with_passwords) else {
        return;
    };
    helper.wait("the rows", |r| {
        (r.ready() && r.row("Neighbour").is_some()).then_some(())
    });
    let neighbour = helper.row_id("Neighbour");
    helper.send(ToHelper::NetConnectSecret {
        row: neighbour,
        secret: secret(TEST_PASSWORD),
    });
    helper.wait("connected", |r| {
        r.rows
            .get(&neighbour)
            .filter(|row| row.conn == ConnState::Activated && row.known.is_some())
            .map(|_| ())
    });
    let calls = helper.nm().calls();
    let add = calls
        .iter()
        .find(|call| call.starts_with("AddAndActivateConnection "))
        .unwrap();
    assert!(
        add.contains("ssid=Neighbour")
            && add.contains("key-mgmt=wpa-psk")
            && add.contains("secret=set")
            && add.contains("autoconnect=true")
            && add.contains("permissions=none"),
        "{add}"
    );
    assert!(
        helper.nm().profile_secret_is("Neighbour", TEST_PASSWORD),
        "NetworkManager holds it, system-wide"
    );
    assert_eq!(helper.nm().profile_autoconnect("Neighbour"), Some(true));
    assert!(
        helper.replica.prompts.is_empty(),
        "no prompt: the right password went in with the profile"
    );
    for call in &calls {
        assert!(!call.contains(TEST_PASSWORD), "{call}");
    }

    // WPA3: `sae`.
    let modern = helper.row_id("Modern");
    helper.send(ToHelper::NetConnectSecret {
        row: modern,
        secret: secret(TEST_PASSWORD),
    });
    helper.wait("modern connected", |r| {
        r.rows
            .get(&modern)
            .filter(|row| row.conn == ConnState::Activated)
            .map(|_| ())
    });
    assert!(
        helper
            .nm()
            .calls()
            .iter()
            .any(|call| call.contains("ssid=Modern key-mgmt=sae"))
    );
    helper.finish();
}

#[test]
fn an_unusable_password_is_refused_before_networkmanager_is_asked() {
    let Some(mut helper) = Harness::start(true, true, lab_with_passwords) else {
        return;
    };
    helper.wait("the rows", |r| {
        (r.ready() && r.row("Neighbour").is_some()).then_some(())
    });
    let neighbour = helper.row_id("Neighbour");
    helper.send(ToHelper::NetConnectSecret {
        row: neighbour,
        secret: secret("short"),
    });
    helper.wait("the failure", |r| {
        r.rows.get(&neighbour).and_then(|row| row.failure.clone())
    });
    assert!(matches!(
        helper.replica.rows[&neighbour].failure,
        Some(NetFailure::Rejected(_))
    ));
    assert_eq!(helper.nm().count_calls("AddAndActivateConnection"), 0);
    // A password for a row that is gone is dropped without a word.
    helper.send(ToHelper::NetConnectSecret {
        row: NetRowId(9999),
        secret: secret(TEST_PASSWORD),
    });
    helper.quiet(Duration::from_millis(200));
    helper.finish();
}

/// The whole wrong-password sequence (05 §2.5): the profile is made with a wrong password, the
/// handshake fails, NetworkManager asks the agent with `REQUEST_NEW`, the prompt shows in the
/// row, the right password connects.
#[test]
fn a_wrong_password_prompts_again_and_the_right_one_connects() {
    let Some(mut helper) = Harness::start(true, true, lab_with_passwords) else {
        return;
    };
    helper.wait("the rows", |r| {
        (r.ready() && r.row("Neighbour").is_some()).then_some(())
    });
    assert_eq!(
        helper.replica.status.as_ref().unwrap().agent,
        skarn_panel_proto::panel::AgentState::Registered
    );
    assert_eq!(helper.nm().agents(), ["org.skarn.panel.secret-agent"]);
    let neighbour = helper.row_id("Neighbour");
    helper.send(ToHelper::NetConnectSecret {
        row: neighbour,
        secret: secret("not-the-password"),
    });
    let prompt = helper.wait("the prompt", |r| r.prompts.values().next().cloned());
    assert!(prompt.retry, "REQUEST_NEW: the secret NetworkManager had was wrong");
    assert_eq!(prompt.row, Some(neighbour));
    assert_eq!(prompt.name, "Neighbour");
    assert_eq!(prompt.kind, skarn_panel_proto::panel::SecretKind::WifiPsk);
    assert_eq!(prompt.expires_in_s, 100);

    helper.send(ToHelper::PromptSecret {
        prompt: PromptRef::Net(prompt.id),
        secret: secret(TEST_PASSWORD),
    });
    helper.wait("connected", |r| {
        r.rows
            .get(&neighbour)
            .filter(|row| row.conn == ConnState::Activated)
            .map(|_| ())
    });
    helper.wait("the prompt to go", |r| r.prompts.is_empty().then_some(()));
    assert!(helper.nm().profile_secret_is("Neighbour", TEST_PASSWORD));
    assert!(helper.replica.events.is_empty(), "a success raises nothing");
    assert_eq!(helper.replica.rows[&neighbour].failure, None);
    helper.finish();
}

#[test]
fn cancelling_the_prompt_fails_with_no_secrets_and_forgets_the_new_profile() {
    let Some(mut helper) = Harness::start(true, true, lab_with_passwords) else {
        return;
    };
    helper.wait("the rows", |r| {
        (r.ready() && r.row("Neighbour").is_some()).then_some(())
    });
    let neighbour = helper.row_id("Neighbour");
    helper.send(ToHelper::NetConnectSecret {
        row: neighbour,
        secret: secret("not-the-password"),
    });
    let prompt = helper.wait("the prompt", |r| r.prompts.values().next().cloned());
    assert_eq!(
        helper.request(Req::PromptDecision {
            prompt: PromptRef::Net(prompt.id),
            accept: false,
            trust: false,
        }),
        Ok(Answer::Ok)
    );
    helper.wait("the failure", |r| {
        r.rows.get(&neighbour).and_then(|row| row.failure.clone())
    });
    assert_eq!(
        helper.replica.rows[&neighbour].failure,
        Some(NetFailure::NoSecrets),
        "cancelled, not wrong"
    );
    helper.wait("the profile to go", |r| {
        r.rows.get(&neighbour).filter(|row| row.known.is_none()).map(|_| ())
    });
    assert!(
        helper.nm().profile("Neighbour").is_none(),
        "a half-made profile never autoconnects"
    );
    assert_eq!(
        helper.replica.events,
        [Event::NetAttemptFailed {
            name: "Neighbour".into(),
            failure: NetFailure::NoSecrets
        }]
    );
    // A decision on a prompt that is gone.
    assert_eq!(
        helper.request(Req::PromptDecision {
            prompt: PromptRef::Net(prompt.id),
            accept: false,
            trust: false,
        }),
        Err(Failure::Gone)
    );
    helper.finish();
}

#[test]
fn three_wrong_answers_fail_as_a_wrong_password_and_forget_the_new_profile() {
    let Some(mut helper) = Harness::start(true, true, lab_with_passwords) else {
        return;
    };
    helper.wait("the rows", |r| {
        (r.ready() && r.row("Neighbour").is_some()).then_some(())
    });
    let neighbour = helper.row_id("Neighbour");
    helper.send(ToHelper::NetConnectSecret {
        row: neighbour,
        secret: secret("wrong-password-0"),
    });
    for attempt in 1..=3 {
        let prompt = helper.wait("a prompt", |r| r.prompts.values().next().cloned());
        helper.send(ToHelper::PromptSecret {
            prompt: PromptRef::Net(prompt.id),
            secret: secret(&format!("wrong-password-{attempt}")),
        });
        helper.wait("the prompt to go", |r| {
            (!r.prompts.contains_key(&prompt.id)).then_some(())
        });
    }
    helper.wait("the failure", |r| {
        r.rows.get(&neighbour).and_then(|row| row.failure.clone())
    });
    assert_eq!(helper.replica.rows[&neighbour].failure, Some(NetFailure::WrongPassword));
    helper.wait("the profile to go", |r| {
        r.rows.get(&neighbour).filter(|row| row.known.is_none()).map(|_| ())
    });
    assert_eq!(helper.replica.events.len(), 1, "one report per attempt");
    helper.finish();
}

#[test]
fn the_agent_answers_without_a_prompt_when_nobody_may_be_asked() {
    use skarn_testkit::networkmanager::secret_flags::{ALLOW_INTERACTION, REQUEST_NEW};
    let Some(mut helper) = Harness::start(true, true, lab_with_passwords) else {
        return;
    };
    helper.wait("the status", |r| r.ready().then_some(()));
    // Autoconnect at login: no interaction, no prompt.
    let call = helper.nm().ask_agent("HomeNet", "802-11-wireless-security", 0);
    assert_eq!(call.wait(), Err("NoSecrets".into()));
    // Another program's settings (a VPN, a modem).
    let call = helper.nm().ask_agent("Work", "vpn", ALLOW_INTERACTION);
    assert_eq!(call.wait(), Err("NoSecrets".into()));
    helper.quiet(Duration::from_millis(200));
    assert!(helper.replica.prompts.is_empty());
    // With interaction: a prompt; withdrawn by NetworkManager: gone, and the call ends as withdrawn.
    let call = helper
        .nm()
        .ask_agent("HomeNet", "802-11-wireless-security", ALLOW_INTERACTION);
    let prompt = helper.wait("the prompt", |r| r.prompts.values().next().cloned());
    assert!(!prompt.retry);
    helper.nm().cancel_agent("HomeNet", "802-11-wireless-security");
    helper.wait("the prompt to go", |r| r.prompts.is_empty().then_some(()));
    assert_eq!(call.wait(), Err("AgentCanceled".into()));

    // A second request for the same profile replaces the first, which is withdrawn.
    let first = helper
        .nm()
        .ask_agent("HomeNet", "802-11-wireless-security", ALLOW_INTERACTION);
    let first_prompt = helper.wait("a prompt", |r| r.prompts.values().next().cloned());
    let second = helper
        .nm()
        .ask_agent("HomeNet", "802-11-wireless-security", REQUEST_NEW);
    assert_eq!(first.wait(), Err("AgentCanceled".into()));
    let second_prompt = helper.wait("the replacement", |r| {
        r.prompts.values().find(|prompt| prompt.id != first_prompt.id).cloned()
    });
    assert!(second_prompt.retry);
    // Answering it gives the secret to the call that is still held.
    helper.send(ToHelper::PromptSecret {
        prompt: PromptRef::Net(second_prompt.id),
        secret: secret(TEST_PASSWORD),
    });
    assert_eq!(second.wait(), Ok(true));
    helper.finish();
}

#[test]
fn one_prompt_is_shown_three_wait_and_the_next_request_is_refused() {
    use skarn_testkit::networkmanager::secret_flags::ALLOW_INTERACTION;
    let Some(mut helper) = Harness::start(true, true, |nm| {
        lab_with_passwords(nm);
        for name in ["A", "B", "C", "D", "E"] {
            nm.add_profile(ProfileSpec::wifi(name).psk(TEST_PASSWORD));
        }
    }) else {
        return;
    };
    helper.wait("the status", |r| r.ready().then_some(()));
    let calls: Vec<_> = ["A", "B", "C", "D"]
        .iter()
        .map(|name| {
            helper
                .nm()
                .ask_agent(name, "802-11-wireless-security", ALLOW_INTERACTION)
        })
        .collect();
    helper.wait("the first prompt", |r| (r.prompts.len() == 1).then_some(()));
    helper.quiet(Duration::from_millis(300));
    assert_eq!(helper.replica.prompts.len(), 1, "one at a time");
    let refused = helper
        .nm()
        .ask_agent("E", "802-11-wireless-security", ALLOW_INTERACTION);
    assert_eq!(refused.wait(), Err("NoSecrets".into()), "beyond the queue");
    assert!(
        calls.iter().all(|call| call.finished().is_none()),
        "the four are still held"
    );
    // Cancelling the one shown shows the next.
    let first = helper.replica.prompts.values().next().unwrap().id;
    helper
        .request(Req::PromptDecision {
            prompt: PromptRef::Net(first),
            accept: false,
            trust: false,
        })
        .unwrap();
    helper.wait("the next prompt", |r| {
        (r.prompts.len() == 1 && !r.prompts.contains_key(&first)).then_some(())
    });
    helper.finish();
}

#[test]
fn a_locked_session_answers_no_secrets_and_withdraws_what_was_shown() {
    use skarn_testkit::networkmanager::secret_flags::ALLOW_INTERACTION;
    let Some(mut helper) = Harness::start(true, true, lab_with_passwords) else {
        return;
    };
    helper.wait("the status", |r| r.ready().then_some(()));
    let shown = helper
        .nm()
        .ask_agent("HomeNet", "802-11-wireless-security", ALLOW_INTERACTION);
    helper.wait("the prompt", |r| (!r.prompts.is_empty()).then_some(()));
    helper.send(ToHelper::LockState { locked: true });
    helper.wait("the prompt to go", |r| r.prompts.is_empty().then_some(()));
    assert_eq!(shown.wait(), Err("UserCanceled".into()));
    let later = helper
        .nm()
        .ask_agent("HomeNet", "802-11-wireless-security", ALLOW_INTERACTION);
    assert_eq!(later.wait(), Err("NoSecrets".into()));
    assert!(helper.replica.prompts.is_empty());
    helper.finish();
}

#[test]
fn the_agent_follows_its_configuration_and_the_daemon() {
    // `agent = false`: no object, no registration, and the status says so.
    let Some(mut helper) = Harness::start(true, true, lab) else {
        return;
    };
    helper.wait("registered", |r| {
        (r.ready() && r.status.as_ref().unwrap().agent == skarn_panel_proto::panel::AgentState::Registered)
            .then_some(())
    });
    let dir = helper.dir.path().to_owned();
    helper.send(ToHelper::Config(config(
        &dir,
        Some(NetworkSettings {
            scan_seconds: 10,
            agent: false,
        }),
    )));
    helper.wait("disabled", |r| {
        r.status
            .as_ref()
            .is_some_and(|s| {
                s.agent
                    == skarn_panel_proto::panel::AgentState::NotRegistered(skarn_panel_proto::panel::AgentWhy::Disabled)
            })
            .then_some(())
    });
    skarn_testkit::wait_until("the agent to unregister", WAIT, || {
        helper.nm().agents().is_empty().then_some(())
    });
    helper.finish();

    // A refused registration (not in a session) is retried and says why.
    let Some(mut helper) = Harness::start(true, true, |nm| {
        lab(nm);
        nm.refuse_agents(true);
    }) else {
        return;
    };
    helper.wait("refused", |r| {
        r.status
            .as_ref()
            .is_some_and(|s| {
                s.agent
                    == skarn_panel_proto::panel::AgentState::NotRegistered(
                        skarn_panel_proto::panel::AgentWhy::NoSession,
                    )
            })
            .then_some(())
    });
    helper.nm().refuse_agents(false);
    helper.wait("registered after the retry", |r| {
        r.status
            .as_ref()
            .is_some_and(|s| s.agent == skarn_panel_proto::panel::AgentState::Registered)
            .then_some(())
    });
    // NetworkManager restarts: the agent registers again.
    let before = helper.nm().agent_registrations().len();
    helper.nm().stop();
    helper.nm().start_again();
    skarn_testkit::wait_until("the agent to register again", WAIT, || {
        (helper.nm().agent_registrations().len() > before).then_some(())
    });
    helper.finish();
}

#[test]
fn a_hidden_network_is_added_with_the_hidden_flag_and_no_access_point() {
    let Some(mut helper) = Harness::start(true, true, |nm| {
        lab(nm);
        nm.set_expected_psk("Ghost", TEST_PASSWORD);
    }) else {
        return;
    };
    helper.wait("the rows", |r| (r.ready() && r.row("HomeNet").is_some()).then_some(()));
    helper.send(ToHelper::NetConnectHidden {
        ssid: b"Ghost".to_vec(),
        security: skarn_panel_proto::panel::HiddenSecurity::WpaPsk,
        secret: Some(secret(TEST_PASSWORD)),
    });
    skarn_testkit::wait_until("the call", WAIT, || {
        helper
            .nm()
            .calls()
            .iter()
            .find(|call| call.starts_with("AddAndActivateConnection "))
            .cloned()
    });
    let calls = helper.nm().calls();
    let add = calls
        .iter()
        .find(|call| call.starts_with("AddAndActivateConnection "))
        .unwrap();
    assert!(
        add.contains("ssid=Ghost")
            && add.contains("key-mgmt=wpa-psk")
            && add.contains("hidden=true")
            && add.ends_with("ap=/"),
        "{add}"
    );
    assert_eq!(
        helper.nm().profile_bool("Ghost", "802-11-wireless", "hidden"),
        Some(true)
    );
    helper.wait("connected", |r| {
        r.row("Ghost")
            .filter(|row| row.conn == ConnState::Activated)
            .map(|_| ())
    });
    assert!(helper.replica.row("Ghost").unwrap().hidden);

    // An open hidden network: no security section, no secret.
    helper.send(ToHelper::NetConnectHidden {
        ssid: b"Quiet".to_vec(),
        security: skarn_panel_proto::panel::HiddenSecurity::Open,
        secret: None,
    });
    skarn_testkit::wait_until("the open call", WAIT, || {
        helper
            .nm()
            .calls()
            .iter()
            .find(|call| call.starts_with("AddAndActivateConnection ssid=Quiet"))
            .cloned()
    });
    assert!(
        helper
            .nm()
            .calls()
            .iter()
            .any(|call| call.contains("ssid=Quiet key-mgmt=- secret=none") && call.contains("hidden=true"))
    );
    // A hidden network whose profile exists is activated, not added twice.
    helper.nm().add_profile(ProfileSpec::wifi("Known").hidden());
    helper.wait("the profile", |r| r.row("Known").map(|_| ()));
    let adds = helper.nm().count_calls("AddAndActivateConnection");
    helper.send(ToHelper::NetConnectHidden {
        ssid: b"Known".to_vec(),
        security: skarn_panel_proto::panel::HiddenSecurity::Open,
        secret: None,
    });
    skarn_testkit::wait_until("the activation", WAIT, || {
        helper
            .nm()
            .calls()
            .iter()
            .find(|call| call.starts_with("ActivateConnection Known"))
            .cloned()
    });
    assert_eq!(helper.nm().count_calls("AddAndActivateConnection"), adds);
    helper.finish();
}

/// What the helper logged, at every level, while this test binary ran.
#[derive(Clone, Default)]
struct Captured(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);

impl std::io::Write for Captured {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for Captured {
    type Writer = Captured;

    fn make_writer(&'a self) -> Captured {
        self.clone()
    }
}

/// 05 §4.2 rule 2: a whole connect with a recognisable password (typed first, refused, answered at
/// the prompt) leaves it nowhere: not in the log at any level, not in what the fake saw as text.
#[test]
fn a_password_is_in_no_log_and_in_no_call_text() {
    const TYPED: &str = "unique-typed-secret-4711";
    let captured = Captured::default();
    let subscriber = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::TRACE)
        .with_ansi(false)
        .with_writer(captured.clone())
        .finish();
    // Global: the helper runs on a thread of its own.
    let _ = tracing::subscriber::set_global_default(subscriber);

    let Some(mut helper) = Harness::start(true, true, lab_with_passwords) else {
        return;
    };
    helper.wait("the rows", |r| {
        (r.ready() && r.row("Neighbour").is_some()).then_some(())
    });
    let neighbour = helper.row_id("Neighbour");
    helper.send(ToHelper::NetConnectSecret {
        row: neighbour,
        secret: secret(TYPED),
    });
    let prompt = helper.wait("the prompt", |r| r.prompts.values().next().cloned());
    helper.send(ToHelper::PromptSecret {
        prompt: PromptRef::Net(prompt.id),
        secret: secret(TEST_PASSWORD),
    });
    helper.wait("connected", |r| {
        r.rows
            .get(&neighbour)
            .filter(|row| row.conn == ConnState::Activated)
            .map(|_| ())
    });
    // A secret for a prompt that is gone is dropped without a word.
    helper.send(ToHelper::PromptSecret {
        prompt: PromptRef::Net(prompt.id),
        secret: secret(TYPED),
    });
    helper.quiet(Duration::from_millis(300));
    let calls = helper.nm().calls().join("\n");
    helper.finish();

    let log = String::from_utf8_lossy(&captured.0.lock().unwrap()).into_owned();
    assert!(!log.is_empty(), "the capture works: the helper logged something");
    for password in [TYPED, TEST_PASSWORD] {
        assert!(!log.contains(password), "a password is in the helper's log");
        assert!(!calls.contains(password), "a password is in what the fake recorded");
    }
}
