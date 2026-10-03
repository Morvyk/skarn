//! The helper's core against a fake Skarn (`skarn_panel_proto::testing::Peer`), in process, on a
//! runtime of its own thread (01 §14.2 HLP.1): the handshake, the service registry and its panic
//! restarts, the publisher's coalescing, requests without a service, and silence when idle, with
//! tokio's paused clock as the fake clock where time matters.
//!
//! No bus is named, so nothing here can reach a bus of the user's: every bus is `Unavailable`.

use std::path::PathBuf;
use std::sync::mpsc as std_mpsc;
use std::thread::JoinHandle;
use std::time::Duration;

use skarn_panel_helper::services::{MAX_RESTARTS, RESTART_DELAY, bluetooth, network};
use skarn_panel_helper::{BusAddresses, Dirs, Environment, Exit, Seams, ServiceSpec, serve};
use skarn_panel_proto::BUILD_ID;
use skarn_panel_proto::common::Unavailable;
use skarn_panel_proto::panel::{
    Answer, BluetoothSettings, Domain, Failure, HiddenSecurity, ImageId, ImageSizes, NetRowId, NetworkSettings, Object,
    PanelHelperConfig, PromptId, PromptRef, Req, ReqId, Secret, Service, ServiceState, SkarnHello, ToHelper, ToSkarn,
    WallpaperId, WallpaperItem, WatchSet,
};
use skarn_panel_proto::testing::{Peer, PeerError};

fn config(dir: &std::path::Path) -> PanelHelperConfig {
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
        bluetooth: None,
    }
}

fn hello(dir: &std::path::Path) -> SkarnHello {
    SkarnHello {
        build: BUILD_ID,
        skarn_pid: std::process::id(),
        config: config(dir),
        sizes: ImageSizes::default(),
        held_images: Vec::new(),
        locked: false,
        watch: WatchSet::empty(),
    }
}

/// A helper core serving `specs` on its own thread, and the fake Skarn's end of its link.
struct Helper {
    peer: Peer,
    thread: Option<JoinHandle<Exit>>,
    _dir: tempfile::TempDir,
}

impl Helper {
    fn start(specs: Vec<ServiceSpec>, paused: bool) -> Helper {
        Helper::start_configured(specs, paused, |_| {})
    }

    /// Like [`Helper::start`], with `change` applied to the `Hello`'s configuration.
    fn start_configured(specs: Vec<ServiceSpec>, paused: bool, change: impl FnOnce(&mut PanelHelperConfig)) -> Helper {
        let dir = tempfile::tempdir().unwrap();
        let (peer, theirs) = Peer::pair().unwrap();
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
        let mut hello = hello(dir.path());
        change(&mut hello.config);
        let thread = std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .start_paused(paused)
                .build()
                .unwrap();
            runtime.block_on(serve(theirs, hello, env, specs, std::future::pending()))
        });
        Helper {
            peer,
            thread: Some(thread),
            _dir: dir,
        }
    }

    fn recv(&mut self) -> ToSkarn {
        self.peer.recv::<ToSkarn>().expect("a message from the helper").0
    }

    /// The messages up to and including the next `Done`.
    fn batch(&mut self) -> Vec<ToSkarn> {
        let mut batch = Vec::new();
        loop {
            let msg = self.recv();
            let done = matches!(msg, ToSkarn::Done { .. });
            batch.push(msg);
            if done {
                return batch;
            }
        }
    }

    /// Reads the `Hello` and the startup batch, checking them.
    fn handshake(&mut self) -> Vec<ToSkarn> {
        let ToSkarn::Hello(hello) = self.recv() else {
            panic!("the Hello comes first");
        };
        assert_eq!(hello.build, BUILD_ID);
        assert_eq!(hello.pid, std::process::id());
        assert!(hello.services.contains(&Service::SessionBus));
        self.batch()
    }

    fn send(&self, msg: ToHelper) {
        self.peer.send(&msg, Vec::new()).unwrap();
    }

    fn finish(mut self) -> Exit {
        self.thread.take().unwrap().join().unwrap()
    }
}

fn status(service: Service, state: ServiceState) -> ToSkarn {
    ToSkarn::Status { service, state }
}

fn unavailable(message: &ToSkarn) -> Option<(Service, Unavailable)> {
    match message {
        ToSkarn::Status {
            service,
            state: ServiceState::Unavailable { reason, .. },
        } => Some((*service, *reason)),
        _ => None,
    }
}

#[test]
fn the_handshake_reports_the_buses_and_the_names() {
    let mut helper = Helper::start(Vec::new(), false);
    let batch = helper.handshake();
    assert_eq!(
        unavailable(&batch[0]),
        Some((Service::SessionBus, Unavailable::NoSessionBus))
    );
    assert_eq!(
        unavailable(&batch[1]),
        Some((Service::SystemBus, Unavailable::NoSystemBus))
    );
    // Both names are switched off in the Hello's configuration: final states, for the startup gate.
    assert_eq!(batch[2], status(Service::TrayWatcher, ServiceState::Disabled));
    assert_eq!(batch[3], status(Service::Notifications, ServiceState::Disabled));
    assert_eq!(batch[4], ToSkarn::Done { seq: 1 });
    assert_eq!(batch.len(), 5);

    helper.send(ToHelper::Shutdown);
    assert_eq!(helper.finish(), Exit::Normal);
}

#[test]
fn the_end_of_the_link_ends_the_helper_normally() {
    let mut helper = Helper::start(Vec::new(), false);
    helper.handshake();
    let Helper { peer, thread, _dir } = helper;
    drop(peer);
    assert_eq!(thread.unwrap().join().unwrap(), Exit::Normal);
}

#[test]
fn a_second_hello_is_a_protocol_error() {
    let mut helper = Helper::start(Vec::new(), false);
    helper.handshake();
    let hello = hello(std::path::Path::new("/tmp"));
    helper.send(ToHelper::Hello(hello));
    assert_eq!(helper.finish(), Exit::Fatal);
}

#[test]
fn a_broken_bound_is_a_protocol_error() {
    let mut helper = Helper::start(Vec::new(), false);
    helper.handshake();
    helper.send(ToHelper::ImageWanted {
        ids: vec![ImageId([0; 16]); 5000],
    });
    assert_eq!(helper.finish(), Exit::Fatal);
}

#[test]
fn requests_without_a_service_are_answered_unavailable() {
    let mut helper = Helper::start(Vec::new(), false);
    helper.handshake();
    helper.send(ToHelper::Request {
        req: ReqId(3),
        body: Req::WeatherRefresh,
    });
    assert_eq!(
        helper.recv(),
        ToSkarn::Reply {
            req: ReqId(3),
            result: Err(Failure::Unavailable(Service::Weather))
        }
    );
    // Wanted images the helper does not have are gone (until the image pipeline exists).
    helper.send(ToHelper::ImageWanted {
        ids: vec![ImageId([7; 16])],
    });
    assert_eq!(helper.recv(), ToSkarn::ImageGone { id: ImageId([7; 16]) });
    helper.send(ToHelper::Shutdown);
    assert_eq!(helper.finish(), Exit::Normal);
}

/// 01 §7.2: a service that panics is restarted after a second, three times within a minute; the
/// fourth panic makes it `Unavailable { Failed }`, empties its domain, and its requests are
/// answered `Unavailable` from then on.
#[test]
fn a_service_panicking_four_times_is_given_up() {
    let (started_tx, started) = std_mpsc::channel();
    let spec = ServiceSpec::new(Service::Wallpapers, Some(Domain::Wallpapers), move |cx| {
        let started = started_tx.clone();
        async move {
            started.send(tokio::time::Instant::now()).unwrap();
            cx.status(ServiceState::Starting);
            panic!("a test service panicking on purpose");
        }
    });
    let mut helper = Helper::start(vec![spec], true);
    helper.handshake();
    let mut seen = Vec::new();
    let failed = loop {
        let msg = helper.recv();
        if let Some((Service::Wallpapers, reason)) = unavailable(&msg) {
            break reason;
        }
        seen.push(msg);
    };
    assert_eq!(failed, Unavailable::Failed);
    assert_eq!(
        helper.recv(),
        ToSkarn::Snapshot {
            domain: Domain::Wallpapers
        }
    );
    assert!(matches!(helper.recv(), ToSkarn::Done { .. }));
    let starts: Vec<_> = started.try_iter().collect();
    assert_eq!(
        starts.len(),
        MAX_RESTARTS + 1,
        "started once and restarted {MAX_RESTARTS} times"
    );
    for pair in starts.windows(2) {
        assert!(
            pair[1] - pair[0] >= RESTART_DELAY,
            "each restart waits {RESTART_DELAY:?}"
        );
    }

    helper.send(ToHelper::Request {
        req: ReqId(9),
        body: Req::WallpaperScan,
    });
    assert_eq!(
        helper.recv(),
        ToSkarn::Reply {
            req: ReqId(9),
            result: Err(Failure::Unavailable(Service::Wallpapers))
        }
    );
    helper.send(ToHelper::Shutdown);
    assert_eq!(helper.finish(), Exit::Normal);
}

/// A request a service drops unanswered, as a panic mid-request does, is still answered once.
#[test]
fn a_request_dropped_by_a_panic_is_answered_failed() {
    let spec = ServiceSpec::new(Service::Wallpapers, Some(Domain::Wallpapers), |cx| async move {
        while let Some(request) = cx.next_request().await {
            match request.body {
                Req::WallpaperScan => panic!("a test service panicking mid-request"),
                _ => request.reply.send(Ok(Answer::Ok)),
            }
        }
    });
    let mut helper = Helper::start(vec![spec], false);
    helper.handshake();
    helper.send(ToHelper::Request {
        req: ReqId(1),
        body: Req::WallpaperScan,
    });
    let ToSkarn::Reply {
        req: ReqId(1),
        result: Err(Failure::Failed(_)),
    } = helper.recv()
    else {
        panic!("the dropped request is answered Failed");
    };
    // The restarted service still has its queue.
    helper.send(ToHelper::Request {
        req: ReqId(2),
        body: Req::WallpaperSet { id: WallpaperId(1) },
    });
    assert_eq!(
        helper.recv(),
        ToSkarn::Reply {
            req: ReqId(2),
            result: Ok(Answer::Ok)
        }
    );
    helper.send(ToHelper::Shutdown);
    assert_eq!(helper.finish(), Exit::Normal);
}

fn wallpaper(id: u64, version: i64) -> Object {
    Object::Wallpaper(WallpaperItem {
        id: WallpaperId(id),
        path: format!("/w/{id}.png"),
        rel_path: format!("{id}.png"),
        mtime_unix_s: version,
        thumb: None,
    })
}

/// 01 §14.2: 10 000 upserts of 10 objects become batches of at most 10 upserts each, and the last
/// state of every object arrives.
#[test]
fn the_publisher_coalesces_a_burst() {
    const CHANGES: i64 = 10_000;
    let spec = ServiceSpec::new(Service::Wallpapers, Some(Domain::Wallpapers), |cx| async move {
        for change in 0..CHANGES {
            cx.publish.upsert(wallpaper((change % 10) as u64, change));
            if change % 50 == 0 {
                tokio::task::yield_now().await;
            }
        }
        std::future::pending::<()>().await;
    });
    let mut helper = Helper::start(vec![spec], false);
    // The service starts right after the handshake, so its first changes may share the first batch.
    let mut batch = helper.handshake();
    let mut last = [None; 10];
    let mut batches = 1;
    let final_version = |id: usize| Some(CHANGES - 10 + id as i64);
    loop {
        let upserts: Vec<_> = batch
            .iter()
            .filter_map(|msg| match msg {
                ToSkarn::Upsert(Object::Wallpaper(item)) => Some((item.id.0, item.mtime_unix_s)),
                _ => None,
            })
            .collect();
        assert!(upserts.len() <= 10, "a batch of {} upserts", upserts.len());
        for (id, version) in upserts {
            last[id as usize] = Some(version);
        }
        if last
            .iter()
            .enumerate()
            .all(|(id, version)| *version == final_version(id))
        {
            break;
        }
        batch = helper.batch();
        batches += 1;
    }
    for (id, version) in last.iter().enumerate() {
        assert_eq!(*version, final_version(id), "object {id} ends in its last state");
    }
    assert!(batches < 1000, "{batches} batches for {CHANGES} changes");
    helper.send(ToHelper::Shutdown);
    assert_eq!(helper.finish(), Exit::Normal);
}

/// 01 §10: an idle helper sends nothing: 60 s of the fake clock with nothing to do pass in silence.
#[test]
fn nothing_is_sent_in_a_minute_of_idleness() {
    let (passed_tx, passed) = std_mpsc::channel();
    let spec = ServiceSpec::new(Service::Stats, None, move |_cx| {
        let passed = passed_tx.clone();
        async move {
            tokio::time::sleep(Duration::from_secs(60)).await;
            passed.send(()).unwrap();
            std::future::pending::<()>().await;
        }
    });
    let mut helper = Helper::start(vec![spec], true);
    helper.handshake();
    passed
        .recv_timeout(Duration::from_secs(10))
        .expect("a minute passes on the fake clock");
    helper.peer.set_timeout(Duration::from_millis(300));
    assert!(
        matches!(helper.peer.recv::<ToSkarn>(), Err(PeerError::Timeout)),
        "silence"
    );
    helper.send(ToHelper::Shutdown);
    assert_eq!(helper.finish(), Exit::Normal);
}

/// Skarn's configuration, watch set and lock state reach the services.
#[test]
fn skarn_state_reaches_the_services() {
    let (seen_tx, seen) = std_mpsc::channel();
    let spec = ServiceSpec::new(Service::Stats, None, move |cx| {
        let seen = seen_tx.clone();
        async move {
            let (mut watch, mut locked, mut config) = (cx.watch.clone(), cx.locked.clone(), cx.config.clone());
            watch.wait_for(|watch| watch.contains(WatchSet::STATS)).await.unwrap();
            locked.wait_for(|locked| *locked).await.unwrap();
            config.wait_for(|config| config.tray).await.unwrap();
            seen.send(()).unwrap();
        }
    });
    let mut helper = Helper::start(vec![spec], false);
    helper.handshake();
    helper.send(ToHelper::Watch(WatchSet::STATS));
    helper.send(ToHelper::LockState { locked: true });
    let mut config = config(&PathBuf::from("/tmp"));
    config.tray = true;
    helper.send(ToHelper::Config(config));
    seen.recv_timeout(Duration::from_secs(10))
        .expect("the service saw all three");
    helper.send(ToHelper::Shutdown);
    assert_eq!(helper.finish(), Exit::Normal);
}

/// NB.0's stubs (05 §6; the network one is the real service since NET.1): the two services are registered, publish an empty domain and a state that
/// says "not implemented" while `enable` is on and `Disabled` while it is off, answer every
/// request `Unavailable`, swallow the secret messages, and follow a reload of `enable`. Neither
/// touches a bus (this helper has none).
#[test]
fn the_network_and_bluetooth_stubs_publish_their_state() {
    let specs = vec![network::spec(), bluetooth::spec()];
    let on = |config: &mut PanelHelperConfig| {
        config.network = Some(NetworkSettings {
            scan_seconds: 10,
            agent: true,
        });
        config.bluetooth = Some(BluetoothSettings {
            agent: true,
            scan_timeout_seconds: 600,
        });
    };
    let mut helper = Helper::start_configured(specs, false, on);
    let ToSkarn::Hello(hello) = helper.recv() else {
        panic!("the Hello comes first");
    };
    assert!(hello.services.contains(&Service::Network) && hello.services.contains(&Service::Bluetooth));

    // Collect everything up to the batch that carries both services' snapshots.
    let (mut states, mut snapshots) = (Vec::new(), Vec::new());
    while snapshots.len() < 2 {
        match helper.recv() {
            ToSkarn::Status {
                service: service @ (Service::Network | Service::Bluetooth),
                state,
            } => states.push((service, state)),
            ToSkarn::Snapshot { domain } => snapshots.push(domain),
            _ => {}
        }
    }
    snapshots.sort();
    assert_eq!(snapshots, [Domain::Network, Domain::Bluetooth]);
    for service in [Service::Network, Service::Bluetooth] {
        let state = states
            .iter()
            .find(|(candidate, _)| *candidate == service)
            .map(|(_, state)| state);
        let Some(ServiceState::Unavailable { reason, detail }) = state else {
            panic!("{service:?}: {states:?}");
        };
        if service == Service::Network {
            // NET.1: the real service; this helper has no system bus.
            assert_eq!(*reason, Unavailable::NoSystemBus);
            continue;
        }
        assert_eq!(*reason, Unavailable::Failed);
        assert!(detail.contains("not implemented"), "{detail}");
    }

    // Requests are answered Unavailable; a password or a PIN nobody waits for is dropped.
    let secret = |text: &str| Secret::from_bytes(text.as_bytes()).unwrap();
    helper.send(ToHelper::NetConnectSecret {
        row: NetRowId(1),
        secret: secret("skarn-test-password"),
    });
    helper.send(ToHelper::NetConnectHidden {
        ssid: b"x".to_vec(),
        security: HiddenSecurity::Sae,
        secret: Some(secret("skarn-test-password")),
    });
    helper.send(ToHelper::PromptSecret {
        prompt: PromptRef::Bt(PromptId(1)),
        secret: secret("1234"),
    });
    for (req, body, service) in [
        (ReqId(1), Req::NetScan, Service::Network),
        (ReqId(2), Req::BtScan { on: true }, Service::Bluetooth),
    ] {
        helper.send(ToHelper::Request { req, body });
        let reply = loop {
            match helper.recv() {
                ToSkarn::Done { .. } => {}
                other => break other,
            }
        };
        assert_eq!(
            reply,
            ToSkarn::Reply {
                req,
                result: Err(Failure::Unavailable(service))
            }
        );
    }

    // `enable = false` on a reload: `Disabled`; back on: unavailable again.
    let mut config = config(&PathBuf::from("/tmp"));
    helper.send(ToHelper::Config(config.clone()));
    let mut disabled = 0;
    while disabled < 2 {
        if let ToSkarn::Status {
            service: service @ (Service::Network | Service::Bluetooth),
            state,
        } = helper.recv()
        {
            assert_eq!(state, ServiceState::Disabled, "{service:?}");
            disabled += 1;
        }
    }
    on(&mut config);
    helper.send(ToHelper::Config(config));
    let mut again = 0;
    while again < 2 {
        if let ToSkarn::Status {
            service: Service::Network | Service::Bluetooth,
            state: ServiceState::Unavailable { .. },
        } = helper.recv()
        {
            again += 1;
        }
    }
    helper.send(ToHelper::Shutdown);
    assert_eq!(helper.finish(), Exit::Normal);
}

/// With both tables off, the two services are `Disabled` from the first batch and make no D-Bus
/// call: there is no bus to make one on.
#[test]
fn the_stubs_are_disabled_when_the_tables_are_off() {
    let mut helper = Helper::start(vec![network::spec(), bluetooth::spec()], false);
    let ToSkarn::Hello(_) = helper.recv() else {
        panic!("the Hello comes first");
    };
    let mut disabled = 0;
    while disabled < 2 {
        if let ToSkarn::Status {
            service: Service::Network | Service::Bluetooth,
            state,
        } = helper.recv()
        {
            assert_eq!(state, ServiceState::Disabled);
            disabled += 1;
        }
    }
    helper.send(ToHelper::Shutdown);
    assert_eq!(helper.finish(), Exit::Normal);
}
