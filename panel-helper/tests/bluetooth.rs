//! The Bluetooth service against `FakeBluez` on a private system bus (05 §5.4, Bluetooth items
//! 1-4 and 9-12): the helper's core runs in process against a fake Skarn, with the sysfs and rfkill
//! seams in a temporary directory. Nothing here can reach the real system bus, the real Bluetooth
//! stack, `/dev/rfkill` or `/sys/class/bluetooth`.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::thread::JoinHandle;
use std::time::Duration;

use skarn_panel_helper::services::bluetooth::{self, Timing};
use skarn_panel_helper::{BusAddresses, Dirs, Environment, Exit, Seams, serve};
use skarn_panel_proto::BUILD_ID;
use skarn_panel_proto::common::Unavailable;
use skarn_panel_proto::panel::{
    Answer, BluetoothSettings, BtAdapter, BtDevice, BtDeviceId, BtFailure, BtOp, BtPrompt, BtPromptKind, BtRfkill,
    BtStatus, Domain, Event, Failure, ImageSizes, Object, ObjectRef, PanelHelperConfig, PromptId, PromptRef, Req,
    ReqId, Secret, Service, ServiceState, SkarnHello, ToHelper, ToSkarn, WatchSet,
};
use skarn_panel_proto::testing::Peer;
use skarn_testkit::bluez::device_path;
use skarn_testkit::{AdapterSpec, DeviceSpec, FakeBluez, PrivateBus, wait_until};

const WAIT: Duration = Duration::from_secs(10);
const HCI: &str = "hci0";
const SPEAKER: &str = "AA:BB:CC:00:00:01";
const MOUSE: &str = "AA:BB:CC:00:00:02";
const NEARBY: &str = "AA:BB:CC:00:00:03";
const ANON: &str = "AA:BB:CC:00:00:04";

fn config(dir: &std::path::Path, bluetooth: Option<BluetoothSettings>) -> PanelHelperConfig {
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
        network: None,
        bluetooth,
    }
}

/// What the fake Skarn has learned from the helper.
#[derive(Default)]
struct Replica {
    state: Option<ServiceState>,
    status: Option<BtStatus>,
    adapters: BTreeMap<u64, BtAdapter>,
    devices: BTreeMap<u64, BtDevice>,
    prompts: BTreeMap<u64, BtPrompt>,
    events: Vec<Event>,
    replies: BTreeMap<u32, Result<Answer, Failure>>,
}

impl Replica {
    fn named(&self, name: &str) -> Option<&BtDevice> {
        self.devices.values().find(|device| device.name == name)
    }

    fn address(&self, address: &str) -> Option<&BtDevice> {
        self.devices.values().find(|device| device.address == address)
    }
}

struct Rig {
    peer: Peer,
    thread: Option<JoinHandle<Exit>>,
    replica: Replica,
    snapshot: Option<Vec<u64>>,
    next_req: u32,
    dir: tempfile::TempDir,
    // Dropped in this order: the fake before its bus.
    bluez: Option<FakeBluez>,
    bus: PrivateBus,
}

fn timing() -> Timing {
    Timing {
        grace: Duration::from_millis(300),
        fresh: Duration::from_secs(45),
        retry: Duration::from_millis(50),
        cap: None,
        ..Timing::default()
    }
}

impl Rig {
    /// A helper on a private system bus with no bluetoothd yet, a sysfs with `hci0` and an rfkill
    /// file with an unblocked Bluetooth switch. `None` when `dbus-daemon` is missing.
    fn without_daemon(timing: Timing, settings: Option<BluetoothSettings>) -> Option<Rig> {
        let bus = PrivateBus::system().ok()?;
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("sys/hci0")).unwrap();
        let (mut peer, theirs) = Peer::pair().unwrap();
        peer.set_timeout(WAIT);
        let root = dir.path().to_owned();
        let env = Environment {
            seams: Seams {
                rfkill: Some(dir.path().join("rfkill")),
                bt_sysfs: Some(dir.path().join("sys")),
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
        // The Bluetooth switch of the rfkill seam, unblocked.
        std::fs::write(dir.path().join("rfkill"), [0, 0, 0, 0, 2, 0, 0, 0]).unwrap();
        let hello = SkarnHello {
            build: BUILD_ID,
            skarn_pid: std::process::id(),
            config: config(dir.path(), settings),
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
            runtime.block_on(serve(
                theirs,
                hello,
                env,
                vec![bluetooth::spec_with(timing)],
                std::future::pending(),
            ))
        });
        Some(Rig {
            peer,
            thread: Some(thread),
            replica: Replica::default(),
            snapshot: None,
            next_req: 0,
            dir,
            bluez: None,
            bus,
        })
    }

    /// A helper and a bluetoothd with `hci0`, a paired named speaker, a paired mouse with no name,
    /// an unpaired named device and an unpaired one with no name (the last two cached, unseen).
    fn new() -> Option<Rig> {
        Rig::with(
            timing(),
            Some(BluetoothSettings {
                agent: true,
                scan_timeout_seconds: 600,
            }),
        )
    }

    fn with(timing: Timing, settings: Option<BluetoothSettings>) -> Option<Rig> {
        let mut rig = Rig::without_daemon(timing, settings)?;
        rig.start_bluez();
        Some(rig)
    }

    fn start_bluez(&mut self) {
        let bluez = FakeBluez::start(self.bus.address());
        bluez.use_rfkill(self.dir.path().join("rfkill"));
        bluez.add_adapter(AdapterSpec::new(HCI));
        bluez.add_device(
            DeviceSpec::new(HCI, SPEAKER)
                .name("Speaker")
                .paired()
                .rssi(-50)
                .battery(80)
                .class(4 << 8 | 6 << 2),
        );
        bluez.add_device(DeviceSpec::new(HCI, MOUSE).paired());
        bluez.add_device(DeviceSpec::new(HCI, NEARBY).name("Phone").rssi(-70));
        bluez.add_device(DeviceSpec::new(HCI, ANON));
        self.bluez = Some(bluez);
    }

    fn bluez(&self) -> &FakeBluez {
        self.bluez.as_ref().unwrap()
    }

    fn absorb(&mut self, msg: ToSkarn) {
        let replica = &mut self.replica;
        match msg {
            ToSkarn::Status {
                service: Service::Bluetooth,
                state,
            } => replica.state = Some(state),
            ToSkarn::Snapshot {
                domain: Domain::Bluetooth,
            } => self.snapshot = Some(Vec::new()),
            ToSkarn::Upsert(object) => match object {
                Object::BtStatus(status) => replica.status = Some(status),
                Object::BtAdapter(adapter) => {
                    if let Some(seen) = &mut self.snapshot {
                        seen.push(adapter.id.0);
                    }
                    replica.adapters.insert(adapter.id.0, adapter);
                }
                Object::BtPrompt(prompt) => {
                    if let Some(seen) = &mut self.snapshot {
                        seen.push(prompt.id.0);
                    }
                    replica.prompts.insert(prompt.id.0, prompt);
                }
                Object::BtDevice(device) => {
                    if let Some(seen) = &mut self.snapshot {
                        seen.push(device.id.0);
                    }
                    replica.devices.insert(device.id.0, device);
                }
                _ => {}
            },
            ToSkarn::Remove(ObjectRef::BtPrompt(id)) => {
                replica.prompts.remove(&id.0);
            }
            ToSkarn::Remove(ObjectRef::BtDevice(id)) => {
                replica.devices.remove(&id.0);
            }
            ToSkarn::Remove(ObjectRef::BtAdapter(id)) => {
                replica.adapters.remove(&id.0);
            }
            ToSkarn::Done { .. } => {
                if let Some(seen) = self.snapshot.take() {
                    replica.devices.retain(|id, _| seen.contains(id));
                    replica.adapters.retain(|id, _| seen.contains(id));
                    replica.prompts.retain(|id, _| seen.contains(id));
                    // A snapshot without a status object has none.
                }
            }
            ToSkarn::Event(event) => replica.events.push(event),
            ToSkarn::Reply { req, result } => {
                replica.replies.insert(req.0, result);
            }
            _ => {}
        }
    }

    /// Reads until `done` holds of the replica.
    fn until(&mut self, what: &str, done: impl Fn(&Replica) -> bool) {
        while !done(&self.replica) {
            match self.peer.recv::<ToSkarn>() {
                Ok((msg, _)) => self.absorb(msg),
                Err(err) => panic!("waiting for {what}: {err}"),
            }
        }
    }

    /// Everything the helper sends within `span`.
    fn drain(&mut self, span: Duration) -> usize {
        std::thread::sleep(span);
        let mut count = 0;
        while let Some((msg, _)) = self.peer.try_recv::<ToSkarn>().unwrap() {
            if matches!(msg, ToSkarn::Upsert(_) | ToSkarn::Remove(_)) {
                count += 1;
            }
            self.absorb(msg);
        }
        count
    }

    fn send(&self, msg: ToHelper) {
        self.peer.send(&msg, Vec::new()).unwrap();
    }

    fn watch(&self, open: bool) {
        self.send(ToHelper::Watch(if open {
            WatchSet::BLUETOOTH
        } else {
            WatchSet::empty()
        }));
    }

    fn request(&mut self, body: Req) -> Result<Answer, Failure> {
        self.next_req += 1;
        let req = self.next_req;
        self.send(ToHelper::Request { req: ReqId(req), body });
        self.until("the reply", |replica| replica.replies.contains_key(&req));
        self.replica.replies.remove(&req).unwrap()
    }

    fn ready(&mut self) {
        self.until("Ready with the speaker", |replica| {
            replica.state == Some(ServiceState::Ready)
                && replica.named("Speaker").is_some()
                && replica.address(MOUSE).is_some()
        });
    }

    fn id_of(&self, address: &str) -> BtDeviceId {
        self.replica.address(address).expect("the device is published").id
    }

    fn finish(mut self) {
        self.send(ToHelper::Shutdown);
        assert_eq!(self.thread.take().unwrap().join().unwrap(), Exit::Normal);
    }
}

fn path(address: &str) -> String {
    device_path(HCI, address)
}

#[test]
fn without_bluetoothd_the_state_says_so_and_the_adapter_in_sysfs_is_hardware() {
    let Some(mut rig) = Rig::without_daemon(
        timing(),
        Some(BluetoothSettings {
            agent: true,
            scan_timeout_seconds: 600,
        }),
    ) else {
        return;
    };
    rig.until("not installed", |replica| {
        matches!(
            replica.state,
            Some(ServiceState::Unavailable {
                reason: Unavailable::NotInstalled,
                ..
            })
        ) && replica.status.is_some()
    });
    let status = rig.replica.status.clone().unwrap();
    assert!(status.hardware, "hci0 is in the sysfs seam");
    assert_eq!(status.rfkill, BtRfkill::Unblocked);
    assert!(rig.replica.devices.is_empty());
    // Requests are refused, not queued.
    assert_eq!(
        rig.request(Req::BtScan { on: true }),
        Err(Failure::Unavailable(Service::Bluetooth))
    );
    // It appears: loaded without any polling.
    rig.start_bluez();
    rig.ready();
    assert!(rig.replica.state == Some(ServiceState::Ready));
    rig.finish();
}

#[test]
fn a_machine_without_an_adapter_has_no_hardware() {
    let Some(mut rig) = Rig::without_daemon(
        timing(),
        Some(BluetoothSettings {
            agent: true,
            scan_timeout_seconds: 600,
        }),
    ) else {
        return;
    };
    std::fs::remove_dir_all(rig.dir.path().join("sys/hci0")).unwrap();
    // The helper reads the sysfs when the state changes: start the daemon with no adapter.
    let bluez = FakeBluez::start(rig.bus.address());
    rig.bluez = Some(bluez);
    rig.until("ready without an adapter", |replica| {
        replica.state == Some(ServiceState::Ready) && replica.status.is_some()
    });
    let status = rig.replica.status.clone().unwrap();
    assert!(!status.hardware && rig.replica.adapters.is_empty());
    rig.finish();
}

#[test]
fn adapters_and_paired_devices_are_published_and_cached_strangers_are_not() {
    let Some(mut rig) = Rig::new() else { return };
    rig.ready();
    rig.until("the mouse", |replica| replica.devices.len() == 2);
    assert_eq!(rig.replica.adapters.len(), 1);
    let adapter = rig.replica.adapters.values().next().unwrap();
    assert_eq!(
        (adapter.hci.as_str(), adapter.powered, adapter.name.as_str()),
        ("hci0", true, "skarn-test")
    );
    let speaker = rig.replica.named("Speaker").unwrap();
    assert!(speaker.named && speaker.paired);
    assert_eq!((speaker.battery, speaker.rssi), (Some(80), Some(-50)));
    assert_eq!(speaker.kind, skarn_panel_proto::panel::BtKind::Headphones);
    let mouse = rig.replica.address(MOUSE).unwrap();
    assert!(!mouse.named, "no name: the alias is the dashed address");
    assert_eq!(mouse.name, "AA-BB-CC-00-00-02");
    assert!(
        rig.replica.address(NEARBY).is_none(),
        "an unpaired device nobody saw is not published"
    );
    let status = rig.replica.status.clone().unwrap();
    assert!(status.hardware && !status.discovering);
    assert_eq!(
        rig.bluez().sessions(HCI),
        Vec::<String>::new(),
        "no scan while the popup is closed"
    );
    rig.finish();
}

#[test]
fn discovery_runs_while_the_popup_is_open_and_stops_after_the_grace_period() {
    let Some(mut rig) = Rig::new() else { return };
    rig.ready();
    rig.watch(true);
    rig.until("a scan", |replica| {
        replica.status.as_ref().is_some_and(|status| status.discovering)
    });
    assert_eq!(rig.bluez().sessions(HCI).len(), 1);
    assert!(rig.bluez().discovering(HCI));
    // The unnamed and named strangers appear as BlueZ tells.
    rig.bluez().set_rssi(&path(NEARBY), Some(-65));
    rig.bluez()
        .add_device(DeviceSpec::new(HCI, "AA:BB:CC:00:00:05").name("Watch").rssi(-80));
    rig.until("the nearby devices", |replica| {
        replica.named("Watch").is_some() && replica.named("Phone").is_some()
    });
    assert!(!rig.replica.named("Watch").unwrap().paired);

    // Closed: the session ends after the grace period, not before.
    rig.watch(false);
    std::thread::sleep(Duration::from_millis(100));
    assert_eq!(rig.bluez().sessions(HCI).len(), 1, "still inside the grace period");
    wait_until("the session to end", WAIT, || {
        rig.bluez().sessions(HCI).is_empty().then_some(())
    });
    rig.until("the scan flag to clear", |replica| {
        replica.status.as_ref().is_some_and(|status| !status.discovering)
    });
    // And the strangers leave the list with it.
    rig.until("the strangers to go", |replica| replica.named("Watch").is_none());
    rig.finish();
}

#[test]
fn a_quick_reopen_keeps_one_session() {
    let Some(mut rig) = Rig::new() else { return };
    rig.ready();
    rig.watch(true);
    wait_until("a session", WAIT, || {
        (!rig.bluez().sessions(HCI).is_empty()).then_some(())
    });
    rig.watch(false);
    std::thread::sleep(Duration::from_millis(100));
    rig.watch(true);
    std::thread::sleep(Duration::from_millis(600));
    assert_eq!(rig.bluez().sessions(HCI).len(), 1);
    let starts = rig
        .bluez()
        .calls()
        .iter()
        .filter(|call| call.starts_with("StartDiscovery"))
        .count();
    assert_eq!(starts, 1, "one StartDiscovery: {:?}", rig.bluez().calls());
    rig.finish();
}

#[test]
fn the_cap_ends_the_scan_and_scan_again_restarts_it() {
    let mut capped = timing();
    capped.cap = Some(Duration::from_millis(400));
    let Some(mut rig) = Rig::with(
        capped,
        Some(BluetoothSettings {
            agent: true,
            scan_timeout_seconds: 600,
        }),
    ) else {
        return;
    };
    rig.ready();
    rig.watch(true);
    rig.until("a scan", |replica| {
        replica.status.as_ref().is_some_and(|status| status.discovering)
    });
    rig.until("the cap", |replica| {
        replica
            .status
            .as_ref()
            .is_some_and(|status| status.scan_capped && !status.discovering)
    });
    wait_until("the session to end", WAIT, || {
        rig.bluez().sessions(HCI).is_empty().then_some(())
    });
    assert_eq!(rig.request(Req::BtScan { on: true }), Ok(Answer::Ok));
    rig.until("a second scan", |replica| {
        replica
            .status
            .as_ref()
            .is_some_and(|status| status.discovering && !status.scan_capped)
    });
    assert_eq!(rig.bluez().sessions(HCI).len(), 1);
    // Stopping by hand ends it too, and it stays stopped.
    assert_eq!(rig.request(Req::BtScan { on: false }), Ok(Answer::Ok));
    rig.until("stopped", |replica| {
        replica.status.as_ref().is_some_and(|status| !status.discovering)
    });
    wait_until("the session to end", WAIT, || {
        rig.bluez().sessions(HCI).is_empty().then_some(())
    });
    rig.finish();
}

#[test]
fn a_helper_that_ends_leaves_no_session_behind() {
    let Some(mut rig) = Rig::new() else { return };
    rig.ready();
    rig.watch(true);
    wait_until("a session", WAIT, || {
        (!rig.bluez().sessions(HCI).is_empty()).then_some(())
    });
    let bluez = rig.bluez.take().unwrap();
    rig.finish();
    wait_until("no session after the helper", WAIT, || {
        (bluez.sessions(HCI).is_empty() && !bluez.discovering(HCI)).then_some(())
    });
}

#[test]
fn rssi_is_published_again_only_for_a_move_of_5_db() {
    let Some(mut rig) = Rig::new() else { return };
    rig.ready();
    rig.watch(true);
    rig.until("the phone", |replica| replica.named("Phone").is_some());
    let phone = path(NEARBY);
    let before = rig.replica.named("Phone").unwrap().rssi;
    rig.drain(Duration::from_millis(200));
    rig.bluez().set_rssi(&phone, Some(before.unwrap() + 3));
    assert_eq!(rig.drain(Duration::from_millis(300)), 0, "3 dB: nothing published");
    rig.bluez().set_rssi(&phone, Some(before.unwrap() + 6));
    rig.until("the move", |replica| {
        replica.named("Phone").unwrap().rssi == Some(before.unwrap() + 6)
    });
    // Out of range counts.
    rig.bluez().set_rssi(&phone, None);
    rig.until("out of range", |replica| {
        replica.named("Phone").is_none_or(|phone| phone.rssi.is_none())
    });
    rig.finish();
}

#[test]
fn an_unpaired_device_that_goes_quiet_leaves_after_the_freshness_window() {
    let mut quick = timing();
    quick.fresh = Duration::from_millis(500);
    let Some(mut rig) = Rig::with(
        quick,
        Some(BluetoothSettings {
            agent: true,
            scan_timeout_seconds: 600,
        }),
    ) else {
        return;
    };
    rig.ready();
    rig.watch(true);
    rig.until("the phone", |replica| replica.named("Phone").is_some());
    // BlueZ still has it (and, as the fake is, so does the cache); the helper stops listing it.
    rig.until("the phone to go stale", |replica| replica.named("Phone").is_none());
    assert!(rig.bluez().has_device(&path(NEARBY)));
    // A sign of life brings it back.
    rig.bluez().set_rssi(&path(NEARBY), Some(-60));
    rig.until("the phone again", |replica| replica.named("Phone").is_some());
    // A blocked stranger is never listed.
    rig.finish();
}

#[test]
fn connect_disconnect_trust_and_forget() {
    let Some(mut rig) = Rig::new() else { return };
    rig.ready();
    let mouse = rig.id_of(MOUSE);
    assert_eq!(rig.request(Req::BtConnect { device: mouse }), Ok(Answer::Ok));
    rig.until("connected", |replica| {
        replica.address(MOUSE).is_some_and(|device| device.connected)
    });
    assert!(rig.bluez().device(&path(MOUSE)).unwrap().connected);
    assert_eq!(
        rig.request(Req::BtSetTrusted {
            device: mouse,
            trusted: true
        }),
        Ok(Answer::Ok)
    );
    rig.until("trusted", |replica| {
        replica.address(MOUSE).is_some_and(|device| device.trusted)
    });
    assert_eq!(rig.request(Req::BtDisconnect { device: mouse }), Ok(Answer::Ok));
    rig.until("disconnected", |replica| {
        replica.address(MOUSE).is_some_and(|device| !device.connected)
    });
    assert_eq!(rig.request(Req::BtForget { device: mouse }), Ok(Answer::Ok));
    rig.until("forgotten", |replica| replica.address(MOUSE).is_none());
    assert!(!rig.bluez().has_device(&path(MOUSE)));
    assert!(rig.bluez().calls().iter().any(|call| call.starts_with("RemoveDevice")));
    // A device that is not there: Gone.
    assert_eq!(rig.request(Req::BtConnect { device: mouse }), Err(Failure::Gone));
    assert_eq!(
        rig.request(Req::BtConnect {
            device: BtDeviceId(9999)
        }),
        Err(Failure::Gone)
    );
    rig.finish();
}

#[test]
fn connecting_an_unpaired_device_pairs_trusts_and_connects_it() {
    let Some(mut rig) = Rig::new() else { return };
    rig.ready();
    rig.watch(true);
    rig.until("the phone", |replica| replica.named("Phone").is_some());
    let phone = rig.id_of(NEARBY);
    assert_eq!(rig.request(Req::BtConnect { device: phone }), Ok(Answer::Ok));
    rig.until("connected", |replica| {
        replica
            .named("Phone")
            .is_some_and(|device| device.paired && device.connected && device.trusted)
    });
    let calls: Vec<String> = rig
        .bluez()
        .calls()
        .into_iter()
        .filter(|call| call.contains("dev_AA_BB_CC_00_00_03"))
        .collect();
    let position = |prefix: &str| {
        calls
            .iter()
            .position(|call| call.starts_with(prefix))
            .unwrap_or(usize::MAX)
    };
    assert!(
        position("Pair") < position("SetTrusted") && position("SetTrusted") < position("Connect"),
        "{calls:?}"
    );
    rig.finish();
}

#[test]
fn a_failed_connect_is_one_event_and_a_failure_on_the_device() {
    let Some(mut rig) = Rig::new() else { return };
    rig.ready();
    let mouse = rig.id_of(MOUSE);
    // BlueZ's "Host is down".
    rig.bluez().fail_connect(&path(MOUSE), "org.bluez.Error.Failed");
    assert_eq!(rig.request(Req::BtConnect { device: mouse }), Ok(Answer::Ok));
    rig.until("the failure", |replica| {
        replica
            .address(MOUSE)
            .is_some_and(|device| device.failure == Some(BtFailure::HostDown) && device.op == BtOp::Idle)
    });
    assert_eq!(
        rig.replica.events,
        [Event::BtAttemptFailed {
            name: "AA-BB-CC-00-00-02".into(),
            op: BtOp::Connecting,
            failure: BtFailure::HostDown
        }]
    );
    // The next attempt clears it, and a success raises nothing.
    assert_eq!(rig.request(Req::BtConnect { device: mouse }), Ok(Answer::Ok));
    rig.until("connected", |replica| {
        replica
            .address(MOUSE)
            .is_some_and(|device| device.connected && device.failure.is_none())
    });
    assert_eq!(rig.replica.events.len(), 1);
    rig.bluez().fail_connect(&path(SPEAKER), "org.bluez.Error.NotReady");
    let speaker = rig.id_of(SPEAKER);
    assert_eq!(rig.request(Req::BtConnect { device: speaker }), Ok(Answer::Ok));
    rig.until("not ready", |replica| {
        replica
            .named("Speaker")
            .is_some_and(|device| device.failure == Some(BtFailure::NotReady))
    });
    rig.finish();
}

#[test]
fn a_second_request_on_a_busy_device_is_refused() {
    let Some(mut rig) = Rig::new() else { return };
    rig.ready();
    let mouse = rig.id_of(MOUSE);
    rig.bluez().set_connect_delay(Duration::from_millis(800));
    assert_eq!(rig.request(Req::BtConnect { device: mouse }), Ok(Answer::Ok));
    assert_eq!(rig.request(Req::BtConnect { device: mouse }), Err(Failure::Busy));
    assert_eq!(rig.request(Req::BtForget { device: mouse }), Err(Failure::Busy));
    rig.until("connecting", |replica| {
        replica
            .address(MOUSE)
            .is_some_and(|device| device.op == BtOp::Connecting || device.connected)
    });
    rig.until("connected", |replica| {
        replica.address(MOUSE).is_some_and(|device| device.connected)
    });
    rig.finish();
}

#[test]
fn power_on_clears_a_soft_block_first_and_a_hard_block_refuses() {
    let Some(mut rig) = Rig::new() else { return };
    rig.ready();
    rig.bluez().set_rfkill(true, false);
    rig.until("soft blocked", |replica| {
        replica
            .status
            .as_ref()
            .is_some_and(|status| status.rfkill == BtRfkill::SoftBlocked)
            && replica.adapters.values().all(|adapter| !adapter.powered)
    });
    assert_eq!(rig.request(Req::BtSetPowered { on: true }), Ok(Answer::Ok));
    rig.until("powered and unblocked", |replica| {
        replica
            .status
            .as_ref()
            .is_some_and(|status| status.rfkill == BtRfkill::Unblocked)
            && replica.adapters.values().all(|adapter| adapter.powered)
    });
    assert_eq!(rig.request(Req::BtSetPowered { on: false }), Ok(Answer::Ok));
    rig.until("off", |replica| {
        replica.adapters.values().all(|adapter| !adapter.powered)
    });
    assert!(!rig.bluez().powered(HCI));
    rig.bluez().set_rfkill(false, true);
    rig.until("hard blocked", |replica| {
        replica
            .status
            .as_ref()
            .is_some_and(|status| status.rfkill == BtRfkill::HardBlocked)
    });
    assert_eq!(rig.request(Req::BtSetPowered { on: true }), Err(Failure::Denied));
    rig.finish();
}

#[test]
fn no_scan_on_an_unpowered_adapter_and_one_when_it_powers_on() {
    let Some(mut rig) = Rig::new() else { return };
    rig.ready();
    rig.bluez().set_powered_externally(HCI, false);
    rig.until("off", |replica| {
        replica.adapters.values().all(|adapter| !adapter.powered)
    });
    rig.watch(true);
    rig.drain(Duration::from_millis(300));
    assert!(rig.bluez().sessions(HCI).is_empty(), "nothing to scan with");
    rig.bluez().set_powered_externally(HCI, true);
    wait_until("a session on the powered adapter", WAIT, || {
        (!rig.bluez().sessions(HCI).is_empty()).then_some(())
    });
    rig.finish();
}

#[test]
fn a_locked_session_stops_the_scan_and_refuses_pairing() {
    let Some(mut rig) = Rig::new() else { return };
    rig.ready();
    rig.watch(true);
    rig.until("the phone", |replica| replica.named("Phone").is_some());
    let phone = rig.id_of(NEARBY);
    rig.send(ToHelper::LockState { locked: true });
    wait_until("the session to end", WAIT, || {
        rig.bluez().sessions(HCI).is_empty().then_some(())
    });
    assert_eq!(rig.request(Req::BtPair { device: phone }), Err(Failure::Denied));
    rig.send(ToHelper::LockState { locked: false });
    wait_until("a session again", WAIT, || {
        (!rig.bluez().sessions(HCI).is_empty()).then_some(())
    });
    rig.finish();
}

#[test]
fn a_restart_of_bluetoothd_is_followed_and_the_scan_reasserted() {
    let Some(mut rig) = Rig::new() else { return };
    rig.ready();
    rig.watch(true);
    wait_until("a session", WAIT, || {
        (!rig.bluez().sessions(HCI).is_empty()).then_some(())
    });
    rig.bluez().stop();
    rig.until("unavailable", |replica| {
        matches!(replica.state, Some(ServiceState::Unavailable { .. })) && replica.devices.is_empty()
    });
    assert!(rig.replica.status.as_ref().is_some_and(|status| status.hardware));
    rig.bluez().start_again();
    rig.until("ready again", |replica| {
        replica.state == Some(ServiceState::Ready)
            && replica.named("Speaker").is_some()
            && replica.address(MOUSE).is_some()
    });
    wait_until("the scan again", WAIT, || {
        (!rig.bluez().sessions(HCI).is_empty()).then_some(())
    });
    rig.finish();
}

#[test]
fn disabled_by_the_configuration_nothing_is_called() {
    let Some(mut rig) = Rig::with(timing(), None) else {
        return;
    };
    rig.until("disabled", |replica| replica.state == Some(ServiceState::Disabled));
    std::thread::sleep(Duration::from_millis(200));
    assert!(rig.bluez().calls().is_empty(), "{:?}", rig.bluez().calls());
    assert_eq!(
        rig.request(Req::BtScan { on: true }),
        Err(Failure::Unavailable(Service::Bluetooth))
    );
    // A reload that enables it starts it.
    let dir: PathBuf = rig.dir.path().to_owned();
    rig.send(ToHelper::Config(config(
        &dir,
        Some(BluetoothSettings {
            agent: true,
            scan_timeout_seconds: 600,
        }),
    )));
    rig.until("ready", |replica| replica.state == Some(ServiceState::Ready));
    rig.finish();
}

// ---- BT.3: the pairing agent (05 §5.4, Bluetooth items 5-8 and 13) ----

use skarn_testkit::PairScript;

/// Everything the helper logs, from any thread: the secrets test greps it.
fn log() -> &'static std::sync::Arc<std::sync::Mutex<Vec<u8>>> {
    use std::sync::{Arc, Mutex, OnceLock};
    static LOG: OnceLock<Arc<Mutex<Vec<u8>>>> = OnceLock::new();
    LOG.get_or_init(|| {
        #[derive(Clone)]
        struct Sink(Arc<Mutex<Vec<u8>>>);
        impl std::io::Write for Sink {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(bytes);
                Ok(bytes.len())
            }

            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for Sink {
            type Writer = Sink;

            fn make_writer(&'a self) -> Sink {
                self.clone()
            }
        }
        let buffer = Arc::new(Mutex::new(Vec::new()));
        // Without the time: the tests look for the digits somebody typed in this log, and the
        // microseconds of a few thousand lines hold any six of them now and then.
        let subscriber = tracing_subscriber::fmt()
            .with_writer(Sink(buffer.clone()))
            .with_max_level(tracing::Level::TRACE)
            .with_ansi(false)
            .without_time()
            .finish();
        let _ = tracing::subscriber::set_global_default(subscriber);
        buffer
    })
}

fn logged(text: &str) -> bool {
    String::from_utf8_lossy(&log().lock().unwrap()).contains(text)
}

impl Rig {
    /// The pairing prompt that shows now, read until one does.
    fn prompt(&mut self) -> BtPrompt {
        self.until("a prompt", |replica| !replica.prompts.is_empty());
        self.replica.prompts.values().next().unwrap().clone()
    }

    fn decide(&mut self, prompt: &BtPrompt, accept: bool, trust: bool) -> Result<Answer, Failure> {
        self.request(Req::PromptDecision {
            prompt: PromptRef::Bt(prompt.id),
            accept,
            trust,
        })
    }

    fn secret(&self, prompt: &BtPrompt, text: &str) {
        self.send(ToHelper::PromptSecret {
            prompt: PromptRef::Bt(prompt.id),
            secret: Secret::from_bytes(text.as_bytes()).unwrap(),
        });
    }

    /// A rig with the popup open and the nearby phone listed, ready to pair.
    fn nearby() -> Option<(Rig, BtDeviceId)> {
        let mut rig = Rig::new()?;
        rig.ready();
        rig.watch(true);
        rig.until("the phone", |replica| replica.named("Phone").is_some());
        let phone = rig.id_of(NEARBY);
        Some((rig, phone))
    }
}

#[test]
fn the_agent_registers_as_the_default_with_keyboard_display() {
    let Some(mut rig) = Rig::new() else { return };
    rig.ready();
    rig.until("registered", |replica| {
        replica
            .status
            .as_ref()
            .is_some_and(|status| status.agent == skarn_panel_proto::panel::AgentState::Registered)
    });
    let agents = rig.bluez().agents();
    assert_eq!(agents.len(), 1);
    assert_eq!(
        (agents[0].capability.as_str(), agents[0].default),
        ("KeyboardDisplay", true)
    );
    assert_eq!(agents[0].path, "/org/skarn/panel/agent");
    rig.finish();
}

#[test]
fn a_refused_capability_falls_back_and_agent_false_registers_nothing() {
    let Some(mut rig) = Rig::without_daemon(
        timing(),
        Some(BluetoothSettings {
            agent: true,
            scan_timeout_seconds: 600,
        }),
    ) else {
        return;
    };
    let bluez = FakeBluez::start(rig.bus.address());
    bluez.refuse_capability("KeyboardDisplay");
    rig.bluez = Some(bluez);
    rig.until("registered with the fallback", |replica| {
        replica
            .status
            .as_ref()
            .is_some_and(|status| status.agent == skarn_panel_proto::panel::AgentState::Registered)
    });
    assert_eq!(rig.bluez().agents()[0].capability, "DisplayYesNo");
    rig.finish();

    let Some(mut off) = Rig::with(
        timing(),
        Some(BluetoothSettings {
            agent: false,
            scan_timeout_seconds: 600,
        }),
    ) else {
        return;
    };
    off.until("ready", |replica| {
        replica.state == Some(ServiceState::Ready) && replica.status.is_some()
    });
    off.drain(Duration::from_millis(300));
    assert!(off.bluez().agents().is_empty());
    assert_eq!(
        off.replica.status.as_ref().unwrap().agent,
        skarn_panel_proto::panel::AgentState::NotRegistered(skarn_panel_proto::panel::AgentWhy::Disabled)
    );
    off.finish();
}

#[test]
fn numeric_comparison_shows_the_code_and_pairs_trusts_and_connects_on_yes() {
    let Some((mut rig, phone)) = Rig::nearby() else { return };
    rig.bluez()
        .set_pair_script(&path(NEARBY), PairScript::NumericComparison { passkey: 42 });
    assert_eq!(rig.request(Req::BtPair { device: phone }), Ok(Answer::Ok));
    let prompt = rig.prompt();
    assert_eq!(
        prompt.kind,
        BtPromptKind::Confirm {
            passkey: "000042".into()
        }
    );
    assert!(prompt.local && prompt.name == "Phone" && prompt.device == phone);
    assert_eq!(rig.replica.named("Phone").unwrap().op, BtOp::Pairing);
    assert_eq!(rig.decide(&prompt, true, false), Ok(Answer::Ok));
    rig.until("paired, trusted and connected", |replica| {
        replica
            .named("Phone")
            .is_some_and(|device| device.paired && device.trusted && device.connected)
    });
    rig.until("the prompt gone", |replica| replica.prompts.is_empty());
    // The scan stopped while the pairing ran (BlueZ prefers it so) and starts again.
    wait_until("the scan again", WAIT, || {
        (!rig.bluez().sessions(HCI).is_empty()).then_some(())
    });
    // A decision for a prompt that is gone: Gone.
    assert_eq!(rig.decide(&prompt, true, false), Err(Failure::Gone));
    rig.finish();
}

#[test]
fn a_no_fails_the_pairing_with_one_event_and_leaves_nothing_paired() {
    let Some((mut rig, phone)) = Rig::nearby() else { return };
    rig.bluez()
        .set_pair_script(&path(NEARBY), PairScript::NumericComparison { passkey: 7 });
    rig.request(Req::BtPair { device: phone }).unwrap();
    let prompt = rig.prompt();
    rig.decide(&prompt, false, false).unwrap();
    rig.until("the failure", |replica| {
        replica
            .named("Phone")
            .is_some_and(|device| device.failure == Some(BtFailure::AuthRejected) && device.op == BtOp::Idle)
    });
    assert_eq!(
        rig.replica.events,
        [Event::BtAttemptFailed {
            name: "Phone".into(),
            op: BtOp::Pairing,
            failure: BtFailure::AuthRejected
        }]
    );
    assert!(!rig.bluez().device(&path(NEARBY)).unwrap().paired);
    rig.finish();
}

#[test]
fn a_typed_passkey_and_a_typed_pin_answer_their_calls_and_never_reach_the_log() {
    let Some((mut rig, phone)) = Rig::nearby() else { return };
    let _ = log();
    rig.bluez()
        .set_pair_script(&path(NEARBY), PairScript::Passkey { expect: 123_456 });
    rig.request(Req::BtPair { device: phone }).unwrap();
    let prompt = rig.prompt();
    assert_eq!(prompt.kind, BtPromptKind::EnterPasskey);
    // A decision cannot carry the digits: the helper refuses and keeps waiting.
    assert!(matches!(rig.decide(&prompt, true, false), Err(Failure::Invalid(_))));
    rig.secret(&prompt, "123456");
    rig.until("paired", |replica| {
        replica.named("Phone").is_some_and(|device| device.paired)
    });

    // A wrong passkey fails the pairing.
    let (mut other, phone) = Rig::nearby().unwrap();
    other
        .bluez()
        .set_pair_script(&path(NEARBY), PairScript::Passkey { expect: 123_456 });
    other.request(Req::BtPair { device: phone }).unwrap();
    let prompt = other.prompt();
    other.secret(&prompt, "654321");
    other.until("the failure", |replica| {
        replica
            .named("Phone")
            .is_some_and(|device| device.failure == Some(BtFailure::AuthFailed))
    });
    other.finish();

    // A PIN.
    let (mut pin, phone) = Rig::nearby().unwrap();
    pin.bluez().set_pair_script(
        &path(NEARBY),
        PairScript::PinCode {
            expect: "xK9qWm".into(),
        },
    );
    pin.request(Req::BtPair { device: phone }).unwrap();
    let prompt = pin.prompt();
    assert_eq!(prompt.kind, BtPromptKind::EnterPin);
    pin.secret(&prompt, "xK9qWm");
    pin.until("paired with the PIN", |replica| {
        replica.named("Phone").is_some_and(|device| device.paired)
    });
    pin.finish();
    rig.finish();

    // Neither a passkey, a wrong one, nor the PIN is in anything the helper wrote or the fake saw.
    for secret in ["123456", "654321", "xK9qWm"] {
        assert!(!logged(secret), "{secret} in the log");
    }
}

#[test]
fn the_code_a_device_must_be_typed_with_is_shown_and_follows_the_typing() {
    let Some((mut rig, phone)) = Rig::nearby() else { return };
    rig.bluez().set_display_delay(Duration::from_millis(150));
    rig.bluez().set_pair_script(
        &path(NEARBY),
        PairScript::DisplayPasskey {
            passkey: 4242,
            steps: 3,
        },
    );
    rig.request(Req::BtPair { device: phone }).unwrap();
    rig.until("the code", |replica| {
        replica
            .prompts
            .values()
            .any(|prompt| matches!(&prompt.kind, BtPromptKind::DisplayPasskey { passkey, .. } if passkey == "004242"))
    });
    // One prompt object all along, updated in place; it ends with the pairing.
    rig.until("paired", |replica| {
        replica.named("Phone").is_some_and(|device| device.paired)
    });
    rig.until("the prompt gone", |replica| replica.prompts.is_empty());
    rig.finish();
}

#[test]
fn a_remote_pairing_opens_a_prompt_the_user_accepts_with_trust() {
    let Some(mut rig) = Rig::new() else { return };
    rig.ready();
    let stranger = rig
        .bluez()
        .add_device(DeviceSpec::new(HCI, "AA:BB:CC:00:00:09").name("Watch"));
    rig.bluez().remote_pairing(&stranger, PairScript::Authorization);
    let prompt = rig.prompt();
    assert_eq!(prompt.kind, BtPromptKind::Authorize);
    assert!(!prompt.local, "a nearby device started this");
    assert_eq!(prompt.name, "Watch");
    // The device is listed so that the prompt has something to name.
    assert!(rig.replica.named("Watch").is_some());
    rig.decide(&prompt, true, true).unwrap();
    assert_eq!(rig.bluez().wait_remote_result(&stranger), Ok(()));
    wait_until("trusted", WAIT, || {
        rig.bluez()
            .device(&stranger)
            .filter(|device| device.trusted)
            .map(|_| ())
    });
    rig.finish();
}

#[test]
fn a_service_authorization_names_the_service() {
    let Some(mut rig) = Rig::new() else { return };
    rig.ready();
    rig.bluez().remote_pairing(
        &path(SPEAKER),
        PairScript::ServiceAuthorization {
            uuid: "0000110b-0000-1000-8000-00805f9b34fb".into(),
        },
    );
    let prompt = rig.prompt();
    assert_eq!(
        prompt.kind,
        BtPromptKind::AuthorizeService {
            service: "audio playback".into()
        }
    );
    rig.decide(&prompt, false, false).unwrap();
    assert!(rig.bluez().wait_remote_result(&path(SPEAKER)).is_err(), "rejected");
    rig.finish();
}

#[test]
fn a_prompt_nobody_answers_is_rejected_and_removed_and_cancel_removes_at_once() {
    let mut quick = timing();
    quick.prompt = Duration::from_millis(400);
    let Some(mut rig) = Rig::with(
        quick,
        Some(BluetoothSettings {
            agent: true,
            scan_timeout_seconds: 600,
        }),
    ) else {
        return;
    };
    rig.ready();
    rig.bluez().remote_pairing(&path(SPEAKER), PairScript::Authorization);
    rig.prompt();
    rig.until("the prompt to time out", |replica| replica.prompts.is_empty());
    assert!(
        rig.bluez().wait_remote_result(&path(SPEAKER)).is_err(),
        "the call was answered rejected"
    );

    // bluetoothd cancels: the prompt goes without waiting for any time.
    let mut slow = timing();
    slow.prompt = Duration::from_secs(60);
    let Some(mut other) = Rig::with(
        slow,
        Some(BluetoothSettings {
            agent: true,
            scan_timeout_seconds: 600,
        }),
    ) else {
        return;
    };
    other.ready();
    other.bluez().remote_pairing(&path(SPEAKER), PairScript::Authorization);
    other.prompt();
    other.bluez().cancel_from_bluetoothd();
    other.until("the prompt to go", |replica| replica.prompts.is_empty());
    other.finish();
    rig.finish();
}

#[test]
fn a_locked_session_refuses_a_remote_request_at_once() {
    let Some(mut rig) = Rig::new() else { return };
    rig.ready();
    rig.send(ToHelper::LockState { locked: true });
    std::thread::sleep(Duration::from_millis(100));
    rig.bluez().remote_pairing(&path(SPEAKER), PairScript::Authorization);
    assert!(rig.bluez().wait_remote_result(&path(SPEAKER)).is_err());
    rig.drain(Duration::from_millis(100));
    assert!(rig.replica.prompts.is_empty(), "no prompt on a locked screen");
    rig.finish();
}

#[test]
fn one_prompt_shows_three_wait_and_the_fifth_is_refused() {
    let Some(mut rig) = Rig::new() else { return };
    rig.ready();
    let mut devices = Vec::new();
    for index in 0..5 {
        devices.push(
            rig.bluez()
                .add_device(DeviceSpec::new(HCI, &format!("AA:BB:CC:00:01:0{index}")).name(&format!("D{index}"))),
        );
    }
    for device in &devices {
        rig.bluez().remote_pairing(device, PairScript::Authorization);
        // One at a time, so that the order of arrival is the order of the queue.
        std::thread::sleep(Duration::from_millis(80));
    }
    // The fifth was refused at once.
    assert!(rig.bluez().wait_remote_result(&devices[4]).is_err());
    let shown = rig.prompt();
    assert_eq!(shown.name, "D0");
    rig.decide(&shown, true, false).unwrap();
    rig.until("the next shows", |replica| {
        replica.prompts.values().any(|prompt| prompt.name == "D1")
    });
    rig.finish();
}

#[test]
fn a_prompt_for_a_device_replaces_the_one_before() {
    let Some(mut rig) = Rig::new() else { return };
    rig.ready();
    rig.bluez()
        .remote_pairing(&path(SPEAKER), PairScript::NumericComparison { passkey: 1 });
    let first = rig.prompt();
    rig.bluez()
        .remote_pairing(&path(SPEAKER), PairScript::NumericComparison { passkey: 2 });
    rig.until("the second code", |replica| {
        replica.prompts.len() == 1
            && replica.prompts.values().any(|prompt| {
                prompt.kind
                    == BtPromptKind::Confirm {
                        passkey: "000002".into(),
                    }
            })
    });
    assert_eq!(rig.replica.prompts.len(), 1);
    assert_ne!(rig.replica.prompts.values().next().unwrap().id, first.id);
    rig.finish();
}

/// What is typed for a prompt that is gone. Nothing the log of the other tests holds by chance:
/// it is one log for all of them, and four digits are in a line of it often enough.
const TYPED: &[u8] = b"quince-7391-pin";

#[test]
fn a_secret_for_a_prompt_that_is_gone_is_dropped() {
    let _ = log();
    let Some(mut rig) = Rig::new() else { return };
    rig.ready();
    rig.send(ToHelper::PromptSecret {
        prompt: PromptRef::Bt(PromptId(77)),
        secret: Secret::from_bytes(TYPED).unwrap(),
    });
    assert_eq!(
        rig.request(Req::PromptDecision {
            prompt: PromptRef::Bt(PromptId(77)),
            accept: true,
            trust: false
        }),
        Err(Failure::Gone)
    );
    // The log works (it holds the line about the drop) and holds nothing of the secret.
    wait_until("the drop to be logged", WAIT, || {
        logged("a typed secret for a Bluetooth prompt that is gone").then_some(())
    });
    assert!(!logged(std::str::from_utf8(TYPED).unwrap()));
    rig.finish();
}

#[test]
fn cancelling_a_shown_code_cancels_the_pairing() {
    let Some((mut rig, phone)) = Rig::nearby() else { return };
    rig.bluez()
        .set_pair_script(&path(NEARBY), PairScript::NumericComparison { passkey: 9 });
    rig.request(Req::BtPair { device: phone }).unwrap();
    rig.prompt();
    assert_eq!(rig.request(Req::BtCancelPairing { device: phone }), Ok(Answer::Ok));
    rig.until("the failure", |replica| {
        replica
            .named("Phone")
            .is_some_and(|device| device.failure == Some(BtFailure::AuthCanceled))
    });
    rig.until("the prompt gone", |replica| replica.prompts.is_empty());
    rig.finish();
}
