//! RemoteDesktop on a private bus.
//!
//! First the D-Bus side against the fake media thread (`common/mod.rs`): the properties; what a
//! Start asks Skarn (the devices SelectDevices chose, for the application, above its window),
//! how the answers become responses and results, and that an application just refused is not
//! asked again at once; a session that also shares its screen (ScreenCast's SelectSources on
//! it), whose picker follows the consent and whose streams the results list; the input calls,
//! which reach the media thread only from a started session, for a device the user allowed,
//! and with a position only inside a stream of the session; `ConnectToEIS`, which hands on
//! Skarn's socket; and every way a session ends, which ends its remote control and its streams.
//! Then the media thread against the fake Skarn (`common/skarn.rs`): sessions through the
//! remote desktop manager, their answers, their input as the wire carries it, their libei
//! sockets, and Skarn ending one. Last the portal binary as Skarn starts it, with the fake
//! Skarn: a session from CreateSession to the input Skarn receives and the end Skarn puts to
//! it.
//!
//! Nothing reaches the desktop's session bus, compositor or seat.

mod common;

use std::collections::HashMap;
use std::io::{Read, Write};
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;
use std::process::{Child, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

use common::skarn::{RemoteAnswer as FakeAnswer, Setup};
use common::*;
use tokio::sync::oneshot;
use wayland_client::Connection as WaylandConnection;
use xdg_desktop_portal_skarn::dbus::options::Results;
use xdg_desktop_portal_skarn::dbus::{self, BUS_NAME, PORTAL_PATH, request, session};
use xdg_desktop_portal_skarn::media::api::{
    self, Capabilities, CastError, CastRequest, CursorModes, DeviceTypes, EndReason, MediaCommand, MediaEvent,
    MediaEvents, MediaHandle, PersistMode, PersistedSource, PickOutcome, PickRequest, PickerCancel, RemoteAnswer,
    RemoteInput, RemoteRequest, SourceRef, SourceTypes, StreamInfo,
};
use xdg_desktop_portal_skarn::media::{self, MediaThread};
use xdg_desktop_portal_skarn::remote_desktop::INTERFACE;
use xdg_desktop_portal_skarn::screencast;
use zbus::Connection;
use zbus::zvariant::{self, OwnedObjectPath, OwnedValue, Value};

const SESSION: &str = "/org/freedesktop/portal/desktop/session/1_42/r1";
const OTHER_SESSION: &str = "/org/freedesktop/portal/desktop/session/1_42/r2";
const APP: &str = "org.example.Remote";

const KEYBOARD_AND_POINTER: DeviceTypes = DeviceTypes::KEYBOARD.union(DeviceTypes::POINTER);

type Reply = (u32, Results);

/// Skarn with remote control, its picker and its captures.
fn skarn_capabilities() -> Capabilities {
    Capabilities {
        source_types: SourceTypes::MONITOR | SourceTypes::WINDOW,
        cursor_modes: CursorModes::HIDDEN | CursorModes::EMBEDDED,
        picker: true,
        all_outputs_source: true,
        remote_desktop: true,
        ..Capabilities::default()
    }
}

/// The D-Bus side with the fake media thread, serving, asking every time.
async fn remote_portal(bus: &PrivateBus) -> TestPortal {
    remote_portal_with(bus, skarn_capabilities(), Duration::ZERO).await
}

/// The D-Bus side with the fake media thread, serving what `capabilities` offer, which holds
/// back an application whose user refused it for `cooldown`.
async fn remote_portal_with(bus: &PrivateBus, capabilities: Capabilities, cooldown: Duration) -> TestPortal {
    let config = dbus::Config {
        capabilities,
        dismissal_cooldown: cooldown,
        ..config(None)
    };
    let mut portal = TestPortal::new(bus, config).await;
    portal.start().await;
    portal
}

fn path(path: &str) -> OwnedObjectPath {
    OwnedObjectPath::try_from(path).unwrap()
}

/// A request handle no call used before, as the frontend makes one for every call.
fn handle() -> OwnedObjectPath {
    static NEXT: AtomicU32 = AtomicU32::new(1);
    path(&format!(
        "/org/freedesktop/portal/desktop/request/1_42/t{}",
        NEXT.fetch_add(1, Ordering::Relaxed)
    ))
}

type CallOptions = HashMap<&'static str, Value<'static>>;

/// The options of a call.
fn options(entries: Vec<(&'static str, Value<'static>)>) -> CallOptions {
    entries.into_iter().collect()
}

fn no_options() -> CallOptions {
    HashMap::new()
}

async fn create_session(client: &Connection, session: &str) -> zbus::Result<Reply> {
    let body = (handle(), path(session), APP, no_options());
    call(client, PORTAL_PATH, INTERFACE, "CreateSession", &body).await
}

async fn select_devices(client: &Connection, session: &str, options: CallOptions) -> zbus::Result<Reply> {
    let body = (handle(), path(session), APP, options);
    call(client, PORTAL_PATH, INTERFACE, "SelectDevices", &body).await
}

/// ScreenCast's SelectSources on `session`.
async fn select_sources(client: &Connection, session: &str, options: CallOptions) -> zbus::Result<Reply> {
    let body = (handle(), path(session), APP, options);
    call(client, PORTAL_PATH, screencast::INTERFACE, "SelectSources", &body).await
}

/// CreateSession and SelectDevices for the device `types` on `session`, both answered 0.
async fn selected(client: &Connection, session: &str, types: u32) {
    let (response, results) = create_session(client, session).await.unwrap();
    assert_eq!(response, 0);
    let id = session.rsplit('/').next().unwrap();
    assert_eq!(<&str>::try_from(&results["session_id"]), Ok(id));
    let devices = options(vec![("types", Value::from(types))]);
    assert_eq!(
        select_devices(client, session, devices).await.unwrap(),
        (0, Results::new())
    );
}

/// Calls `interface`'s Start on `session` on a task of its own; returns its request handle and
/// the task.
fn start_on(
    client: &Connection,
    interface: &'static str,
    session: &str,
) -> (OwnedObjectPath, tokio::task::JoinHandle<zbus::Result<Reply>>) {
    let handle = handle();
    let body = (handle.clone(), path(session), APP, "x11:2a", no_options());
    let client = client.clone();
    let task = tokio::spawn(async move { call(&client, PORTAL_PATH, interface, "Start", &body).await });
    (handle, task)
}

/// Calls Start on `session` on a task of its own; returns its request handle and the task.
fn start(client: &Connection, session: &str) -> (OwnedObjectPath, tokio::task::JoinHandle<zbus::Result<Reply>>) {
    start_on(client, INTERFACE, session)
}

/// The reply of a Start started with [`start`].
async fn answered(task: tokio::task::JoinHandle<zbus::Result<Reply>>) -> Reply {
    within("the reply of Start", task).await.unwrap().unwrap()
}

/// The question the D-Bus side sent Skarn next.
async fn consent(media: &mut FakeMedia) -> (String, RemoteRequest, oneshot::Sender<RemoteAnswer>) {
    match media.command().await {
        MediaCommand::RemoteStart { session, req, reply } => (session.to_string(), req, reply),
        command => panic!("expected RemoteStart, got {command:?}"),
    }
}

/// Starts `session`, which asked for `devices`, and has the user allow them; returns the
/// results.
async fn allowed(client: &Connection, media: &mut FakeMedia, session: &str, devices: DeviceTypes) -> Results {
    let (_handle, task) = start(client, session);
    let (asked, req, reply) = consent(media).await;
    assert_eq!(asked, session);
    assert_eq!(req.devices, devices);
    reply.send(RemoteAnswer::Granted(devices)).unwrap();
    let (response, results) = answered(task).await;
    assert_eq!(response, 0);
    results
}

/// The input the D-Bus side passed on next.
async fn input(media: &mut FakeMedia) -> (String, RemoteInput) {
    match media.command().await {
        MediaCommand::RemoteNotify { session, input } => (session.to_string(), input),
        command => panic!("expected RemoteNotify, got {command:?}"),
    }
}

/// Calls the input method `method` with `body`.
async fn notify<B>(client: &Connection, method: &str, body: &B) -> zbus::Result<()>
where
    B: zbus::export::serde::Serialize + zvariant::DynamicType,
{
    call(client, PORTAL_PATH, INTERFACE, method, body).await
}

/// NotifyPointerMotion on `session`.
async fn motion(client: &Connection, session: &str, dx: f64, dy: f64) -> zbus::Result<()> {
    notify(client, "NotifyPointerMotion", &(path(session), no_options(), dx, dy)).await
}

/// The commands that end `session`'s remote control and stop its streams, which closing it
/// sends.
async fn stopped(media: &mut FakeMedia, session: &str) {
    match media.command().await {
        MediaCommand::RemoteStop { session: stopped } => assert_eq!(&*stopped, session),
        command => panic!("expected RemoteStop, got {command:?}"),
    }
    match media.command().await {
        MediaCommand::StopCasts { session: stopped } => assert_eq!(&*stopped, session),
        command => panic!("expected StopCasts, got {command:?}"),
    }
}

/// Calls `interface.method()` at `path`.
async fn call_on(client: &Connection, path: &str, interface: &str, method: &str) -> zbus::Result<()> {
    call(client, path, interface, method, &()).await
}

/// The started stream of output `name` as cast `cast`, node `node`.
fn stream(cast: u64, node: u32, name: &str) -> StreamInfo {
    StreamInfo {
        cast,
        node_id: node,
        serial: Some(u64::from(node) + 1000),
        source_type: SourceTypes::MONITOR,
        position: Some((0, 0)),
        size: (1920, 1080),
        mapping_id: name.into(),
        stream_id: "0".into(),
        persisted: PersistedSource::Output {
            connector: name.into(),
            make: String::new(),
            model: String::new(),
            serial: String::new(),
            unique: true,
        },
    }
}

type Properties = HashMap<String, OwnedValue>;

/// The `streams` of Start results.
fn streams(results: &Results) -> Vec<(u32, Properties)> {
    assert_eq!(results["streams"].value_signature(), "a(ua{sv})");
    <Vec<(u32, Properties)>>::try_from(results["streams"].try_clone().unwrap()).unwrap()
}

/*
 * The D-Bus side
 */

/// The interface is served with the properties the frontend copies: the devices Skarn lets a
/// session control and version 2, or no device without Skarn's remote desktop manager.
#[tokio::test]
async fn the_interface_has_its_properties() {
    for (capabilities, devices) in [(skarn_capabilities(), 7), (Capabilities::default(), 0)] {
        let bus = PrivateBus::start();
        let client = bus.connect().await;
        let _portal = remote_portal_with(&bus, capabilities, Duration::ZERO).await;
        let properties: HashMap<String, OwnedValue> = call(
            &client,
            PORTAL_PATH,
            "org.freedesktop.DBus.Properties",
            "GetAll",
            &(INTERFACE,),
        )
        .await
        .unwrap();
        let value = |key: &str| u32::try_from(&properties[key]).unwrap();
        assert_eq!(value("AvailableDeviceTypes"), devices);
        assert_eq!(value("version"), 2);
        assert_eq!(properties.len(), 2, "{properties:?}");
    }
}

/// Start asks Skarn about the devices SelectDevices chose, for the application, above its
/// window. Allowed, the results name the devices, share no clipboard and remember nothing; from
/// then on the session's input is passed on, for the devices allowed alone.
#[tokio::test]
async fn an_allowed_session_controls_the_devices_it_asked_for() {
    let bus = PrivateBus::start();
    let client = bus.connect().await;
    let mut portal = remote_portal(&bus).await;
    let (response, _) = create_session(&client, SESSION).await.unwrap();
    assert_eq!(response, 0);
    let devices = options(vec![("types", Value::from(3u32)), ("persist_mode", Value::from(2u32))]);
    assert_eq!(
        select_devices(&client, SESSION, devices).await.unwrap(),
        (0, Results::new())
    );
    assert_eq!(
        select_devices(&client, SESSION, no_options()).await.unwrap().0,
        2,
        "a second time"
    );
    // Before Start the session controls nothing.
    motion(&client, SESSION, 1.0, 2.0).await.unwrap();

    let (_handle, task) = start(&client, SESSION);
    let (session, req, reply) = consent(&mut portal.media).await;
    assert_eq!(session, SESSION);
    assert_eq!(
        req,
        RemoteRequest {
            app_id: APP.into(),
            app_name: String::new(),
            parent_window: "x11:2a".into(),
            devices: KEYBOARD_AND_POINTER,
        }
    );
    // Nor while the user is asked.
    motion(&client, SESSION, 1.0, 2.0).await.unwrap();
    reply.send(RemoteAnswer::Granted(KEYBOARD_AND_POINTER)).unwrap();
    let (response, results) = answered(task).await;
    assert_eq!(response, 0);
    assert_eq!(u32::try_from(&results["devices"]), Ok(3));
    assert_eq!(bool::try_from(&results["clipboard_enabled"]), Ok(false));
    assert_eq!(u32::try_from(&results["persist_mode"]), Ok(0), "asked for, and not remembered");
    assert_eq!(results.len(), 3, "{results:?}");
    assert_eq!(start(&client, SESSION).1.await.unwrap().unwrap().0, 2, "a second Start");

    let session = || path(SESSION);
    motion(&client, SESSION, 1.5, -2.0).await.unwrap();
    assert_eq!(
        input(&mut portal.media).await,
        (SESSION.to_owned(), RemoteInput::PointerMotion { dx: 1.5, dy: -2.0 }),
        "the first input to arrive: what came before the answer went nowhere"
    );
    notify(&client, "NotifyPointerButton", &(session(), no_options(), 0x110i32, 1u32))
        .await
        .unwrap();
    notify(&client, "NotifyPointerButton", &(session(), no_options(), 0x110i32, 0u32))
        .await
        .unwrap();
    let finish = options(vec![("finish", Value::from(true))]);
    notify(&client, "NotifyPointerAxis", &(session(), finish, 0.0f64, 12.5f64))
        .await
        .unwrap();
    notify(&client, "NotifyPointerAxis", &(session(), no_options(), 3.0f64, 0.0f64))
        .await
        .unwrap();
    notify(&client, "NotifyPointerAxisDiscrete", &(session(), no_options(), 0u32, -2i32))
        .await
        .unwrap();
    notify(&client, "NotifyPointerAxisDiscrete", &(session(), no_options(), 1u32, 1i32))
        .await
        .unwrap();
    notify(&client, "NotifyKeyboardKeycode", &(session(), no_options(), 30i32, 1u32))
        .await
        .unwrap();
    notify(&client, "NotifyKeyboardKeysym", &(session(), no_options(), 0x61i32, 0u32))
        .await
        .unwrap();
    let expected = [
        RemoteInput::PointerButton {
            button: 0x110,
            pressed: true,
        },
        RemoteInput::PointerButton {
            button: 0x110,
            pressed: false,
        },
        RemoteInput::PointerAxis {
            dx: 0.0,
            dy: 12.5,
            finish: true,
        },
        RemoteInput::PointerAxis {
            dx: 3.0,
            dy: 0.0,
            finish: false,
        },
        RemoteInput::PointerAxisDiscrete {
            horizontal: false,
            steps: -2,
        },
        RemoteInput::PointerAxisDiscrete {
            horizontal: true,
            steps: 1,
        },
        RemoteInput::KeyboardKeycode {
            keycode: 30,
            pressed: true,
        },
        RemoteInput::KeyboardKeysym {
            keysym: 0x61,
            pressed: false,
        },
    ];
    for expected in expected {
        assert_eq!(input(&mut portal.media).await, (SESSION.to_owned(), expected));
    }

    // What makes no sense is dropped: a touch (not allowed), a position (the session shares no
    // stream), a state that is neither, a negative key, an axis that is none, a number that is
    // none.
    notify(&client, "NotifyTouchUp", &(session(), no_options(), 0u32))
        .await
        .unwrap();
    let absolute = (session(), no_options(), 42u32, 1.0f64, 1.0f64);
    notify(&client, "NotifyPointerMotionAbsolute", &absolute).await.unwrap();
    notify(&client, "NotifyPointerButton", &(session(), no_options(), 0x110i32, 2u32))
        .await
        .unwrap();
    notify(&client, "NotifyKeyboardKeycode", &(session(), no_options(), -1i32, 1u32))
        .await
        .unwrap();
    notify(&client, "NotifyPointerAxisDiscrete", &(session(), no_options(), 2u32, 1i32))
        .await
        .unwrap();
    motion(&client, SESSION, f64::NAN, 0.0).await.unwrap();
    motion(&client, SESSION, 0.0, f64::INFINITY).await.unwrap();
    motion(&client, SESSION, 7.0, 7.0).await.unwrap();
    assert_eq!(
        input(&mut portal.media).await,
        (SESSION.to_owned(), RemoteInput::PointerMotion { dx: 7.0, dy: 7.0 }),
        "nothing in between went on"
    );
}

/// A refusal is response 1, and the application is not asked again for a while; Skarn unable
/// to ask is response 2, and so is a session that asks for nothing. Skarn allowing a device
/// that was not asked for gives the session no more than it asked for.
#[tokio::test]
async fn a_start_fails_as_the_consent_does() {
    let bus = PrivateBus::start();
    let client = bus.connect().await;
    let mut portal = remote_portal_with(&bus, skarn_capabilities(), Duration::from_secs(60)).await;
    let session = |name: &str| format!("/org/freedesktop/portal/desktop/session/1_42/{name}");

    // Skarn cannot ask: no answer of the user's, so the next Start asks again.
    selected(&client, &session("a"), 2).await;
    let (_handle, task) = start(&client, &session("a"));
    let (_, _, reply) = consent(&mut portal.media).await;
    reply.send(RemoteAnswer::Unavailable).unwrap();
    assert_eq!(answered(task).await, (2, Results::new()));

    // No answer at all.
    selected(&client, &session("b"), 2).await;
    let (_handle, task) = start(&client, &session("b"));
    let (_, _, reply) = consent(&mut portal.media).await;
    drop(reply);
    assert_eq!(answered(task).await, (2, Results::new()));
    // Whatever Skarn made of the question is taken back.
    match portal.media.command().await {
        MediaCommand::RemoteStop { session: stopped } => assert_eq!(*stopped, session("b")),
        command => panic!("expected RemoteStop, got {command:?}"),
    }

    // More than was asked for is not taken.
    selected(&client, &session("c"), 2).await;
    let (_handle, task) = start(&client, &session("c"));
    let (_, req, reply) = consent(&mut portal.media).await;
    assert_eq!(req.devices, DeviceTypes::POINTER);
    reply.send(RemoteAnswer::Granted(DeviceTypes::all())).unwrap();
    let (response, results) = answered(task).await;
    assert_eq!(response, 0);
    assert_eq!(u32::try_from(&results["devices"]), Ok(2));
    assert!(!results.contains_key("persist_mode"), "not asked for");
    notify(&client, "NotifyKeyboardKeycode", &(path(&session("c")), no_options(), 30i32, 1u32))
        .await
        .unwrap();
    motion(&client, &session("c"), 1.0, 1.0).await.unwrap();
    assert!(matches!(
        input(&mut portal.media).await.1,
        RemoteInput::PointerMotion { .. }
    ));

    // A session nothing was selected for, and one that selected no device, have nothing to ask.
    assert_eq!(create_session(&client, &session("d")).await.unwrap().0, 0);
    assert_eq!(start(&client, &session("d")).1.await.unwrap().unwrap().0, 2);
    selected(&client, &session("e"), 0).await;
    assert_eq!(start(&client, &session("e")).1.await.unwrap().unwrap().0, 2);

    // The user refused: response 1, and the next Start of the application is cancelled without
    // asking.
    selected(&client, &session("f"), 3).await;
    let (_handle, task) = start(&client, &session("f"));
    let (_, _, reply) = consent(&mut portal.media).await;
    reply.send(RemoteAnswer::Denied).unwrap();
    assert_eq!(answered(task).await, (1, Results::new()));
    selected(&client, &session("g"), 3).await;
    assert_eq!(answered(start(&client, &session("g")).1).await, (1, Results::new()));
    assert!(portal.media.try_command().is_none(), "nobody was asked");
}

/// A session that shares its screen: ScreenCast's SelectSources on the RemoteDesktop session
/// says what, never remembered; Start asks for the control first, then shows the picker and
/// starts the streams, which the results list. Positions are inside a stream the session names
/// by its node. The session ends with its last stream.
#[tokio::test]
async fn a_session_that_shares_its_screen_starts_its_streams_after_the_consent() {
    let bus = PrivateBus::start();
    let client = bus.connect().await;
    let mut signals = closed_signals(&client).await;
    let mut portal = remote_portal(&bus).await;
    // The sources may be selected first.
    assert_eq!(create_session(&client, SESSION).await.unwrap().0, 0);
    let sources = options(vec![
        ("types", Value::from(1u32)),
        ("persist_mode", Value::from(2u32)),
        ("cursor_mode", Value::from(2u32)),
    ]);
    assert_eq!(
        select_sources(&client, SESSION, sources).await.unwrap(),
        (0, Results::new())
    );
    assert_eq!(
        select_sources(&client, SESSION, no_options()).await.unwrap().0,
        2,
        "a second time"
    );
    let devices = options(vec![("types", Value::from(6u32))]);
    assert_eq!(
        select_devices(&client, SESSION, devices).await.unwrap(),
        (0, Results::new())
    );
    // The session is not ScreenCast's to start.
    assert_eq!(
        start_on(&client, screencast::INTERFACE, SESSION).1.await.unwrap().unwrap().0,
        2
    );

    let (_handle, task) = start(&client, SESSION);
    let (_, req, reply) = consent(&mut portal.media).await;
    assert_eq!(req.devices, DeviceTypes::POINTER | DeviceTypes::TOUCHSCREEN);
    reply.send(RemoteAnswer::Granted(req.devices)).unwrap();
    let (req, reply): (PickRequest, _) = match portal.media.command().await {
        MediaCommand::Pick { req, reply, .. } => (req, reply),
        command => panic!("expected Pick, got {command:?}"),
    };
    assert_eq!(req.app_id, APP);
    assert_eq!(req.parent_window, "x11:2a");
    assert_eq!(req.persist_mode, PersistMode::None, "no Remember switch");
    assert!(req.preselect.is_empty());
    let chosen = PickOutcome::Selected {
        sources: vec![(SourceRef::Output { name: "DP-1".into() }, None)],
        cursor_visible: true,
        remember: true,
    };
    reply.send(chosen).unwrap();
    let (casts, reply): (Vec<CastRequest>, _) = match portal.media.command().await {
        MediaCommand::StartCasts {
            session, casts, reply, ..
        } => {
            assert_eq!(&*session, SESSION);
            (casts, reply)
        }
        command => panic!("expected StartCasts, got {command:?}"),
    };
    assert_eq!(casts.len(), 1);
    assert_eq!(casts[0].source, SourceRef::Output { name: "DP-1".into() });
    reply.send(Ok(vec![stream(7, 42, "DP-1")])).unwrap();
    let (response, results) = answered(task).await;
    assert_eq!(response, 0);
    assert_eq!(u32::try_from(&results["devices"]), Ok(6));
    assert_eq!(bool::try_from(&results["clipboard_enabled"]), Ok(false));
    let listed = streams(&results);
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].0, 42);
    assert_eq!(<&str>::try_from(&listed[0].1["mapping_id"]), Ok("DP-1"));
    assert!(!results.contains_key("restore_data"));
    assert!(!results.contains_key("persist_mode"), "SelectDevices did not ask");

    // Positions are inside the stream named; in another, they are nowhere.
    let monitor = SourceRef::Output { name: "DP-1".into() };
    let at = |stream: u32, x: f64, y: f64| (path(SESSION), no_options(), stream, x, y);
    notify(&client, "NotifyPointerMotionAbsolute", &at(43, 1.0, 1.0))
        .await
        .unwrap();
    notify(&client, "NotifyPointerMotionAbsolute", &at(42, 10.5, 20.0))
        .await
        .unwrap();
    let touch = |stream: u32, slot: u32, x: f64, y: f64| (path(SESSION), no_options(), stream, slot, x, y);
    notify(&client, "NotifyTouchDown", &touch(43, 0, 1.0, 1.0)).await.unwrap();
    notify(&client, "NotifyTouchDown", &touch(42, 1, 100.0, 50.0))
        .await
        .unwrap();
    notify(&client, "NotifyTouchMotion", &touch(42, 1, 101.0, 50.5))
        .await
        .unwrap();
    notify(&client, "NotifyTouchUp", &(path(SESSION), no_options(), 1u32))
        .await
        .unwrap();
    // The keyboard was not asked for.
    notify(&client, "NotifyKeyboardKeycode", &(path(SESSION), no_options(), 30i32, 1u32))
        .await
        .unwrap();
    let expected = [
        RemoteInput::PointerMotionAbsolute {
            target: monitor.clone(),
            x: 10.5,
            y: 20.0,
        },
        RemoteInput::TouchDown {
            target: monitor.clone(),
            slot: 1,
            x: 100.0,
            y: 50.0,
        },
        RemoteInput::TouchMotion {
            target: monitor,
            slot: 1,
            x: 101.0,
            y: 50.5,
        },
        RemoteInput::TouchUp { slot: 1 },
    ];
    for expected in expected {
        assert_eq!(input(&mut portal.media).await, (SESSION.to_owned(), expected));
    }

    // Its only stream ends: an application that sees nothing controls nothing.
    portal.media.emit(MediaEvent::CastEnded {
        session: SESSION.into(),
        cast: 7,
        reason: EndReason::SourceGone,
    });
    assert_eq!(next_closed(&mut signals).await, SESSION);
    stopped(&mut portal.media, SESSION).await;
    assert!(!portal.core.sessions().contains(SESSION));
}

/// A dismissed picker, or streams that do not start, fail the Start after the user allowed the
/// control, which is taken back at once.
#[tokio::test]
async fn a_failed_screencast_takes_the_remote_control_back() {
    let bus = PrivateBus::start();
    let client = bus.connect().await;
    let mut portal = remote_portal(&bus).await;
    for (session, dismissed) in [(SESSION, true), (OTHER_SESSION, false)] {
        selected(&client, session, 3).await;
        assert_eq!(select_sources(&client, session, no_options()).await.unwrap().0, 0);
        let (_handle, task) = start(&client, session);
        let (_, req, reply) = consent(&mut portal.media).await;
        reply.send(RemoteAnswer::Granted(req.devices)).unwrap();
        let reply = match portal.media.command().await {
            MediaCommand::Pick { reply, .. } => reply,
            command => panic!("expected Pick, got {command:?}"),
        };
        let response = if dismissed {
            let cancelled = PickOutcome::Cancelled {
                reason: PickerCancel::Dismissed,
            };
            reply.send(cancelled).unwrap();
            1
        } else {
            let chosen = PickOutcome::Selected {
                sources: vec![(SourceRef::Output { name: "DP-1".into() }, None)],
                cursor_visible: false,
                remember: false,
            };
            reply.send(chosen).unwrap();
            match portal.media.command().await {
                MediaCommand::StartCasts { reply, .. } => reply.send(Err(CastError::SourceGone)).unwrap(),
                command => panic!("expected StartCasts, got {command:?}"),
            }
            2
        };
        assert_eq!(answered(task).await, (response, Results::new()));
        match portal.media.command().await {
            MediaCommand::RemoteStop { session: stopped } => assert_eq!(&*stopped, session),
            command => panic!("expected RemoteStop, got {command:?}"),
        }
        // The session started nothing.
        motion(&client, session, 1.0, 1.0).await.unwrap();
        // The frontend closes it after such an answer.
        call_on(&client, session, session::INTERFACE, "Close").await.unwrap();
        stopped(&mut portal.media, session).await;
    }
    assert!(portal.media.try_command().is_none());
}

/// Closing the request while the user is asked closes Skarn's dialog; closing the session ends
/// its remote control and stops its streams, whenever it comes.
#[tokio::test]
async fn closing_the_request_or_the_session_ends_the_remote_control() {
    let bus = PrivateBus::start();
    let client = bus.connect().await;
    let mut signals = closed_signals(&client).await;
    let mut portal = remote_portal(&bus).await;

    // The request, while the dialog is up.
    selected(&client, SESSION, 3).await;
    let (handle, task) = start(&client, SESSION);
    let (_, _, reply) = consent(&mut portal.media).await;
    call_on(&client, handle.as_str(), request::INTERFACE, "Close")
        .await
        .unwrap();
    assert_eq!(answered(task).await, (1, Results::new()));
    match portal.media.command().await {
        MediaCommand::RemoteStop { session } => assert_eq!(&*session, SESSION),
        command => panic!("expected RemoteStop, got {command:?}"),
    }
    assert!(reply.is_closed(), "nobody waits for the answer");
    call_on(&client, SESSION, session::INTERFACE, "Close").await.unwrap();
    stopped(&mut portal.media, SESSION).await;

    // The session, while the dialog is up: its Start is cancelled with it.
    selected(&client, SESSION, 3).await;
    let (_handle, task) = start(&client, SESSION);
    let (_, _, _reply) = consent(&mut portal.media).await;
    call_on(&client, SESSION, session::INTERFACE, "Close").await.unwrap();
    assert_eq!(answered(task).await, (1, Results::new()));
    // The Start's own, and the session's.
    let mut stops = 0;
    for _ in 0..3 {
        match portal.media.command().await {
            MediaCommand::RemoteStop { session } => {
                assert_eq!(&*session, SESSION);
                stops += 1;
            }
            MediaCommand::StopCasts { session } => assert_eq!(&*session, SESSION),
            command => panic!("expected RemoteStop or StopCasts, got {command:?}"),
        }
    }
    assert_eq!(stops, 2);

    // The session, once it controls the seat.
    selected(&client, SESSION, 3).await;
    allowed(&client, &mut portal.media, SESSION, KEYBOARD_AND_POINTER).await;
    call_on(&client, SESSION, session::INTERFACE, "Close").await.unwrap();
    stopped(&mut portal.media, SESSION).await;
    let err = motion(&client, SESSION, 1.0, 1.0).await.unwrap_err();
    assert_eq!(error_name(&err), "org.freedesktop.DBus.Error.Failed");
    // The frontend closed them all: nobody is told.
    no_closed(&mut signals).await;
    assert!(portal.media.try_command().is_none());
}

/// Skarn ends the remote control (the user took it back): the portal closes the session, and
/// the application hears `Closed`. A session that is gone already is left alone.
#[tokio::test]
async fn skarn_ending_the_remote_control_closes_the_session() {
    let bus = PrivateBus::start();
    let client = bus.connect().await;
    let mut signals = closed_signals(&client).await;
    let mut portal = remote_portal(&bus).await;
    selected(&client, SESSION, 3).await;
    allowed(&client, &mut portal.media, SESSION, KEYBOARD_AND_POINTER).await;
    selected(&client, OTHER_SESSION, 2).await;
    allowed(&client, &mut portal.media, OTHER_SESSION, DeviceTypes::POINTER).await;

    portal.media.emit(MediaEvent::RemoteClosed {
        session: SESSION.into(),
    });
    assert_eq!(next_closed(&mut signals).await, SESSION);
    stopped(&mut portal.media, SESSION).await;
    assert!(!portal.core.sessions().contains(SESSION));
    assert!(motion(&client, SESSION, 1.0, 1.0).await.is_err());
    // The other one goes on.
    motion(&client, OTHER_SESSION, 2.0, 3.0).await.unwrap();
    assert_eq!(
        input(&mut portal.media).await,
        (OTHER_SESSION.to_owned(), RemoteInput::PointerMotion { dx: 2.0, dy: 3.0 })
    );

    // Once more, for a session that is closed: nothing happens.
    portal.media.emit(MediaEvent::RemoteClosed {
        session: SESSION.into(),
    });
    no_closed(&mut signals).await;
    assert!(portal.core.sessions().contains(OTHER_SESSION));
    assert!(portal.media.try_command().is_none());
}

/// ConnectToEIS hands the application the socket Skarn serves libei on; without one, or for a
/// session that controls nothing, it fails.
#[tokio::test]
async fn connect_to_eis_hands_on_skarns_socket() {
    let bus = PrivateBus::start();
    let client = bus.connect().await;
    let mut portal = remote_portal(&bus).await;
    let connect = |session: &'static str| {
        let client = client.clone();
        tokio::spawn(async move {
            let body = (path(session), APP, no_options());
            call::<_, zvariant::OwnedFd>(&client, PORTAL_PATH, INTERFACE, "ConnectToEIS", &body).await
        })
    };

    // Not before the session started.
    selected(&client, SESSION, 3).await;
    let err = within("the refusal", connect(SESSION)).await.unwrap().unwrap_err();
    assert_eq!(error_name(&err), "org.freedesktop.DBus.Error.Failed");
    assert!(portal.media.try_command().is_none(), "Skarn was not asked");
    allowed(&client, &mut portal.media, SESSION, KEYBOARD_AND_POINTER).await;

    let task = connect(SESSION);
    let reply = match portal.media.command().await {
        MediaCommand::RemoteConnectEis { session, reply } => {
            assert_eq!(&*session, SESSION);
            reply
        }
        command => panic!("expected RemoteConnectEis, got {command:?}"),
    };
    let (mut ours, theirs) = UnixStream::pair().unwrap();
    reply.send(Some(OwnedFd::from(theirs))).unwrap();
    let socket = within("the socket", task).await.unwrap().unwrap();
    let mut socket = UnixStream::from(OwnedFd::from(socket));
    ours.write_all(b"eis").unwrap();
    let mut read = [0; 3];
    socket.read_exact(&mut read).unwrap();
    assert_eq!(&read, b"eis", "the very socket Skarn handed out");

    // Skarn has none to give.
    let task = connect(SESSION);
    match portal.media.command().await {
        MediaCommand::RemoteConnectEis { reply, .. } => reply.send(None).unwrap(),
        command => panic!("expected RemoteConnectEis, got {command:?}"),
    }
    let err = within("the refusal", task).await.unwrap().unwrap_err();
    assert_eq!(error_name(&err), "org.freedesktop.DBus.Error.Failed");

    // A session of another interface has none.
    let screencast = (handle(), path(OTHER_SESSION), APP, no_options());
    let created: Reply = call(&client, PORTAL_PATH, screencast::INTERFACE, "CreateSession", &screencast)
        .await
        .unwrap();
    assert_eq!(created.0, 0);
    let err = within("the refusal", connect(OTHER_SESSION))
        .await
        .unwrap()
        .unwrap_err();
    assert_eq!(error_name(&err), "org.freedesktop.DBus.Error.Failed");
    assert!(portal.media.try_command().is_none());
}

/// The methods answer for RemoteDesktop sessions alone: on a ScreenCast session, or on none,
/// the selections and Start are response 2 and input fails.
#[tokio::test]
async fn other_sessions_are_not_remote_desktop_sessions() {
    let bus = PrivateBus::start();
    let client = bus.connect().await;
    let mut portal = remote_portal(&bus).await;
    let screencast = (handle(), path(SESSION), APP, no_options());
    let created: Reply = call(&client, PORTAL_PATH, screencast::INTERFACE, "CreateSession", &screencast)
        .await
        .unwrap();
    assert_eq!(created.0, 0);
    for session in [SESSION, OTHER_SESSION] {
        assert_eq!(select_devices(&client, session, no_options()).await.unwrap().0, 2);
        assert_eq!(start(&client, session).1.await.unwrap().unwrap().0, 2);
        let err = motion(&client, session, 1.0, 1.0).await.unwrap_err();
        assert_eq!(error_name(&err), "org.freedesktop.DBus.Error.Failed");
    }
    // The ScreenCast session is still ScreenCast's.
    assert_eq!(select_sources(&client, SESSION, no_options()).await.unwrap().0, 0);
    assert_eq!(select_sources(&client, OTHER_SESSION, no_options()).await.unwrap().0, 2);
    assert!(portal.media.try_command().is_none());
}

/*
 * The media thread
 */

/// Skarn with remote control and two monitors.
fn remote_setup() -> Setup {
    Setup {
        remote_desktop: true,
        ..Setup::default()
    }
}

/// The fake Skarn with `setup`, and the media thread on its socket.
struct MediaRun {
    skarn: FakeSkarn,
    media: MediaHandle,
    events: MediaEvents,
    thread: Option<MediaThread>,
}

impl MediaRun {
    fn start(setup: Setup) -> MediaRun {
        let (skarn, portal_end) = FakeSkarn::start(setup);
        let (media, events, end) = api::channels();
        let thread = media::spawn(WaylandConnection::from_socket(portal_end).unwrap(), end).unwrap();
        MediaRun {
            skarn,
            media,
            events,
            thread: Some(thread),
        }
    }

    fn capabilities(&self) -> Capabilities {
        self.thread.as_ref().unwrap().capabilities
    }

    /// Asks for remote control of `devices` as `session`; returns where the answer arrives.
    fn ask(&self, session: &str, devices: DeviceTypes) -> oneshot::Receiver<RemoteAnswer> {
        let (reply, answer) = oneshot::channel();
        let req = RemoteRequest {
            app_id: APP.into(),
            app_name: String::new(),
            parent_window: "x11:2a".into(),
            devices,
        };
        let command = MediaCommand::RemoteStart {
            session: session.into(),
            req,
            reply,
        };
        self.media.send(command).unwrap();
        answer
    }

    /// [`MediaRun::ask`], waiting for the answer.
    fn asked(&self, session: &str, devices: DeviceTypes) -> RemoteAnswer {
        self.ask(session, devices)
            .blocking_recv()
            .expect("the media thread dropped the reply")
    }

    fn notify(&self, session: &str, input: RemoteInput) {
        let command = MediaCommand::RemoteNotify {
            session: session.into(),
            input,
        };
        self.media.send(command).unwrap();
    }

    /// Asks for a libei connection to `session` and waits for the answer.
    fn connect_eis(&self, session: &str) -> Option<OwnedFd> {
        let (reply, answer) = oneshot::channel();
        let command = MediaCommand::RemoteConnectEis {
            session: session.into(),
            reply,
        };
        self.media.send(command).unwrap();
        answer.blocking_recv().expect("the media thread dropped the reply")
    }

    fn stop(&self, session: &str) {
        let command = MediaCommand::RemoteStop {
            session: session.into(),
        };
        self.media.send(command).unwrap();
    }

    /// The session whose remote control Skarn ended next.
    fn closed(&mut self) -> String {
        let deadline = Instant::now() + PATIENCE;
        loop {
            match self.events.try_recv() {
                Ok(MediaEvent::RemoteClosed { session }) => return session.to_string(),
                // The first environment batch.
                Ok(_) => {}
                Err(_) => {
                    assert!(Instant::now() < deadline, "no RemoteClosed");
                    std::thread::sleep(Duration::from_millis(5));
                }
            }
        }
    }

    /// The `remote …` requests the fake received, without the prefix.
    fn remote_requests(&self) -> Vec<String> {
        self.skarn
            .requests()
            .iter()
            .filter_map(|line| line.strip_prefix("remote "))
            .map(str::to_owned)
            .collect()
    }
}

impl Drop for MediaRun {
    fn drop(&mut self) {
        let _ = self.media.send(MediaCommand::Shutdown);
        if let Some(thread) = self.thread.take() {
            thread.join(PATIENCE);
        }
    }
}

/// A session is made through the remote desktop manager, with the application, its window and
/// the devices; allowed, its input reaches Skarn as the wire spells it, positions inside the
/// output, the window or all outputs they belong to, and `connect_eis` brings Skarn's socket.
/// Stopped, its object goes.
#[test]
fn a_session_goes_through_the_remote_desktop_manager() {
    let run = MediaRun::start(remote_setup());
    assert!(run.capabilities().remote_desktop);
    run.skarn.wait_for("bind skarn_remote_desktop_manager_v1 1").unwrap();
    run.skarn.with(|skarn, _| skarn.remote_answer = FakeAnswer::Allow);
    assert_eq!(
        run.asked(SESSION, KEYBOARD_AND_POINTER),
        RemoteAnswer::Granted(KEYBOARD_AND_POINTER)
    );
    assert_eq!(
        run.skarn
            .count(&format!("create_remote_session {APP:?} \"\" \"x11:2a\" 3")),
        1
    );

    let output = SourceRef::Output { name: "DP-1".into() };
    let window = SourceRef::Toplevel {
        identifier: "f3a9c0de5b7a4e1f".into(),
    };
    let inputs = [
        RemoteInput::PointerMotion { dx: 1.5, dy: -2.25 },
        RemoteInput::PointerMotionAbsolute {
            target: output.clone(),
            x: 100.0,
            y: 50.5,
        },
        RemoteInput::PointerMotionAbsolute {
            target: window.clone(),
            x: 3.0,
            y: 4.0,
        },
        RemoteInput::PointerMotionAbsolute {
            target: SourceRef::AllOutputs,
            x: 2000.0,
            y: 10.0,
        },
        RemoteInput::PointerButton {
            button: 0x110,
            pressed: true,
        },
        RemoteInput::PointerButton {
            button: 0x110,
            pressed: false,
        },
        RemoteInput::PointerAxis {
            dx: 0.0,
            dy: 12.5,
            finish: true,
        },
        RemoteInput::PointerAxisDiscrete {
            horizontal: false,
            steps: -2,
        },
        RemoteInput::PointerAxisDiscrete {
            horizontal: true,
            steps: 1,
        },
        RemoteInput::KeyboardKeycode {
            keycode: 30,
            pressed: true,
        },
        RemoteInput::KeyboardKeysym {
            keysym: 0x61,
            pressed: false,
        },
        RemoteInput::TouchDown {
            target: output.clone(),
            slot: 1,
            x: 10.0,
            y: 20.0,
        },
        RemoteInput::TouchMotion {
            target: window,
            slot: 1,
            x: 11.0,
            y: 21.5,
        },
        RemoteInput::TouchUp { slot: 1 },
        // What is no number is left out; what is too large is cut to what the wire carries.
        RemoteInput::PointerMotion { dx: f64::NAN, dy: 1.0 },
        RemoteInput::PointerMotionAbsolute {
            target: output,
            x: 1.0,
            y: f64::INFINITY,
        },
        RemoteInput::PointerMotion { dx: 1e12, dy: -1e12 },
    ];
    for input in inputs {
        run.notify(SESSION, input);
    }
    // Input of a session Skarn was never asked about goes nowhere.
    run.notify(OTHER_SESSION, RemoteInput::PointerMotion { dx: 9.0, dy: 9.0 });
    let socket = run.connect_eis(SESSION).expect("a libei socket");
    assert!(run.connect_eis(OTHER_SESSION).is_none());
    assert_eq!(
        run.remote_requests(),
        [
            "pointer_motion 1.5 -2.25",
            "pointer_motion_absolute output DP-1 100 50.5",
            "pointer_motion_absolute toplevel f3a9c0de5b7a4e1f 3 4",
            "pointer_motion_absolute all_outputs 2000 10",
            "pointer_button 272 pressed",
            "pointer_button 272 released",
            "pointer_axis 0 12.5 1",
            "pointer_axis_discrete vertical -2",
            "pointer_axis_discrete horizontal 1",
            "keyboard_keycode 30 pressed",
            "keyboard_keysym 97 released",
            "touch_down output DP-1 1 10 20",
            "touch_motion toplevel f3a9c0de5b7a4e1f 1 11 21.5",
            "touch_up 1",
            "pointer_motion 8388607 -8388607",
            "connect_eis",
        ]
    );
    // The socket is the one Skarn made.
    run.skarn.with(|skarn, _| skarn.eis_write(b"eis"));
    let mut socket = UnixStream::from(socket);
    let mut read = [0; 3];
    socket.read_exact(&mut read).unwrap();
    assert_eq!(&read, b"eis");

    // Skarn without a socket to give.
    run.skarn.with(|skarn, _| skarn.remote_eis = false);
    assert!(run.connect_eis(SESSION).is_none());

    run.stop(SESSION);
    run.skarn.wait_for("skarn_remote_session_v1.destroy").unwrap();
    assert_eq!(run.skarn.query(|skarn, _| skarn.granted_remotes()), 0);
    // And nothing more of it reaches Skarn.
    let before = run.remote_requests().len();
    run.notify(SESSION, RemoteInput::PointerMotion { dx: 1.0, dy: 1.0 });
    assert!(run.connect_eis(SESSION).is_none());
    assert_eq!(run.remote_requests().len(), before);
}

/// A refusal and Skarn unable to ask are answered as such, and the session's object goes; a
/// session stopped while the user is asked takes its dialog along; Skarn ending an allowed one
/// is reported, once, and its pending libei connections are answered with none.
#[test]
fn sessions_end_as_skarn_or_the_portal_ends_them() {
    let mut run = MediaRun::start(remote_setup());
    // As Skarn answers without an output.
    assert_eq!(run.asked(SESSION, DeviceTypes::POINTER), RemoteAnswer::Unavailable);
    run.skarn.with(|skarn, _| skarn.remote_answer = FakeAnswer::Refuse);
    assert_eq!(run.asked(SESSION, DeviceTypes::POINTER), RemoteAnswer::Denied);
    // No device at all is not sent.
    assert_eq!(run.asked(SESSION, DeviceTypes::empty()), RemoteAnswer::Unavailable);
    // Both objects go, each a moment after its answer was heard.
    let deadline = Instant::now() + PATIENCE;
    while run.skarn.count("skarn_remote_session_v1.destroy") != 2 {
        assert!(Instant::now() < deadline, "{:?}", run.skarn.requests());
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(
        run.skarn
            .requests()
            .iter()
            .filter(|line| line.starts_with("create_remote_session"))
            .count(),
        2
    );

    // Stopped while the user is asked.
    run.skarn.with(|skarn, _| skarn.remote_answer = FakeAnswer::Wait);
    let mut answer = run.ask(SESSION, DeviceTypes::TOUCHSCREEN);
    run.skarn
        .wait_for(&format!("create_remote_session {APP:?} \"\" \"x11:2a\" 4"))
        .unwrap();
    assert_eq!(run.skarn.query(|skarn, _| skarn.waiting_remotes()), 1);
    run.stop(SESSION);
    let deadline = Instant::now() + PATIENCE;
    while run.skarn.query(|skarn, _| skarn.waiting_remotes()) != 0 {
        assert!(Instant::now() < deadline, "the dialog stayed up");
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(answer.try_recv().is_err(), "nobody is answered");

    // Two allowed sessions; Skarn ends them, as the user does.
    for session in [SESSION, OTHER_SESSION] {
        let answer = run.ask(session, KEYBOARD_AND_POINTER);
        let deadline = Instant::now() + PATIENCE;
        while run.skarn.query(|skarn, _| skarn.waiting_remotes()) != 1 {
            assert!(Instant::now() < deadline, "the session was not asked for");
            std::thread::sleep(Duration::from_millis(5));
        }
        run.skarn.with(|skarn, _| skarn.answer_remotes(FakeAnswer::Allow));
        assert_eq!(
            answer.blocking_recv().unwrap(),
            RemoteAnswer::Granted(KEYBOARD_AND_POINTER)
        );
    }
    run.skarn.with(|skarn, _| skarn.close_remotes());
    let mut closed = [run.closed(), run.closed()];
    closed.sort();
    assert_eq!(closed, [SESSION, OTHER_SESSION]);
    // Their objects went, and nothing more of them reaches Skarn.
    let deadline = Instant::now() + PATIENCE;
    while run.skarn.count("skarn_remote_session_v1.destroy") != 5 {
        assert!(Instant::now() < deadline, "{:?}", run.skarn.requests());
        std::thread::sleep(Duration::from_millis(5));
    }
    run.notify(SESSION, RemoteInput::PointerMotion { dx: 1.0, dy: 1.0 });
    assert!(run.connect_eis(SESSION).is_none());
    assert!(run.remote_requests().is_empty(), "{:?}", run.remote_requests());
}

/// Without Skarn's remote desktop manager there is nobody to ask: the capability is off, and a
/// session is unavailable at once.
#[test]
fn without_the_remote_desktop_manager_there_is_no_remote_control() {
    let run = MediaRun::start(Setup::default());
    assert!(!run.capabilities().remote_desktop);
    assert_eq!(run.capabilities().device_types(), DeviceTypes::empty());
    assert_eq!(run.asked(SESSION, DeviceTypes::all()), RemoteAnswer::Unavailable);
    assert!(run.connect_eis(SESSION).is_none());
    run.notify(SESSION, RemoteInput::TouchUp { slot: 0 });
    run.stop(SESSION);
    assert!(run.remote_requests().is_empty());
}

/*
 * The portal binary
 */

/// The portal binary as Skarn starts it, on a fake Skarn with `setup`, on `bus`.
fn spawn_portal(setup: Setup, dirs: &Dirs, bus: &PrivateBus) -> (FakeSkarn, Child) {
    let (skarn, portal_end) = FakeSkarn::start(setup);
    let mut command = portal(dirs);
    command
        .arg("--allow-any-sender")
        .env("WAYLAND_SOCKET", "0")
        .env("DBUS_SESSION_BUS_ADDRESS", bus.address())
        .env("SKARN_PORTAL_LOG", "off")
        .env("SKARN_PORTAL_NO_XDP_RESTART", "1")
        .env_remove("SKARN_PORTAL_AUTOPICK")
        // Never the desktop's PipeWire.
        .env_remove("PIPEWIRE_REMOTE")
        .env_remove("PIPEWIRE_RUNTIME_DIR")
        .stdin(Stdio::from(OwnedFd::from(portal_end)))
        .stderr(Stdio::piped());
    (skarn, command.spawn().unwrap())
}

/// Waits until the portal owns its name.
async fn serving(client: &Connection) {
    let bus = zbus::fdo::DBusProxy::new(client).await.unwrap();
    let deadline = Instant::now() + PATIENCE;
    while bus.get_name_owner(BUS_NAME.try_into().unwrap()).await.is_err() {
        assert!(Instant::now() < deadline, "the portal did not claim its name");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// The portal offers the devices Skarn does; a session the user allows sends its input to
/// Skarn and gets Skarn's libei socket; when Skarn ends it, the application hears `Closed` and
/// the session is gone.
#[tokio::test]
async fn the_portal_passes_a_sessions_input_to_skarn() {
    let bus = PrivateBus::start();
    let client = bus.connect().await;
    let mut signals = closed_signals(&client).await;
    let dirs = Dirs::new();
    let (skarn, mut child) = spawn_portal(remote_setup(), &dirs, &bus);
    serving(&client).await;
    let devices: OwnedValue = call(
        &client,
        PORTAL_PATH,
        "org.freedesktop.DBus.Properties",
        "Get",
        &(INTERFACE, "AvailableDeviceTypes"),
    )
    .await
    .unwrap();
    assert_eq!(u32::try_from(&devices), Ok(7));

    // The user allows.
    skarn.with(|skarn, _| skarn.remote_answer = FakeAnswer::Allow);
    selected(&client, SESSION, 3).await;
    let (response, results) = answered(start(&client, SESSION).1).await;
    assert_eq!(response, 0);
    assert_eq!(u32::try_from(&results["devices"]), Ok(3));
    assert_eq!(
        skarn.count(&format!("create_remote_session {APP:?} \"\" \"x11:2a\" 3")),
        1
    );

    motion(&client, SESSION, 3.0, 4.5).await.unwrap();
    notify(&client, "NotifyKeyboardKeycode", &(path(SESSION), no_options(), 30i32, 1u32))
        .await
        .unwrap();
    notify(&client, "NotifyTouchUp", &(path(SESSION), no_options(), 0u32))
        .await
        .unwrap();
    notify(&client, "NotifyKeyboardKeycode", &(path(SESSION), no_options(), 30i32, 0u32))
        .await
        .unwrap();
    skarn.wait_for("remote keyboard_keycode 30 released").unwrap();
    let remote: Vec<String> = skarn
        .requests()
        .into_iter()
        .filter(|line| line.starts_with("remote "))
        .collect();
    assert_eq!(
        remote,
        [
            "remote pointer_motion 3 4.5",
            "remote keyboard_keycode 30 pressed",
            "remote keyboard_keycode 30 released",
        ],
        "the touch, which was not allowed, went nowhere"
    );

    let body = (path(SESSION), APP, no_options());
    let socket: zvariant::OwnedFd = call(&client, PORTAL_PATH, INTERFACE, "ConnectToEIS", &body)
        .await
        .unwrap();
    skarn.with(|skarn, _| skarn.eis_write(b"eis"));
    let mut socket = UnixStream::from(OwnedFd::from(socket));
    let mut read = [0; 3];
    socket.read_exact(&mut read).unwrap();
    assert_eq!(&read, b"eis");

    // The user takes the control back.
    skarn.with(|skarn, _| skarn.close_remotes());
    assert_eq!(next_closed(&mut signals).await, SESSION);
    skarn.wait_for("skarn_remote_session_v1.destroy").unwrap();
    assert!(motion(&client, SESSION, 1.0, 1.0).await.is_err());

    // The user refuses the next one.
    skarn.with(|skarn, _| skarn.remote_answer = FakeAnswer::Refuse);
    selected(&client, OTHER_SESSION, 2).await;
    assert_eq!(answered(start(&client, OTHER_SESSION).1).await, (1, Results::new()));
    assert_eq!(
        skarn.count(&format!("create_remote_session {APP:?} \"\" \"x11:2a\" 2")),
        1
    );
    motion(&client, OTHER_SESSION, 1.0, 1.0).await.unwrap();
    call_on(&client, OTHER_SESSION, session::INTERFACE, "Close")
        .await
        .unwrap();

    rustix::process::kill_process(rustix::process::Pid::from_child(&child), rustix::process::Signal::TERM).unwrap();
    let status = wait_exit(&mut child).await;
    assert_eq!(status.code(), Some(0), "stderr:\n{}", stderr_of(&mut child));
}
