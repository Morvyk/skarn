//! The portal binary's lifecycle around live sessions, as Skarn runs it: on the fake Skarn with
//! its picker (`common/skarn.rs`), a private bus, and a private PipeWire daemon whose consumers
//! play the streams (`common/pipewire.rs`).
//!
//! A portal killed during a screencast (`kill -9`, a crash) closes nothing; the instance Skarn
//! starts next closes its sessions from the session record, which the applications hear as
//! `Closed`, and shares again. The PipeWire daemon going away (restarted, crashed) ends every
//! stream and closes their sessions; the next Start streams through the new daemon. SIGTERM,
//! and Skarn closing the Wayland connection, close every session with `Closed`, take the
//! streams down and remove the record, and the portal exits 0.
//!
//! Nothing reaches the desktop's session bus, compositor or PipeWire.

mod common;

use std::collections::HashMap;
use std::os::fd::OwnedFd;
use std::process::{Child, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

use common::pipewire::{Consumer, PrivatePipeWire};
use common::skarn::{NOT_A_GPU, Output, PickerAnswer, Setup, pattern};
use common::*;
use skarn_protocols::portal::v1::server::skarn_portal_manager_v1::Capability;
use xdg_desktop_portal_skarn::dbus::options::Results;
use xdg_desktop_portal_skarn::dbus::{BUS_NAME, PORTAL_PATH};
use xdg_desktop_portal_skarn::media::skarn_portal::AUTOPICK_ENV;
use xdg_desktop_portal_skarn::{screencast, shortcuts};
use zbus::Connection;
use zbus::zvariant::{OwnedObjectPath, OwnedValue, Value};

const APP: &str = "org.example.Recorder";
const SESSION: &str = "/org/freedesktop/portal/desktop/session/1_42/s1";
const OTHER_SESSION: &str = "/org/freedesktop/portal/desktop/session/1_42/s2";
const SHORTCUTS_SESSION: &str = "/org/freedesktop/portal/desktop/session/1_42/g1";

/// What Skarn captures when its capture session of DP-1 goes.
const CAPTURE_DESTROYED: &str = "ext_image_copy_capture_session_v1.destroy DP-1";

type Reply = (u32, Results);

/// Skarn with its picker, which shares DP-1 (64x32) whenever it is asked; memfds only.
fn setup() -> Setup {
    let output = |name: &str, x| Output {
        mode: (64, 32),
        logical_size: (64, 32),
        ..Output::new(name, x, None)
    };
    Setup {
        capabilities: Capability::Picker,
        outputs: vec![output("DP-1", 0), output("HDMI-A-1", 64)],
        dmabuf_device: NOT_A_GPU,
        ..Setup::default()
    }
}

/// The portal binary as Skarn starts it, on a fake Skarn whose picker shares DP-1, with the
/// private bus, streaming to the private daemon, its files in `dirs`. The session record of an
/// earlier instance in `dirs` is its to reap.
fn spawn_portal(dirs: &Dirs, bus: &PrivateBus, pipewire: &PrivatePipeWire) -> (FakeSkarn, Child) {
    let (skarn, portal_end) = FakeSkarn::start(setup());
    skarn.with(|skarn, _| skarn.picker_answer = PickerAnswer::output("DP-1"));
    let mut command = portal(dirs);
    command
        .arg("--allow-any-sender")
        .env("WAYLAND_SOCKET", "0")
        .env("DBUS_SESSION_BUS_ADDRESS", bus.address())
        .env("SKARN_PORTAL_LOG", "off")
        .env("SKARN_PORTAL_NO_XDP_RESTART", "1")
        .env_remove(AUTOPICK_ENV)
        .stdin(Stdio::from(OwnedFd::from(portal_end)))
        .stderr(Stdio::piped());
    pipewire.apply(&mut command);
    (skarn, command.spawn().unwrap())
}

/// Waits until a portal owns its name.
async fn serving(client: &Connection) {
    let bus = zbus::fdo::DBusProxy::new(client).await.unwrap();
    let deadline = Instant::now() + PATIENCE;
    while bus.get_name_owner(BUS_NAME.try_into().unwrap()).await.is_err() {
        assert!(Instant::now() < deadline, "the portal did not claim its name");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// Signal `signal` to the portal; returns its exit code.
async fn signal(child: &mut Child, signal: rustix::process::Signal) -> Option<i32> {
    rustix::process::kill_process(rustix::process::Pid::from_child(child), signal).unwrap();
    wait_exit(child).await.code()
}

fn path(path: &str) -> OwnedObjectPath {
    OwnedObjectPath::try_from(path).unwrap()
}

/// A request handle no call used before.
fn handle() -> OwnedObjectPath {
    static NEXT: AtomicU32 = AtomicU32::new(1);
    path(&format!(
        "/org/freedesktop/portal/desktop/request/1_42/t{}",
        NEXT.fetch_add(1, Ordering::Relaxed)
    ))
}

fn no_options() -> HashMap<&'static str, Value<'static>> {
    HashMap::new()
}

/// A ScreenCast session at `session` that shares what Skarn's picker offers (DP-1); returns the
/// node of its stream.
async fn share(client: &Connection, session: &str) -> u32 {
    let interface = screencast::INTERFACE;
    let created: Reply = call(
        client,
        PORTAL_PATH,
        interface,
        "CreateSession",
        &(handle(), path(session), APP, no_options()),
    )
    .await
    .unwrap();
    assert_eq!(created.0, 0);
    let selected: Reply = call(
        client,
        PORTAL_PATH,
        interface,
        "SelectSources",
        &(handle(), path(session), APP, no_options()),
    )
    .await
    .unwrap();
    assert_eq!(selected.0, 0);
    let body = (handle(), path(session), APP, "", no_options());
    let started = call::<_, Reply>(client, PORTAL_PATH, interface, "Start", &body);
    let (response, results) = within("the reply of Start", started).await.unwrap();
    assert_eq!(response, 0, "{results:?}");
    let streams = <Vec<(u32, HashMap<String, OwnedValue>)>>::try_from(results["streams"].try_clone().unwrap()).unwrap();
    let [(node, _)] = &streams[..] else {
        panic!("one stream expected: {streams:?}");
    };
    *node
}

/// A GlobalShortcuts session at `session`, which binds nothing.
async fn shortcuts_session(client: &Connection, session: &str) {
    let created: Reply = call(
        client,
        PORTAL_PATH,
        shortcuts::INTERFACE,
        "CreateSession",
        &(handle(), path(session), APP, no_options()),
    )
    .await
    .unwrap();
    assert_eq!(created.0, 0);
}

/// The sessions the record names, sorted; none when there is no record.
fn recorded(dirs: &Dirs) -> Vec<String> {
    let Ok(record) = std::fs::read_to_string(dirs.session_record()) else {
        return Vec::new();
    };
    let mut sessions: Vec<String> = record
        .lines()
        .filter(|line| !line.starts_with('#'))
        .map(str::to_owned)
        .collect();
    sessions.sort();
    sessions
}

/// Waits until the record names `sessions`.
async fn until_recorded(dirs: &Dirs, sessions: &[&str]) {
    let deadline = Instant::now() + PATIENCE;
    while recorded(dirs) != sessions {
        assert!(
            Instant::now() < deadline,
            "the record names {:?}, not {sessions:?}",
            recorded(dirs)
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// The paths of the next `count` `Closed` signals, sorted.
async fn closed(signals: &mut zbus::MessageStream, count: usize) -> Vec<String> {
    let mut closed = Vec::new();
    for _ in 0..count {
        closed.push(next_closed(signals).await);
    }
    closed.sort();
    closed
}

/// Waits until the fake Skarn has received `line` `count` times.
async fn until_count(skarn: &FakeSkarn, line: &str, count: usize) {
    let deadline = Instant::now() + PATIENCE;
    while skarn.count(line) < count {
        assert!(
            Instant::now() < deadline,
            "{line:?} not {count} times: {:?}",
            skarn.requests()
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// `kill -9` of the portal during a screencast: it closes nothing, and its sessions stay in the
/// record. The instance Skarn starts next sends `Closed` for them once it owns the name, which
/// the frontend forwards to the application, and shares again; the record then names only the
/// new session.
#[tokio::test]
async fn a_killed_portals_sessions_are_closed_by_the_next_instance() {
    let Some(pipewire) = PrivatePipeWire::start() else {
        return;
    };
    let bus = PrivateBus::start();
    let client = bus.connect().await;
    let dirs = Dirs::new();
    let (skarn, mut child) = spawn_portal(&dirs, &bus, &pipewire);
    serving(&client).await;
    let node = share(&client, SESSION).await;
    let consumer = Consumer::start(&pipewire, node, 1000);
    assert_eq!(consumer.frame().pixels, pattern((64, 32)));
    shortcuts_session(&client, SHORTCUTS_SESSION).await;
    until_recorded(&dirs, &[SHORTCUTS_SESSION, SESSION]).await;

    let mut signals = closed_signals(&client).await;
    assert_eq!(signal(&mut child, rustix::process::Signal::KILL).await, None);
    no_closed(&mut signals).await;
    assert_eq!(recorded(&dirs), [SHORTCUTS_SESSION, SESSION], "the record stays");
    drop(consumer);
    drop(skarn);

    // Skarn restarts the portal on a new connection.
    let (_skarn, mut child) = spawn_portal(&dirs, &bus, &pipewire);
    assert_eq!(closed(&mut signals, 2).await, [SHORTCUTS_SESSION, SESSION]);
    serving(&client).await;
    let node = share(&client, OTHER_SESSION).await;
    let consumer = Consumer::start(&pipewire, node, 1000);
    assert_eq!(consumer.frame().pixels, pattern((64, 32)));
    until_recorded(&dirs, &[OTHER_SESSION]).await;
    no_closed(&mut signals).await;

    drop(consumer);
    assert_eq!(signal(&mut child, rustix::process::Signal::TERM).await, Some(0));
}

/// The PipeWire daemon goes away during a screencast (`systemctl --user restart pipewire`, a
/// crash): the stream ends, and with it the session, which the application hears as `Closed`;
/// Skarn's capture stops. The next Start connects to the new daemon and streams.
#[tokio::test]
async fn a_restarted_pipewire_closes_the_session_and_the_next_start_streams() {
    let Some(mut pipewire) = PrivatePipeWire::start() else {
        return;
    };
    let bus = PrivateBus::start();
    let client = bus.connect().await;
    let dirs = Dirs::new();
    let (skarn, mut child) = spawn_portal(&dirs, &bus, &pipewire);
    serving(&client).await;
    let node = share(&client, SESSION).await;
    let consumer = Consumer::start(&pipewire, node, 1000);
    assert_eq!(consumer.frame().pixels, pattern((64, 32)));
    let mut signals = closed_signals(&client).await;

    pipewire.restart();
    assert_eq!(next_closed(&mut signals).await, SESSION);
    until_count(&skarn, CAPTURE_DESTROYED, 1).await;
    until_recorded(&dirs, &[]).await;
    drop(consumer);

    let node = share(&client, OTHER_SESSION).await;
    let consumer = Consumer::start(&pipewire, node, 1000);
    assert_eq!(consumer.frame().pixels, pattern((64, 32)));
    no_closed(&mut signals).await;

    drop(consumer);
    assert_eq!(signal(&mut child, rustix::process::Signal::TERM).await, Some(0));
}

/// SIGTERM during a screencast, as Skarn sends it when it exits or `portal = false`: every
/// session, a GlobalShortcuts one too, gets `Closed`, Skarn's capture stops, the stream's node
/// goes from the graph, the record goes, and the portal exits 0.
#[tokio::test]
async fn sigterm_closes_every_session_and_stops_the_streams() {
    let Some(pipewire) = PrivatePipeWire::start() else {
        return;
    };
    let bus = PrivateBus::start();
    let client = bus.connect().await;
    let dirs = Dirs::new();
    let (skarn, mut child) = spawn_portal(&dirs, &bus, &pipewire);
    serving(&client).await;
    let node = share(&client, SESSION).await;
    let consumer = Consumer::start(&pipewire, node, 1000);
    assert_eq!(consumer.frame().pixels, pattern((64, 32)));
    shortcuts_session(&client, SHORTCUTS_SESSION).await;
    until_recorded(&dirs, &[SHORTCUTS_SESSION, SESSION]).await;
    let mut signals = closed_signals(&client).await;

    let code = signal(&mut child, rustix::process::Signal::TERM).await;
    assert_eq!(code, Some(0), "stderr:\n{}", stderr_of(&mut child));
    assert_eq!(closed(&mut signals, 2).await, [SHORTCUTS_SESSION, SESSION]);
    until_count(&skarn, CAPTURE_DESTROYED, 1).await;
    consumer.state("Paused");
    assert!(!dirs.session_record().exists(), "the record stayed");
}

/// Skarn closing the Wayland connection during a screencast (it exits, or dropped the portal):
/// every session gets `Closed`, the stream's node goes from the graph, the record goes, and the
/// portal exits 0.
#[tokio::test]
async fn the_end_of_skarns_connection_closes_every_session() {
    let Some(pipewire) = PrivatePipeWire::start() else {
        return;
    };
    let bus = PrivateBus::start();
    let client = bus.connect().await;
    let dirs = Dirs::new();
    let (skarn, mut child) = spawn_portal(&dirs, &bus, &pipewire);
    serving(&client).await;
    let node = share(&client, SESSION).await;
    let consumer = Consumer::start(&pipewire, node, 1000);
    assert_eq!(consumer.frame().pixels, pattern((64, 32)));
    shortcuts_session(&client, SHORTCUTS_SESSION).await;
    until_recorded(&dirs, &[SHORTCUTS_SESSION, SESSION]).await;
    let mut signals = closed_signals(&client).await;

    drop(skarn);
    let status = wait_exit(&mut child).await;
    assert_eq!(status.code(), Some(0), "stderr:\n{}", stderr_of(&mut child));
    assert_eq!(closed(&mut signals, 2).await, [SHORTCUTS_SESSION, SESSION]);
    consumer.state("Paused");
    assert!(!dirs.session_record().exists(), "the record stayed");
}
