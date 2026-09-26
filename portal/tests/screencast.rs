//! ScreenCast on a private bus.
//!
//! First the D-Bus side against the fake media thread (`common/mod.rs`): the properties, the
//! order of the methods, what Start asks the picker for (D21: all outputs only with Skarn's
//! all-outputs sources), how the answers become responses (D32) and results, an application that
//! asks again right after a dismissal (not asked for a while), several sources as several
//! streams, closing the request or the session while Start waits, and the end of the
//! streams; restore data that finds everything again (no picker), that does not (the picker with
//! what it found selected) or is not the application's, and the Remember switch (D27). Then the
//! media thread's pickers and `SKARN_PORTAL_AUTOPICK` against the fake Skarn
//! (`common/skarn.rs`). Last the portal binary as Skarn starts it, with the fake Skarn and a
//! private PipeWire daemon (`common/pipewire.rs`): a monitor shared through the switch reaches a
//! consumer, and the session ends with the monitor; without the switch Skarn's picker is asked.
//! A Skarn without a picker answers it unavailable; one with a picker, scripted by the test,
//! shares monitors, a window and all monitors at once, each stream reaching a consumer with the
//! properties D21 gives it and the cursor as the picker's switch says; each way the picker is
//! cancelled is the response D32 names; a remembered choice comes back without the picker, also
//! from another port, and in part with the picker; and Remember turned off gives no token.
//!
//! Nothing reaches the desktop's session bus, compositor or PipeWire.

mod common;

use std::collections::HashMap;
use std::os::fd::OwnedFd;
use std::process::{Child, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use common::pipewire::{Consumer, PrivatePipeWire};
use common::skarn::{ALL_OUTPUTS, NOT_A_GPU, Output, Picked, PickerAnswer, Setup, Window, pattern};
use common::*;
use skarn_protocols::portal::v1::server::skarn_portal_manager_v1::Capability;
use skarn_protocols::portal::v1::server::skarn_screencast_picker_v1::CancelReason;
use tokio::sync::oneshot;
use wayland_client::Connection as WaylandConnection;
use xdg_desktop_portal_skarn::dbus::options::Results;
use xdg_desktop_portal_skarn::dbus::{self, BUS_NAME, PORTAL_PATH, request, session};
use xdg_desktop_portal_skarn::media::api::{
    self, Capabilities, CastError, CastRequest, CursorMode, CursorModes, EndReason, MediaCommand, MediaEvent,
    MediaHandle, OpId, PersistMode, PersistedSource, PickOutcome, PickRequest, PickerCancel, PickerTypes, SourceRef,
    SourceTypes, StreamInfo,
};
use xdg_desktop_portal_skarn::media::skarn_portal::{AUTOPICK_ENV, AutoPick, MAX_STRING};
use xdg_desktop_portal_skarn::media::{Ended, Media};
use xdg_desktop_portal_skarn::screencast::INTERFACE;
use xdg_desktop_portal_skarn::screencast::restore::{self, CursorChoice, RestoreV1, RestoredSource};
use xdg_desktop_portal_skarn::screencast::session::{RestoreData, ScreenCastSession};
use zbus::Connection;
use zbus::zvariant::{OwnedObjectPath, OwnedValue, Value};

const SESSION: &str = "/org/freedesktop/portal/desktop/session/1_42/s1";
const OTHER_SESSION: &str = "/org/freedesktop/portal/desktop/session/1_42/s2";
const APP: &str = "org.example.Recorder";

/// What Skarn offers at this stage: monitors and windows, the cursor hidden or embedded.
fn skarn_capabilities() -> Capabilities {
    Capabilities {
        source_types: SourceTypes::MONITOR | SourceTypes::WINDOW,
        cursor_modes: CursorModes::HIDDEN | CursorModes::EMBEDDED,
        ..Capabilities::default()
    }
}

/// The D-Bus side with the fake media thread, serving.
async fn screencast_portal(bus: &PrivateBus) -> TestPortal {
    screencast_portal_with(bus, skarn_capabilities()).await
}

/// The D-Bus side with the fake media thread, serving what `capabilities` offer.
async fn screencast_portal_with(bus: &PrivateBus, capabilities: Capabilities) -> TestPortal {
    let config = dbus::Config {
        capabilities,
        ..config(None)
    };
    let mut portal = TestPortal::new(bus, config).await;
    portal.start().await;
    portal
}

/// Skarn with its picker and all-outputs sources.
fn picker_capabilities() -> Capabilities {
    Capabilities {
        picker: true,
        all_outputs_source: true,
        ..skarn_capabilities()
    }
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

type Reply = (u32, Results);

/// The options of a call.
fn options(entries: Vec<(&'static str, Value<'static>)>) -> HashMap<&'static str, Value<'static>> {
    entries.into_iter().collect()
}

async fn create_session(client: &Connection, session: &str) -> zbus::Result<Reply> {
    create_session_of(client, session, APP).await
}

/// CreateSession for application `app_id` ("" for a host application).
async fn create_session_of(client: &Connection, session: &str, app_id: &str) -> zbus::Result<Reply> {
    let body = (handle(), path(session), app_id, options(Vec::new()));
    call(client, PORTAL_PATH, INTERFACE, "CreateSession", &body).await
}

async fn select_sources(
    client: &Connection,
    session: &str,
    options: HashMap<&'static str, Value<'static>>,
) -> zbus::Result<Reply> {
    let body = (handle(), path(session), APP, options);
    call(client, PORTAL_PATH, INTERFACE, "SelectSources", &body).await
}

/// Calls Start on a task of its own; returns its request handle and the task.
fn start(client: &Connection, session: &str) -> (OwnedObjectPath, tokio::task::JoinHandle<zbus::Result<Reply>>) {
    start_above(client, session, "x11:2a")
}

/// [`start`] with `parent_window` as the application's window.
fn start_above(
    client: &Connection,
    session: &str,
    parent_window: &str,
) -> (OwnedObjectPath, tokio::task::JoinHandle<zbus::Result<Reply>>) {
    start_at(client, handle(), session, APP, parent_window)
}

/// [`start`] of application `app_id`.
fn start_of(
    client: &Connection,
    session: &str,
    app_id: &str,
) -> (OwnedObjectPath, tokio::task::JoinHandle<zbus::Result<Reply>>) {
    start_at(client, handle(), session, app_id, "x11:2a")
}

/// [`start`] with the request handle `handle`, of application `app_id`, with `parent_window` as
/// its window.
fn start_at(
    client: &Connection,
    handle: OwnedObjectPath,
    session: &str,
    app_id: &str,
    parent_window: &str,
) -> (OwnedObjectPath, tokio::task::JoinHandle<zbus::Result<Reply>>) {
    let body = (
        handle.clone(),
        path(session),
        app_id.to_owned(),
        parent_window.to_owned(),
        options(Vec::new()),
    );
    let client = client.clone();
    let task = tokio::spawn(async move { call(&client, PORTAL_PATH, INTERFACE, "Start", &body).await });
    (handle, task)
}

/// The reply of a Start started with [`start`].
async fn answered(task: tokio::task::JoinHandle<zbus::Result<Reply>>) -> Reply {
    within("the reply of Start", task).await.unwrap().unwrap()
}

/// CreateSession and SelectSources with `options` on `session`, both answered 0.
async fn selected(client: &Connection, session: &str, entries: Vec<(&'static str, Value<'static>)>) {
    selected_of(client, session, APP, entries).await;
}

/// [`selected`] for application `app_id`.
async fn selected_of(client: &Connection, session: &str, app_id: &str, entries: Vec<(&'static str, Value<'static>)>) {
    let (response, results) = create_session_of(client, session, app_id).await.unwrap();
    assert_eq!(response, 0);
    let id = session.rsplit('/').next().unwrap();
    assert_eq!(<&str>::try_from(&results["session_id"]), Ok(id));
    assert_eq!(
        select_sources(client, session, options(entries)).await.unwrap(),
        (0, Results::new())
    );
}

/// The Pick the D-Bus side sent next.
async fn picked(media: &mut FakeMedia) -> (OpId, PickRequest, oneshot::Sender<PickOutcome>) {
    match media.command().await {
        MediaCommand::Pick { id, req, reply } => (id, req, reply),
        command => panic!("expected Pick, got {command:?}"),
    }
}

type StartReply = oneshot::Sender<Result<Vec<StreamInfo>, CastError>>;

/// The StartCasts the D-Bus side sent next.
async fn casts_started(media: &mut FakeMedia) -> (String, Vec<CastRequest>, CursorMode, StartReply) {
    match media.command().await {
        MediaCommand::StartCasts {
            session,
            casts,
            cursor,
            reply,
        } => (session.to_string(), casts, cursor, reply),
        command => panic!("expected StartCasts, got {command:?}"),
    }
}

/// The user shared `outputs`, with the Show cursor switch `cursor_visible`.
fn shared(outputs: &[&str], cursor_visible: bool) -> PickOutcome {
    PickOutcome::Selected {
        sources: outputs
            .iter()
            .map(|name| (SourceRef::Output { name: (*name).into() }, None))
            .collect(),
        cursor_visible,
        remember: false,
    }
}

/// The started stream of output `name` as cast `cast`, node `node`.
fn stream(cast: u64, node: u32, name: &str, x: i32, stream_id: &str) -> StreamInfo {
    StreamInfo {
        cast,
        node_id: node,
        serial: Some(u64::from(node) + 1000),
        source_type: SourceTypes::MONITOR,
        position: Some((x, 0)),
        size: (1920, 1080),
        mapping_id: name.into(),
        stream_id: stream_id.into(),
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

fn property(properties: &Properties, key: &str) -> Value<'static> {
    Value::from(properties[key].try_clone().unwrap())
}

/// Calls `method` without arguments on the object at `path`.
async fn call_on(client: &Connection, path: &str, interface: &str, method: &str) -> zbus::Result<()> {
    call(client, path, interface, method, &()).await
}

/// Waits until the Session object at `path` is gone.
async fn session_gone(client: &Connection, path: &str) {
    let deadline = Instant::now() + PATIENCE;
    loop {
        let version: zbus::Result<OwnedValue> = call(
            client,
            path,
            "org.freedesktop.DBus.Properties",
            "Get",
            &(session::INTERFACE, "version"),
        )
        .await;
        if version.is_err() {
            return;
        }
        assert!(Instant::now() < deadline, "the session object at {path} stayed");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// Waits until `done` holds, without blocking the runtime that sends the test's calls.
async fn until(what: &str, done: impl Fn() -> bool) {
    let deadline = Instant::now() + PATIENCE;
    while !done() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/*
 * The D-Bus side
 */

/// The interface is served with the properties the frontend copies: the source types and
/// cursor modes Skarn offers, and version 6, whose absence would leave a frontend at 0.
#[tokio::test]
async fn the_interface_has_its_properties() {
    let bus = PrivateBus::start();
    let client = bus.connect().await;
    let _portal = screencast_portal(&bus).await;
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
    assert_eq!(value("AvailableSourceTypes"), 3);
    assert_eq!(value("AvailableCursorModes"), 3);
    assert_eq!(value("version"), 6);
    assert_eq!(properties.len(), 3, "{properties:?}");
}

/// A monitor shared: Start asks the user for one monitor, with the cursor switch as the
/// application asked, starts its stream with the cursor the user chose, and answers with the
/// stream's node and properties. The application asked for the choice to be remembered: the
/// Remember switch starts on, and the user turned it off, which is persist mode 0 without restore
/// data. Closing the session stops the stream, without Closed.
#[tokio::test]
async fn a_monitor_is_shared() {
    let bus = PrivateBus::start();
    let client = bus.connect().await;
    let mut portal = screencast_portal(&bus).await;
    let mut signals = closed_signals(&client).await;
    selected(
        &client,
        SESSION,
        vec![
            ("types", Value::from(3u32)),
            ("multiple", Value::from(true)),
            ("cursor_mode", Value::from(2u32)),
            ("persist_mode", Value::from(2u32)),
        ],
    )
    .await;

    let (_handle, task) = start(&client, SESSION);
    let (_id, req, reply) = picked(&mut portal.media).await;
    assert_eq!(
        req,
        PickRequest {
            app_id: APP.into(),
            app_name: String::new(),
            parent_window: "x11:2a".into(),
            // Monitors and windows, several of them, without all outputs: Skarn's all-outputs
            // sources are not known to work. Remember starts on.
            types: PickerTypes::MONITOR | PickerTypes::WINDOW,
            multiple: true,
            persist_mode: PersistMode::Persistent,
            cursor_default_visible: true,
            remember_default: true,
            preselect: Vec::new(),
        }
    );
    reply.send(shared(&["HDMI-A-1"], true)).unwrap();
    let (session, casts, cursor, reply) = casts_started(&mut portal.media).await;
    assert_eq!(session, SESSION);
    assert_eq!(
        casts,
        [CastRequest {
            source: SourceRef::Output {
                name: "HDMI-A-1".into()
            },
            stream_id: "0".into(),
            logical_size: None,
        }]
    );
    assert_eq!(cursor, CursorMode::Embedded);
    reply.send(Ok(vec![stream(7, 42, "HDMI-A-1", 1920, "0")])).unwrap();

    let (response, results) = answered(task).await;
    assert_eq!(response, 0);
    assert_eq!(u32::try_from(&results["persist_mode"]), Ok(0));
    assert!(!results.contains_key("restore_data"));
    let [(node, properties)] = &streams(&results)[..] else {
        panic!("one stream expected: {results:?}");
    };
    assert_eq!(*node, 42);
    assert_eq!(property(properties, "source_type"), Value::from(1u32));
    assert_eq!(property(properties, "position"), Value::from((1920, 0)));
    assert_eq!(property(properties, "size"), Value::from((1920, 1080)));
    assert_eq!(property(properties, "id"), Value::from("0"));
    assert_eq!(property(properties, "mapping_id"), Value::from("HDMI-A-1"));
    assert_eq!(property(properties, "pipewire-serial"), Value::from(1042u64));
    let started = portal
        .core
        .sessions()
        .with::<ScreenCastSession, _>(SESSION, |session| session.is_started());
    assert_eq!(started, Some(true));

    call_on(&client, SESSION, session::INTERFACE, "Close").await.unwrap();
    match portal.media.command().await {
        MediaCommand::StopCasts { session } => assert_eq!(&*session, SESSION),
        command => panic!("expected StopCasts, got {command:?}"),
    }
    session_gone(&client, SESSION).await;
    no_closed(&mut signals).await;
}

/// With Skarn's cursor sessions the Metadata cursor mode is offered (AvailableCursorModes 7): an
/// application that asks for it gets it when the user leaves the picker's switch on, and no
/// pointer when the user turns it off.
#[tokio::test]
async fn the_metadata_cursor_mode_follows_the_switch() {
    let bus = PrivateBus::start();
    let client = bus.connect().await;
    let capabilities = Capabilities {
        cursor_modes: CursorModes::all(),
        cursor_sessions: true,
        ..skarn_capabilities()
    };
    let mut portal = screencast_portal_with(&bus, capabilities).await;
    let modes: OwnedValue = call(
        &client,
        PORTAL_PATH,
        "org.freedesktop.DBus.Properties",
        "Get",
        &(INTERFACE, "AvailableCursorModes"),
    )
    .await
    .unwrap();
    assert_eq!(u32::try_from(&modes), Ok(7));

    for (session, visible, expected) in [
        (SESSION, true, CursorMode::Metadata),
        (OTHER_SESSION, false, CursorMode::Hidden),
    ] {
        selected(&client, session, vec![("cursor_mode", Value::from(4u32))]).await;
        let (_handle, task) = start(&client, session);
        let (_id, req, reply) = picked(&mut portal.media).await;
        assert!(req.cursor_default_visible, "the switch starts on");
        reply.send(shared(&["DP-1"], visible)).unwrap();
        let (_, _, cursor, reply) = casts_started(&mut portal.media).await;
        assert_eq!(cursor, expected);
        reply.send(Ok(vec![stream(1, 42, "DP-1", 0, "0")])).unwrap();
        assert_eq!(answered(task).await.0, 0);
    }
}

/// SelectSources reads its options leniently: types the compositor does not offer are dropped,
/// a cursor mode it does not advertise hides the cursor, and restore data is kept for Start.
#[tokio::test]
async fn select_sources_reads_its_options() {
    let bus = PrivateBus::start();
    let client = bus.connect().await;
    let mut portal = screencast_portal(&bus).await;
    let restore = Value::from((
        "skarn",
        1u32,
        Value::from(HashMap::from([("issued", Value::from(7u64))])),
    ));
    selected(
        &client,
        SESSION,
        vec![
            // VIRTUAL and a bit nobody knows.
            ("types", Value::from(2u32 | 4 | 64)),
            // Metadata is not advertised.
            ("cursor_mode", Value::from(4u32)),
            ("persist_mode", Value::from(1u32)),
            ("restore_data", restore),
            ("multiple", Value::from("yes")),
        ],
    )
    .await;
    let selection = portal.core.sessions().with::<ScreenCastSession, _>(SESSION, |session| {
        let opts = session.selection().unwrap();
        let restore = opts.restore_data.as_ref().unwrap();
        (
            opts.types,
            opts.multiple,
            opts.cursor_mode,
            opts.persist_mode,
            restore.vendor.clone(),
            restore.version,
        )
    });
    assert_eq!(
        selection,
        Some((
            SourceTypes::WINDOW,
            false,
            CursorMode::Hidden,
            PersistMode::Transient,
            "skarn".to_owned(),
            1
        ))
    );

    // Windows only, one of them, the cursor hidden.
    let (_handle, task) = start(&client, SESSION);
    let (_id, req, reply) = picked(&mut portal.media).await;
    assert_eq!((req.types, req.multiple), (PickerTypes::WINDOW, false));
    assert!(!req.cursor_default_visible);
    reply.send(PickOutcome::Unavailable).unwrap();
    assert_eq!(answered(task).await, (2, Results::new()));
}

/// The picker offers what SelectSources allowed (D21): monitors bring all outputs ("All
/// monitors") along when Skarn's all-outputs sources work, windows come alone; several sources
/// when the application asked for several.
#[tokio::test]
async fn the_picker_offers_what_the_application_may_share() {
    let bus = PrivateBus::start();
    let client = bus.connect().await;
    let mut portal = screencast_portal_with(&bus, picker_capabilities()).await;
    let everything = PickerTypes::MONITOR | PickerTypes::ALL_OUTPUTS | PickerTypes::WINDOW;
    for (index, (types, multiple, offered)) in [
        (1u32, false, PickerTypes::MONITOR | PickerTypes::ALL_OUTPUTS),
        (2, true, PickerTypes::WINDOW),
        (3, true, everything),
        // VIRTUAL is dropped, the rest stays.
        (3 | 4, false, everything),
    ]
    .into_iter()
    .enumerate()
    {
        let session = format!("/org/freedesktop/portal/desktop/session/1_42/types{index}");
        selected(
            &client,
            &session,
            vec![("types", Value::from(types)), ("multiple", Value::from(multiple))],
        )
        .await;
        let (_handle, task) = start(&client, &session);
        let (_id, req, reply) = picked(&mut portal.media).await;
        assert_eq!((req.types, req.multiple), (offered, multiple), "types {types}");
        reply
            .send(PickOutcome::Cancelled {
                reason: PickerCancel::Dismissed,
            })
            .unwrap();
        assert_eq!(answered(task).await, (1, Results::new()));
    }
}

/// Several sources become several streams, numbered in the order the user chose them: a window
/// with the size the picker saw, and all monitors. The picker's switch decides on the cursor:
/// the application asked for it embedded, the user turned it off. The results carry each stream
/// as the media thread started it.
#[tokio::test]
async fn several_sources_become_several_streams() {
    let bus = PrivateBus::start();
    let client = bus.connect().await;
    let mut portal = screencast_portal_with(&bus, picker_capabilities()).await;
    selected(
        &client,
        SESSION,
        vec![
            ("types", Value::from(3u32)),
            ("multiple", Value::from(true)),
            ("cursor_mode", Value::from(2u32)),
        ],
    )
    .await;
    let (_handle, task) = start(&client, SESSION);
    let (_id, req, reply) = picked(&mut portal.media).await;
    assert!(req.cursor_default_visible);
    let window = SourceRef::Toplevel {
        identifier: "f3a9".into(),
    };
    reply
        .send(PickOutcome::Selected {
            sources: vec![(window.clone(), Some((800, 600))), (SourceRef::AllOutputs, None)],
            cursor_visible: false,
            remember: false,
        })
        .unwrap();
    let (_session, casts, cursor, reply) = casts_started(&mut portal.media).await;
    assert_eq!(
        casts,
        [
            CastRequest {
                source: window,
                stream_id: "0".into(),
                logical_size: Some((800, 600)),
            },
            CastRequest {
                source: SourceRef::AllOutputs,
                stream_id: "1".into(),
                logical_size: None,
            },
        ]
    );
    assert_eq!(cursor, CursorMode::Hidden, "the user turned the switch off");
    let window_stream = StreamInfo {
        cast: 1,
        node_id: 40,
        serial: Some(1040),
        source_type: SourceTypes::WINDOW,
        position: None,
        size: (800, 600),
        mapping_id: "window:f3a9".into(),
        stream_id: "0".into(),
        persisted: PersistedSource::Window {
            app_id: "org.gnome.Nautilus".into(),
            title: "Home".into(),
            identifier: "f3a9".into(),
        },
    };
    let all_outputs_stream = StreamInfo {
        cast: 2,
        node_id: 41,
        serial: Some(1041),
        source_type: SourceTypes::MONITOR,
        position: Some((-1920, 0)),
        size: (3840, 1080),
        mapping_id: "skarn-workspace".into(),
        stream_id: "1".into(),
        persisted: PersistedSource::AllOutputs,
    };
    reply.send(Ok(vec![window_stream, all_outputs_stream])).unwrap();

    let (response, results) = answered(task).await;
    assert_eq!(response, 0);
    let [(window_node, window), (all_outputs_node, all_outputs)] = &streams(&results)[..] else {
        panic!("two streams expected: {results:?}");
    };
    assert_eq!((*window_node, *all_outputs_node), (40, 41));
    assert_eq!(property(window, "id"), Value::from("0"));
    assert_eq!(property(window, "source_type"), Value::from(2u32));
    assert!(!window.contains_key("position"), "only monitors have a position");
    assert_eq!(property(window, "size"), Value::from((800, 600)));
    assert_eq!(property(window, "mapping_id"), Value::from("window:f3a9"));
    assert_eq!(property(all_outputs, "id"), Value::from("1"));
    assert_eq!(property(all_outputs, "source_type"), Value::from(1u32));
    assert_eq!(property(all_outputs, "position"), Value::from((-1920, 0)));
    assert_eq!(property(all_outputs, "size"), Value::from((3840, 1080)));
    assert_eq!(property(all_outputs, "mapping_id"), Value::from("skarn-workspace"));
}

/// Only what the picker offered is shared: of a single selection the first source, and nothing
/// of a type the application did not allow; with nothing left, Start fails with 2 and starts
/// nothing.
#[tokio::test]
async fn only_what_the_picker_offered_is_shared() {
    let bus = PrivateBus::start();
    let client = bus.connect().await;
    let mut portal = screencast_portal_with(&bus, picker_capabilities()).await;
    selected(&client, SESSION, Vec::new()).await;
    let (_handle, task) = start(&client, SESSION);
    let (_id, _req, reply) = picked(&mut portal.media).await;
    reply.send(shared(&["DP-1", "HDMI-A-1"], false)).unwrap();
    let (_session, casts, _cursor, reply) = casts_started(&mut portal.media).await;
    let sources: Vec<&SourceRef> = casts.iter().map(|cast| &cast.source).collect();
    assert_eq!(sources, [&SourceRef::Output { name: "DP-1".into() }]);
    reply.send(Ok(vec![stream(1, 40, "DP-1", 0, "0")])).unwrap();
    assert_eq!(answered(task).await.0, 0);

    // Monitors only: a window is not the application's to get.
    selected(&client, OTHER_SESSION, Vec::new()).await;
    let (_handle, task) = start(&client, OTHER_SESSION);
    let (_id, _req, reply) = picked(&mut portal.media).await;
    let window = SourceRef::Toplevel {
        identifier: "f3a9".into(),
    };
    reply
        .send(PickOutcome::Selected {
            sources: vec![(window, Some((800, 600)))],
            cursor_visible: false,
            remember: false,
        })
        .unwrap();
    assert_eq!(answered(task).await, (2, Results::new()));
    assert!(portal.media.try_command().is_none(), "no stream was started");
}

/// The picker's answer decides the response (D32): the user cancelled is 1; the requesting
/// window gone, no picker, and no answer at all are 2. A Start that failed leaves the session to
/// be closed: a second one fails too.
#[tokio::test]
async fn the_pickers_answer_decides_the_response() {
    let bus = PrivateBus::start();
    let client = bus.connect().await;
    let mut portal = screencast_portal(&bus).await;
    let answers = [
        (
            Some(PickOutcome::Cancelled {
                reason: PickerCancel::Dismissed,
            }),
            1,
        ),
        (
            Some(PickOutcome::Cancelled {
                reason: PickerCancel::ParentClosed,
            }),
            2,
        ),
        (Some(PickOutcome::Unavailable), 2),
        // The media thread went away.
        (None, 2),
    ];
    for (index, (answer, response)) in answers.into_iter().enumerate() {
        let session = format!("/org/freedesktop/portal/desktop/session/1_42/answer{index}");
        selected(&client, &session, Vec::new()).await;
        let (_handle, task) = start(&client, &session);
        let (_id, req, reply) = picked(&mut portal.media).await;
        assert!(!req.cursor_default_visible, "the cursor is hidden by default");
        match answer {
            Some(answer) => reply.send(answer).unwrap(),
            None => drop(reply),
        }
        assert_eq!(answered(task).await, (response, Results::new()), "answer {index}");
        let (_handle, again) = start(&client, &session);
        assert_eq!(answered(again).await, (2, Results::new()));
    }
    assert!(portal.media.try_command().is_none(), "no stream was started");
}

/// An application that asks again right after the user dismissed its picker is not asked for a
/// while: its Starts are cancelled (1) without a picker, so that one that asks after every
/// dismissal cannot keep the system-modal picker up. Other applications are asked, host
/// applications told apart by their connections. After the cooldown the picker comes back, and a
/// dismissal that follows soon holds back twice as long; sharing something forgets them.
#[tokio::test]
async fn an_application_is_not_asked_again_right_after_a_dismissal() {
    let bus = PrivateBus::start();
    let client = bus.connect().await;
    let cooldown = Duration::from_secs(1);
    let margin = Duration::from_millis(100);
    let config = dbus::Config {
        capabilities: skarn_capabilities(),
        dismissal_cooldown: cooldown,
        ..config(None)
    };
    let mut portal = TestPortal::new(&bus, config).await;
    portal.start().await;
    let session_of = |sender: &str, name: &str| format!("/org/freedesktop/portal/desktop/session/{sender}/{name}");
    let session = |name: &str| session_of("1_42", name);
    let dismissed = || PickOutcome::Cancelled {
        reason: PickerCancel::Dismissed,
    };
    let after = |instant: Instant| tokio::time::sleep_until(tokio::time::Instant::from_std(instant));

    // Dismissed, then asked for again at once: nobody is asked.
    selected(&client, &session("d1"), Vec::new()).await;
    let (_handle, task) = start(&client, &session("d1"));
    let (_id, _req, reply) = picked(&mut portal.media).await;
    reply.send(dismissed()).unwrap();
    assert_eq!(answered(task).await, (1, Results::new()));
    let first = Instant::now();
    selected(&client, &session("d2"), Vec::new()).await;
    let (_handle, task) = start(&client, &session("d2"));
    assert_eq!(answered(task).await, (1, Results::new()));
    assert!(portal.media.try_command().is_none(), "no picker");
    // A restore that needs no picker is not held back.
    selected(&client, &session("r1"), restoring(&remembered(APP), true)).await;
    let (_handle, task) = start(&client, &session("r1"));
    let (_sources, _types, reply) = resolving(&mut portal.media).await;
    let window = SourceRef::Toplevel {
        identifier: "f3a9".into(),
    };
    reply
        .send(vec![Some(SourceRef::Output { name: "DP-1".into() }), Some(window)])
        .unwrap();
    let (_session, _casts, _cursor, reply) = casts_started(&mut portal.media).await;
    reply.send(Ok(vec![stream(1, 42, "DP-1", 0, "3")])).unwrap();
    assert_eq!(answered(task).await.0, 0);

    // Another application is asked, and host applications count by their connections.
    for (session, app_id) in [
        (session("o1"), "org.example.Other"),
        (session_of("1_43", "h1"), ""),
        (session_of("1_44", "h2"), ""),
    ] {
        selected_of(&client, &session, app_id, Vec::new()).await;
        let (_handle, task) = start_of(&client, &session, app_id);
        let (_id, req, reply) = picked(&mut portal.media).await;
        assert_eq!(req.app_id, app_id);
        reply.send(dismissed()).unwrap();
        assert_eq!(answered(task).await, (1, Results::new()), "{session}");
    }
    let host = session_of("1_43", "h3");
    selected_of(&client, &host, "", Vec::new()).await;
    let (_handle, task) = start_of(&client, &host, "");
    assert_eq!(answered(task).await, (1, Results::new()));
    assert!(
        portal.media.try_command().is_none(),
        "no picker for the host application"
    );

    // The cooldown over, the picker comes back; dismissed again, it holds back twice as long.
    after(first + cooldown).await;
    selected(&client, &session("d3"), Vec::new()).await;
    let (_handle, task) = start(&client, &session("d3"));
    let (_id, _req, reply) = picked(&mut portal.media).await;
    reply.send(dismissed()).unwrap();
    assert_eq!(answered(task).await, (1, Results::new()));
    let second = Instant::now();
    after(second + cooldown + margin).await;
    selected(&client, &session("d4"), Vec::new()).await;
    let (_handle, task) = start(&client, &session("d4"));
    assert_eq!(answered(task).await, (1, Results::new()), "twice the cooldown");
    assert!(portal.media.try_command().is_none(), "no picker");

    // Over too: the user shares, which forgets the dismissals.
    after(second + 2 * cooldown).await;
    selected(&client, &session("s1"), Vec::new()).await;
    let (_handle, task) = start(&client, &session("s1"));
    let (_id, _req, reply) = picked(&mut portal.media).await;
    reply.send(shared(&["DP-1"], false)).unwrap();
    let (_session, _casts, _cursor, reply) = casts_started(&mut portal.media).await;
    reply.send(Ok(vec![stream(1, 42, "DP-1", 0, "0")])).unwrap();
    assert_eq!(answered(task).await.0, 0);
    // The next dismissal holds back for the first cooldown only.
    selected(&client, &session("d5"), Vec::new()).await;
    let (_handle, task) = start(&client, &session("d5"));
    let (_id, _req, reply) = picked(&mut portal.media).await;
    reply.send(dismissed()).unwrap();
    assert_eq!(answered(task).await, (1, Results::new()));
    after(Instant::now() + cooldown + margin).await;
    selected(&client, &session("d6"), Vec::new()).await;
    let (_handle, task) = start(&client, &session("d6"));
    let (_id, _req, reply) = picked(&mut portal.media).await;
    reply.send(dismissed()).unwrap();
    assert_eq!(answered(task).await, (1, Results::new()));
}

/// Streams that cannot start fail the Start with 2.
#[tokio::test]
async fn streams_that_cannot_start_are_response_2() {
    let bus = PrivateBus::start();
    let client = bus.connect().await;
    let mut portal = screencast_portal(&bus).await;
    for (index, answer) in [
        Some(Err(CastError::SourceGone)),
        Some(Err(CastError::NoPipeWire("no daemon".into()))),
        Some(Err(CastError::Timeout("node"))),
        None,
    ]
    .into_iter()
    .enumerate()
    {
        let session = format!("/org/freedesktop/portal/desktop/session/1_42/cast{index}");
        selected(&client, &session, Vec::new()).await;
        let (_handle, task) = start(&client, &session);
        let (_id, _req, reply) = picked(&mut portal.media).await;
        reply.send(shared(&["DP-1"], false)).unwrap();
        let (_session, _casts, cursor, reply) = casts_started(&mut portal.media).await;
        assert_eq!(cursor, CursorMode::Hidden, "the user left the switch off");
        match answer {
            Some(answer) => reply.send(answer).unwrap(),
            // StopCasts drops the reply of a Start still waiting.
            None => drop(reply),
        }
        assert_eq!(answered(task).await, (2, Results::new()), "answer {index}");
    }
}

/// Methods out of their order, or on a session that is not ScreenCast's, fail with 2 and ask
/// the media thread nothing.
#[tokio::test]
async fn methods_out_of_order_fail_with_2() {
    let bus = PrivateBus::start();
    let client = bus.connect().await;
    let mut portal = screencast_portal(&bus).await;
    let failed = (2, Results::new());

    assert_eq!(
        select_sources(&client, SESSION, options(Vec::new())).await.unwrap(),
        failed
    );
    let (_handle, task) = start(&client, SESSION);
    assert_eq!(answered(task).await, failed);

    assert_eq!(create_session(&client, SESSION).await.unwrap().0, 0);
    let (_handle, task) = start(&client, SESSION);
    assert_eq!(answered(task).await, failed, "Start before SelectSources");
    assert_eq!(
        select_sources(&client, SESSION, options(Vec::new())).await.unwrap().0,
        0
    );
    assert_eq!(
        select_sources(&client, SESSION, options(Vec::new())).await.unwrap(),
        failed,
        "SelectSources twice"
    );
    // A session at a taken handle is a malformed call.
    let err = create_session(&client, SESSION).await.unwrap_err();
    assert_eq!(error_name(&err), "org.freedesktop.DBus.Error.InvalidArgs");
    assert!(portal.media.try_command().is_none());

    // The session is fine all the same.
    let (_handle, task) = start(&client, SESSION);
    let (_id, _req, reply) = picked(&mut portal.media).await;
    reply.send(PickOutcome::Unavailable).unwrap();
    assert_eq!(answered(task).await, failed);
}

/// `Request.Close` while the picker is up: Start answers 1, the picker is closed, and the
/// request object goes.
#[tokio::test]
async fn closing_the_request_closes_the_picker() {
    let bus = PrivateBus::start();
    let client = bus.connect().await;
    let mut portal = screencast_portal(&bus).await;
    selected(&client, SESSION, Vec::new()).await;
    let (handle, task) = start(&client, SESSION);
    let (id, _req, reply) = picked(&mut portal.media).await;

    call_on(&client, handle.as_str(), request::INTERFACE, "Close")
        .await
        .unwrap();
    assert_eq!(answered(task).await, (1, Results::new()));
    match portal.media.command().await {
        MediaCommand::CancelPick { id: cancelled } => assert_eq!(cancelled, id),
        command => panic!("expected CancelPick, got {command:?}"),
    }
    assert!(reply.is_closed(), "nobody waits for the answer");
    let err = call_on(&client, handle.as_str(), request::INTERFACE, "Close")
        .await
        .unwrap_err();
    assert_eq!(error_name(&err), "org.freedesktop.DBus.Error.UnknownObject");
    // The session stays until the frontend closes it, and cannot start again.
    let (_handle, again) = start(&client, SESSION);
    assert_eq!(answered(again).await, (2, Results::new()));
}

/// `Request.Close` while the streams start: Start answers 1 and the streams are stopped.
#[tokio::test]
async fn closing_the_request_stops_the_starting_streams() {
    let bus = PrivateBus::start();
    let client = bus.connect().await;
    let mut portal = screencast_portal(&bus).await;
    selected(&client, SESSION, Vec::new()).await;
    let (handle, task) = start(&client, SESSION);
    let (_id, _req, reply) = picked(&mut portal.media).await;
    reply.send(shared(&["DP-1"], true)).unwrap();
    let (_session, _casts, _cursor, reply) = casts_started(&mut portal.media).await;

    call_on(&client, handle.as_str(), request::INTERFACE, "Close")
        .await
        .unwrap();
    assert_eq!(answered(task).await, (1, Results::new()));
    match portal.media.command().await {
        MediaCommand::StopCasts { session } => assert_eq!(&*session, SESSION),
        command => panic!("expected StopCasts, got {command:?}"),
    }
    assert!(reply.is_closed());
}

/// `Session.Close` while Start waits for the picker: the Start ends with 1, the picker is
/// closed and the session's streams are stopped; the frontend asked, so no Closed.
#[tokio::test]
async fn closing_the_session_during_start() {
    let bus = PrivateBus::start();
    let client = bus.connect().await;
    let mut portal = screencast_portal(&bus).await;
    let mut signals = closed_signals(&client).await;
    selected(&client, SESSION, Vec::new()).await;
    let (_handle, task) = start(&client, SESSION);
    let (id, _req, _reply) = picked(&mut portal.media).await;

    call_on(&client, SESSION, session::INTERFACE, "Close").await.unwrap();
    assert_eq!(answered(task).await, (1, Results::new()));
    let mut stopped = false;
    let mut cancelled = false;
    for _ in 0..2 {
        match portal.media.command().await {
            MediaCommand::StopCasts { session } if &*session == SESSION => stopped = true,
            MediaCommand::CancelPick { id: closed } if closed == id => cancelled = true,
            command => panic!("unexpected {command:?}"),
        }
    }
    assert!(stopped && cancelled);
    session_gone(&client, SESSION).await;
    assert!(portal.core.sessions().is_empty());
    no_closed(&mut signals).await;
}

/// A session streams while one of its streams lives: the end of the last one closes it with
/// Closed.
#[tokio::test]
async fn the_session_closes_with_its_last_stream() {
    let bus = PrivateBus::start();
    let client = bus.connect().await;
    let mut portal = screencast_portal(&bus).await;
    let mut signals = closed_signals(&client).await;
    selected(&client, SESSION, vec![("multiple", Value::from(true))]).await;
    let (_handle, task) = start(&client, SESSION);
    let (_id, _req, reply) = picked(&mut portal.media).await;
    reply.send(shared(&["DP-1", "HDMI-A-1"], false)).unwrap();
    let (_session, casts, _cursor, reply) = casts_started(&mut portal.media).await;
    let ids: Vec<&str> = casts.iter().map(|cast| cast.stream_id.as_str()).collect();
    assert_eq!(ids, ["0", "1"]);
    reply
        .send(Ok(vec![
            stream(1, 40, "DP-1", 0, "0"),
            stream(2, 41, "HDMI-A-1", 1920, "1"),
        ]))
        .unwrap();
    let (response, results) = answered(task).await;
    assert_eq!(response, 0);
    assert_eq!(streams(&results).len(), 2);
    assert!(!results.contains_key("persist_mode"), "the application did not ask");

    let ended = |cast| MediaEvent::CastEnded {
        session: SESSION.into(),
        cast,
        reason: EndReason::SourceGone,
    };
    portal.media.emit(ended(1));
    // A stream of another session, or one that is not the session's, changes nothing.
    portal.media.emit(MediaEvent::CastEnded {
        session: OTHER_SESSION.into(),
        cast: 2,
        reason: EndReason::PipeWireGone,
    });
    portal.media.emit(ended(9));
    no_closed(&mut signals).await;
    assert!(portal.core.sessions().contains(SESSION));

    portal.media.emit(ended(2));
    assert_eq!(next_closed(&mut signals).await, SESSION);
    session_gone(&client, SESSION).await;
    match portal.media.command().await {
        MediaCommand::StopCasts { session } => assert_eq!(&*session, SESSION),
        command => panic!("expected StopCasts, got {command:?}"),
    }
}

/// The media thread answers Start before it reports the end of a stream, but the event may
/// arrive first: a stream that ended then is not reported, and with none left the Start fails.
#[tokio::test]
async fn a_stream_that_ends_before_start_answered() {
    let bus = PrivateBus::start();
    let client = bus.connect().await;
    let mut portal = screencast_portal(&bus).await;
    let mut signals = closed_signals(&client).await;
    for (session, casts, response) in [(SESSION, 1, 2), (OTHER_SESSION, 2, 0)] {
        selected(&client, session, vec![("multiple", Value::from(true))]).await;
        let (_handle, task) = start(&client, session);
        let (_id, _req, reply) = picked(&mut portal.media).await;
        reply.send(shared(&["DP-1", "HDMI-A-1"][..casts], false)).unwrap();
        let (_session, _casts, _cursor, reply) = casts_started(&mut portal.media).await;
        portal.media.emit(MediaEvent::CastEnded {
            session: session.into(),
            cast: 1,
            reason: EndReason::SourceGone,
        });
        // The event is handled before the answer arrives.
        tokio::time::sleep(Duration::from_millis(100)).await;
        let infos = [stream(1, 40, "DP-1", 0, "0"), stream(2, 41, "HDMI-A-1", 1920, "1")];
        reply.send(Ok(infos[..casts].to_vec())).unwrap();
        let (answered, results) = answered(task).await;
        assert_eq!(answered, response, "{session}");
        if response == 0 {
            let streams = streams(&results);
            assert_eq!(streams.len(), 1);
            assert_eq!(streams[0].0, 41, "only the live stream");
        }
    }
    no_closed(&mut signals).await;
}

/*
 * Restore data, on the D-Bus side
 */

/// The EDID identity of the Dell monitor of the tests: make, model, serial.
const DELL: [&str; 3] = ["DEL", "DELL U2723QE", "7XK2F83"];

/// The Dell monitor on `connector`, the only one, as restore data and started streams describe
/// it.
fn dell_on(connector: &str) -> PersistedSource {
    let [make, model, serial] = DELL.map(String::from);
    PersistedSource::Output {
        connector: connector.into(),
        make,
        model,
        serial,
        unique: true,
    }
}

/// The Nautilus window `identifier`, as restore data and started streams describe it.
fn nautilus(identifier: &str) -> PersistedSource {
    PersistedSource::Window {
        app_id: "org.gnome.Nautilus".into(),
        title: "Home".into(),
        identifier: identifier.into(),
    }
}

/// Restore data issued to `app_id` for the Dell monitor on DP-1 (stream "3") and a Nautilus
/// window (stream "5"), where monitors and windows were asked for with the cursor embedded, and
/// the user turned the Show cursor switch off.
fn remembered(app_id: &str) -> RestoreV1 {
    RestoreV1 {
        app_id: app_id.into(),
        types: SourceTypes::MONITOR | SourceTypes::WINDOW,
        cursor: CursorChoice {
            visible: false,
            asked: CursorMode::Embedded,
        },
        sources: vec![
            RestoredSource {
                id: "3".into(),
                source: dell_on("DP-1"),
            },
            RestoredSource {
                id: "5".into(),
                source: nautilus("f3a9"),
            },
        ],
        issued: 1,
    }
}

/// SelectSources for monitors and windows, several or one, the cursor embedded, to be
/// remembered, with `restore` as the restore data.
fn restoring(restore: &RestoreV1, multiple: bool) -> Vec<(&'static str, Value<'static>)> {
    vec![
        ("types", Value::from(3u32)),
        ("multiple", Value::from(multiple)),
        ("cursor_mode", Value::from(2u32)),
        ("persist_mode", Value::from(2u32)),
        ("restore_data", restore::encode(restore).unwrap()),
    ]
}

/// The restore data of Start `results`, as SelectSources gets it back.
fn restore_of(results: &Results) -> RestoreV1 {
    let data = results["restore_data"].try_clone().unwrap();
    assert_eq!(data.value_signature(), "(suv)");
    let (vendor, version, data) = <(String, u32, OwnedValue)>::try_from(data).unwrap();
    restore::decode(&RestoreData { vendor, version, data }).expect("restore data this portal reads")
}

type Found = oneshot::Sender<Vec<Option<SourceRef>>>;

/// The ResolveRestore the D-Bus side sent next.
async fn resolving(media: &mut FakeMedia) -> (Vec<PersistedSource>, SourceTypes, Found) {
    match media.command().await {
        MediaCommand::ResolveRestore { sources, types, reply } => (sources, types, reply),
        command => panic!("expected ResolveRestore, got {command:?}"),
    }
}

/// Restore data whose sources are all found again stands for the user's answer: no picker. Each
/// stream keeps its id, the cursor stays as the user turned the switch, and the results carry
/// the mode asked for with new restore data, describing the streams as they are now.
#[tokio::test]
async fn a_restore_that_finds_everything_asks_nobody() {
    let bus = PrivateBus::start();
    let client = bus.connect().await;
    let mut portal = screencast_portal_with(&bus, picker_capabilities()).await;
    let remembered = remembered(APP);
    selected(&client, SESSION, restoring(&remembered, true)).await;
    let (_handle, task) = start(&client, SESSION);
    let (sources, types, reply) = resolving(&mut portal.media).await;
    assert_eq!(sources, [dell_on("DP-1"), nautilus("f3a9")]);
    assert_eq!(types, SourceTypes::MONITOR | SourceTypes::WINDOW);
    // The monitor was moved to DP-2, and Skarn restarted since: the window has another identifier.
    let monitor = SourceRef::Output { name: "DP-2".into() };
    let window = SourceRef::Toplevel {
        identifier: "b7c1".into(),
    };
    reply.send(vec![Some(monitor.clone()), Some(window.clone())]).unwrap();

    let (_session, casts, cursor, reply) = casts_started(&mut portal.media).await;
    assert_eq!(
        casts,
        [
            CastRequest {
                source: monitor,
                stream_id: "3".into(),
                logical_size: None,
            },
            CastRequest {
                source: window,
                stream_id: "5".into(),
                logical_size: None,
            },
        ]
    );
    assert_eq!(cursor, CursorMode::Hidden, "the user had turned the switch off");
    let monitor_stream = StreamInfo {
        persisted: dell_on("DP-2"),
        ..stream(1, 40, "DP-2", 0, "3")
    };
    let window_stream = StreamInfo {
        cast: 2,
        node_id: 41,
        serial: Some(1041),
        source_type: SourceTypes::WINDOW,
        position: None,
        size: (800, 600),
        mapping_id: "window:b7c1".into(),
        stream_id: "5".into(),
        persisted: nautilus("b7c1"),
    };
    reply.send(Ok(vec![monitor_stream, window_stream])).unwrap();

    let (response, results) = answered(task).await;
    assert_eq!(response, 0);
    let ids: Vec<Value> = streams(&results)
        .iter()
        .map(|(_, properties)| property(properties, "id"))
        .collect();
    assert_eq!(ids, [Value::from("3"), Value::from("5")]);
    assert_eq!(u32::try_from(&results["persist_mode"]), Ok(2));
    let again = restore_of(&results);
    assert_eq!(
        again.sources,
        [
            RestoredSource {
                id: "3".into(),
                source: dell_on("DP-2"),
            },
            RestoredSource {
                id: "5".into(),
                source: nautilus("b7c1"),
            },
        ]
    );
    assert_eq!(
        (again.app_id.as_str(), again.types, again.cursor),
        (APP, remembered.types, remembered.cursor)
    );
    assert!(again.issued > remembered.issued, "issued anew");
    assert!(portal.media.try_command().is_none(), "no picker");
}

/// Restore data that does not do opens the picker with what was found selected: when a source is
/// gone, when one source is asked for where two are remembered, or when the application asks for
/// a source type it did not ask for then.
#[tokio::test]
async fn a_restore_that_does_not_do_preselects_what_it_found() {
    let bus = PrivateBus::start();
    let client = bus.connect().await;
    let mut portal = screencast_portal_with(&bus, picker_capabilities()).await;
    let monitor = SourceRef::Output { name: "DP-2".into() };
    let window = SourceRef::Toplevel {
        identifier: "b7c1".into(),
    };
    let mut monitors_only = remembered(APP);
    monitors_only.types = SourceTypes::MONITOR;
    monitors_only.sources.truncate(1);
    let cases = [
        (
            restoring(&remembered(APP), true),
            vec![Some(monitor.clone()), None],
            vec![monitor.clone()],
        ),
        (
            restoring(&remembered(APP), false),
            vec![Some(monitor.clone()), Some(window.clone())],
            vec![monitor.clone(), window],
        ),
        (
            restoring(&monitors_only, true),
            vec![Some(monitor.clone())],
            vec![monitor],
        ),
    ];
    for (index, (options, found, preselect)) in cases.into_iter().enumerate() {
        let session = format!("/org/freedesktop/portal/desktop/session/1_42/partly{index}");
        selected(&client, &session, options).await;
        let (_handle, task) = start(&client, &session);
        let (_sources, _types, reply) = resolving(&mut portal.media).await;
        reply.send(found).unwrap();
        let (_id, req, reply) = picked(&mut portal.media).await;
        assert_eq!(req.preselect, preselect, "case {index}");
        assert_eq!(
            (req.persist_mode, req.remember_default),
            (PersistMode::Persistent, true)
        );
        reply
            .send(PickOutcome::Cancelled {
                reason: PickerCancel::Dismissed,
            })
            .unwrap();
        assert_eq!(answered(task).await, (1, Results::new()), "case {index}");
    }
}

/// Restore data issued to another application, another portal's, or data that cannot be read,
/// is ignored: the picker opens as without it, with nothing selected.
#[tokio::test]
async fn restore_data_that_is_not_the_applications_is_ignored() {
    let bus = PrivateBus::start();
    let client = bus.connect().await;
    let mut portal = screencast_portal_with(&bus, picker_capabilities()).await;
    let gnome = Value::from((
        "GNOME",
        1u32,
        Value::from(HashMap::from([("monitor", Value::from("DP-1"))])),
    ));
    let broken = Value::from((
        restore::VENDOR,
        restore::VERSION,
        Value::from(HashMap::from([("app_id", Value::from(APP))])),
    ));
    let others = restore::encode(&remembered("org.example.Other")).unwrap();
    for (index, data) in [others, gnome, broken].into_iter().enumerate() {
        let session = format!("/org/freedesktop/portal/desktop/session/1_42/ignored{index}");
        let options = vec![("persist_mode", Value::from(2u32)), ("restore_data", data)];
        selected(&client, &session, options).await;
        let (_handle, task) = start(&client, &session);
        // The picker at once: nothing to look for.
        let (_id, req, reply) = picked(&mut portal.media).await;
        assert!(req.preselect.is_empty(), "case {index}");
        reply
            .send(PickOutcome::Cancelled {
                reason: PickerCancel::Dismissed,
            })
            .unwrap();
        assert_eq!(answered(task).await, (1, Results::new()), "case {index}");
    }
}

/// The picker's Remember switch decides (D27): left on, the results carry the mode the
/// application asked for and restore data of the streams, with the Show cursor switch as the
/// user left it; turned off, persist mode 0, said explicitly, and no restore data. An
/// application that did not ask hears nothing of it.
#[tokio::test]
async fn the_remember_switch_decides_on_restore_data() {
    let bus = PrivateBus::start();
    let client = bus.connect().await;
    let mut portal = screencast_portal_with(&bus, picker_capabilities()).await;
    for (index, (persist_mode, remember, answered_mode)) in [
        (1u32, true, Some(1)),
        (2, true, Some(2)),
        (2, false, Some(0)),
        (0, true, None),
    ]
    .into_iter()
    .enumerate()
    {
        let session = format!("/org/freedesktop/portal/desktop/session/1_42/remember{index}");
        let options = vec![
            ("cursor_mode", Value::from(1u32)),
            ("persist_mode", Value::from(persist_mode)),
        ];
        selected(&client, &session, options).await;
        let (_handle, task) = start(&client, &session);
        let (_id, req, reply) = picked(&mut portal.media).await;
        assert_eq!(
            (req.persist_mode, req.remember_default),
            (PersistMode::from_dbus(persist_mode), true)
        );
        // The application asked for the cursor hidden; the user turned the switch on.
        reply
            .send(PickOutcome::Selected {
                sources: vec![(SourceRef::Output { name: "DP-1".into() }, None)],
                cursor_visible: true,
                remember,
            })
            .unwrap();
        let (_session, _casts, cursor, reply) = casts_started(&mut portal.media).await;
        assert_eq!(cursor, CursorMode::Embedded);
        let started = StreamInfo {
            persisted: dell_on("DP-1"),
            ..stream(1, 40, "DP-1", 0, "0")
        };
        reply.send(Ok(vec![started])).unwrap();
        let (response, results) = answered(task).await;
        assert_eq!(response, 0);
        let mode = results.get("persist_mode").map(|mode| u32::try_from(mode).unwrap());
        assert_eq!(mode, answered_mode, "case {index}");
        if answered_mode.is_some_and(|mode| mode > 0) {
            let restore = restore_of(&results);
            assert_eq!(restore.app_id, APP);
            assert_eq!(restore.types, SourceTypes::MONITOR);
            assert_eq!(
                restore.cursor,
                CursorChoice {
                    visible: true,
                    asked: CursorMode::Hidden
                }
            );
            assert_eq!(
                restore.sources,
                [RestoredSource {
                    id: "0".into(),
                    source: dell_on("DP-1"),
                }]
            );
        } else {
            assert!(!results.contains_key("restore_data"), "case {index}");
        }
    }
}

/// When an application reuses a session token while the first session is open, the frontend
/// puts the second session's path below the first's (`…/session/SENDER/TOKEN/RANDOM`). Closing
/// the outer session leaves the inner one served: the application can still close it, which
/// stops its streams.
#[tokio::test]
async fn closing_a_session_leaves_a_nested_one_alone() {
    let bus = PrivateBus::start();
    let client = bus.connect().await;
    let mut portal = screencast_portal(&bus).await;
    let outer = "/org/freedesktop/portal/desktop/session/1_42/tok";
    let inner = "/org/freedesktop/portal/desktop/session/1_42/tok/abc";
    selected(&client, outer, Vec::new()).await;
    selected(&client, inner, Vec::new()).await;
    let (_handle, task) = start(&client, inner);
    let (_id, _req, reply) = picked(&mut portal.media).await;
    reply.send(shared(&["DP-1"], false)).unwrap();
    let (_session, _casts, _cursor, reply) = casts_started(&mut portal.media).await;
    reply.send(Ok(vec![stream(1, 42, "DP-1", 0, "0")])).unwrap();
    assert_eq!(answered(task).await.0, 0);

    for session in [outer, inner] {
        call_on(&client, session, session::INTERFACE, "Close").await.unwrap();
        match portal.media.command().await {
            MediaCommand::StopCasts { session: stopped } => assert_eq!(&*stopped, session),
            command => panic!("expected StopCasts, got {command:?}"),
        }
        session_gone(&client, session).await;
    }
    assert!(portal.core.sessions().is_empty());
}

/// Without `handle_token` the frontend names an application's request `…/request/SENDER/t`,
/// and a second one while that is pending `…/t/RANDOM`. The first finishing leaves the second
/// served: the application can still close it, which closes its picker.
#[tokio::test]
async fn a_finished_request_leaves_a_nested_pending_one_alone() {
    let bus = PrivateBus::start();
    let client = bus.connect().await;
    let mut portal = screencast_portal(&bus).await;
    selected(&client, SESSION, Vec::new()).await;
    selected(&client, OTHER_SESSION, Vec::new()).await;
    let outer = path("/org/freedesktop/portal/desktop/request/1_42/t");
    let inner = path("/org/freedesktop/portal/desktop/request/1_42/t/xyz");
    let (_handle, first) = start_at(&client, outer.clone(), SESSION, APP, "");
    let (_id, _req, first_reply) = picked(&mut portal.media).await;
    let (_handle, second) = start_at(&client, inner.clone(), OTHER_SESSION, APP, "");
    let (id, _req, _second_reply) = picked(&mut portal.media).await;

    first_reply
        .send(PickOutcome::Cancelled {
            reason: PickerCancel::Dismissed,
        })
        .unwrap();
    assert_eq!(answered(first).await, (1, Results::new()));
    assert!(
        call_on(&client, outer.as_str(), request::INTERFACE, "Close")
            .await
            .is_err(),
        "the finished request stayed"
    );
    call_on(&client, inner.as_str(), request::INTERFACE, "Close")
        .await
        .unwrap();
    assert_eq!(answered(second).await, (1, Results::new()));
    match portal.media.command().await {
        MediaCommand::CancelPick { id: cancelled } => assert_eq!(cancelled, id),
        command => panic!("expected CancelPick, got {command:?}"),
    }
}

/// Only the frontend may call ScreenCast.
#[tokio::test]
async fn only_the_frontend_may_call() {
    let bus = PrivateBus::start();
    let stranger = bus.connect().await;
    let config = dbus::Config {
        allow_any_sender: false,
        capabilities: skarn_capabilities(),
        ..config(None)
    };
    let mut portal = TestPortal::new(&bus, config).await;
    portal.start().await;
    let err = create_session(&stranger, SESSION).await.unwrap_err();
    assert_eq!(error_name(&err), "org.freedesktop.DBus.Error.AccessDenied");
    assert!(portal.core.sessions().is_empty());
}

/*
 * The media thread's pickers, against the fake Skarn
 */

/// The fake Skarn with `setup`, and the media thread on its socket with `autopick`.
struct MediaRun {
    skarn: FakeSkarn,
    media: MediaHandle,
    thread: Option<JoinHandle<Result<(), Ended>>>,
}

impl MediaRun {
    fn start(setup: Setup, autopick: Option<AutoPick>) -> MediaRun {
        let (skarn, portal_end) = FakeSkarn::start(setup);
        let (media, _events, end) = api::channels();
        // The media side is not Send: it is made on its thread, as media::spawn makes it.
        let thread = std::thread::spawn(move || {
            let mut media = Media::connect(WaylandConnection::from_socket(portal_end).unwrap(), end.events)?;
            media.state_mut().set_autopick(autopick);
            media.run(end.commands)
        });
        MediaRun {
            skarn,
            media,
            thread: Some(thread),
        }
    }

    /// Sends Pick `id` for `req`; returns where its answer arrives.
    fn pick(&self, id: OpId, req: PickRequest) -> oneshot::Receiver<PickOutcome> {
        let (reply, answer) = oneshot::channel();
        self.media.send(MediaCommand::Pick { id, req, reply }).unwrap();
        answer
    }

    /// Sends Pick for `req` and waits for the answer.
    fn ask(&self, req: PickRequest) -> PickOutcome {
        self.pick(1, req)
            .blocking_recv()
            .expect("the media thread dropped the reply")
    }

    /// The picker requests the fake received, without the prefix.
    fn picker_requests(&self) -> Vec<String> {
        picker_requests(&self.skarn.requests())
    }
}

/// The picker requests among `requests`, without the prefix.
fn picker_requests(requests: &[String]) -> Vec<String> {
    requests
        .iter()
        .filter_map(|request| request.strip_prefix("picker ").map(str::to_owned))
        .collect()
}

/// The requests of the last picker `skarn` was asked for, without the prefix.
fn last_picker(skarn: &FakeSkarn) -> Vec<String> {
    let requests = skarn.requests();
    let created = requests
        .iter()
        .rposition(|request| request == "create_screencast_picker")
        .expect("a picker was asked for");
    picker_requests(&requests[created..])
}

impl Drop for MediaRun {
    fn drop(&mut self) {
        let _ = self.media.send(MediaCommand::Shutdown);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// A plain request for one monitor.
fn monitor_request() -> PickRequest {
    PickRequest {
        app_id: APP.into(),
        app_name: String::new(),
        parent_window: String::new(),
        types: PickerTypes::MONITOR,
        multiple: false,
        persist_mode: PersistMode::None,
        cursor_default_visible: false,
        remember_default: false,
        preselect: Vec::new(),
    }
}

/// Waits until the fake has received `line` `count` times.
fn wait_count(skarn: &FakeSkarn, line: &str, count: usize) {
    let deadline = Instant::now() + PATIENCE;
    while skarn.count(line) < count {
        assert!(
            Instant::now() < deadline,
            "{line:?} not {count} times: {:?}",
            skarn.requests()
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// A picker is described as the request says, shown, and destroyed once it answered; the
/// sources come in the user's order, a window with its size.
#[test]
fn a_picker_describes_the_request_and_brings_the_answer() {
    let run = MediaRun::start(Setup::default(), None);
    run.skarn.with(|skarn, _| {
        skarn.picker_answer = PickerAnswer::Share {
            sources: vec![
                Picked::Toplevel("f3a9c0de5b7a4e1f".into(), (800, 600)),
                Picked::Output("DP-1".into()),
                Picked::AllOutputs,
            ],
            cursor_visible: true,
            remember: true,
        }
    });
    let outcome = run.ask(PickRequest {
        app_id: APP.into(),
        app_name: "Recorder".into(),
        parent_window: "wayland:2f1e".into(),
        types: PickerTypes::MONITOR | PickerTypes::WINDOW | PickerTypes::ALL_OUTPUTS,
        multiple: true,
        persist_mode: PersistMode::Persistent,
        cursor_default_visible: true,
        remember_default: true,
        preselect: vec![
            SourceRef::Output { name: "DP-1".into() },
            SourceRef::Toplevel {
                identifier: "f3a9c0de5b7a4e1f".into(),
            },
            SourceRef::AllOutputs,
        ],
    });
    assert_eq!(
        outcome,
        PickOutcome::Selected {
            sources: vec![
                (
                    SourceRef::Toplevel {
                        identifier: "f3a9c0de5b7a4e1f".into()
                    },
                    Some((800, 600))
                ),
                (SourceRef::Output { name: "DP-1".into() }, None),
                (SourceRef::AllOutputs, None),
            ],
            cursor_visible: true,
            remember: true,
        }
    );
    assert_eq!(
        run.picker_requests(),
        [
            format!("set_app {APP:?} \"Recorder\""),
            "set_parent_window \"wayland:2f1e\"".into(),
            "set_source_types 7".into(),
            "set_multiple 1".into(),
            "set_cursor_visible 1".into(),
            "set_persist Persistent 1".into(),
            "preselect_output DP-1".into(),
            "preselect_toplevel f3a9c0de5b7a4e1f".into(),
            "preselect_all_outputs".into(),
            "show".into(),
        ]
    );
    assert_eq!(run.skarn.count("create_screencast_picker"), 1);
    wait_count(&run.skarn, "skarn_screencast_picker_v1.destroy", 1);
}

/// How a picker ends without a choice: dismissed, its window gone, or no picker (Skarn without
/// the picker capability, the default of the fake).
#[test]
fn pickers_that_end_without_a_choice() {
    let run = MediaRun::start(Setup::default(), None);
    assert_eq!(run.ask(monitor_request()), PickOutcome::Unavailable);
    for (reason, cancel) in [
        (CancelReason::Dismissed, PickerCancel::Dismissed),
        (CancelReason::ParentClosed, PickerCancel::ParentClosed),
    ] {
        run.skarn
            .with(move |skarn, _| skarn.picker_answer = PickerAnswer::Cancel(reason));
        assert_eq!(run.ask(monitor_request()), PickOutcome::Cancelled { reason: cancel });
    }
    run.skarn
        .with(|skarn, _| skarn.picker_answer = PickerAnswer::Cancel(CancelReason::Unavailable));
    assert_eq!(run.ask(monitor_request()), PickOutcome::Unavailable);
    wait_count(&run.skarn, "skarn_screencast_picker_v1.destroy", 4);
    // Unset strings are not sent, and Skarn would refuse strings over MAX_STRING bytes.
    let long = PickRequest {
        parent_window: "x".repeat(MAX_STRING + 1),
        ..monitor_request()
    };
    assert_eq!(run.ask(long), PickOutcome::Unavailable);
    assert!(
        !run.picker_requests()
            .iter()
            .any(|request| request.starts_with("set_parent_window"))
    );
    assert_eq!(run.skarn.count("disconnected"), 0);
}

/// Skarn reads each request into 4096 bytes and refuses strings over MAX_STRING bytes; either
/// would end the portal's connection, and every screencast with it. So a picker leaves out what
/// Skarn could not take: a parent window of 4090 bytes, and an app id and name that Skarn would
/// accept each on its own but not together. The longest string Skarn accepts is sent.
#[test]
fn a_picker_leaves_out_what_skarn_could_not_read() {
    let run = MediaRun::start(Setup::default(), None);
    let long_parent = PickRequest {
        parent_window: format!("wayland:{}", "a".repeat(4082)),
        ..monitor_request()
    };
    assert_eq!(run.ask(long_parent), PickOutcome::Unavailable);
    let long_app = PickRequest {
        app_id: "a".repeat(2100),
        app_name: "b".repeat(2100),
        ..monitor_request()
    };
    assert_eq!(run.ask(long_app), PickOutcome::Unavailable);
    let longest = "x".repeat(MAX_STRING);
    let fits = PickRequest {
        parent_window: longest.clone(),
        ..monitor_request()
    };
    assert_eq!(run.ask(fits), PickOutcome::Unavailable);

    let requests = run.picker_requests();
    let sent = |prefix: &str| {
        requests
            .iter()
            .filter(|request| request.starts_with(prefix))
            .cloned()
            .collect::<Vec<_>>()
    };
    assert_eq!(sent("set_parent_window"), [format!("set_parent_window {longest:?}")]);
    assert_eq!(sent("set_app").len(), 2, "the long app id and name were left out");
    assert_eq!(sent("show").len(), 3);
    assert_eq!(run.skarn.count("disconnected"), 0);
}

/// A picker whose request was closed is closed without an answer; one with nothing to choose
/// from, or without Skarn's manager, is not shown at all.
#[test]
fn closed_and_impossible_pickers() {
    let run = MediaRun::start(Setup::default(), None);
    run.skarn.with(|skarn, _| skarn.picker_answer = PickerAnswer::Wait);
    let answer = run.pick(5, monitor_request());
    wait_count(&run.skarn, "picker show", 1);
    run.media.send(MediaCommand::CancelPick { id: 5 }).unwrap();
    wait_count(&run.skarn, "skarn_screencast_picker_v1.destroy", 1);
    assert!(answer.blocking_recv().is_err(), "a closed picker has no answer");
    assert_eq!(run.skarn.query(|skarn, _| skarn.waiting_pickers()), 0);

    let nothing = PickRequest {
        types: PickerTypes::empty(),
        ..monitor_request()
    };
    assert_eq!(run.ask(nothing), PickOutcome::Unavailable);
    assert_eq!(run.skarn.count("create_screencast_picker"), 1);

    let without = MediaRun::start(
        Setup {
            portal_manager: false,
            ..Setup::default()
        },
        None,
    );
    assert_eq!(without.ask(monitor_request()), PickOutcome::Unavailable);
    assert_eq!(without.skarn.count("create_screencast_picker"), 0);
}

/// `SKARN_PORTAL_AUTOPICK` shares its output without a picker, with the switches as they
/// start; an output that does not exist, or a request without monitors, gets the picker.
#[test]
fn autopick_shares_without_asking() {
    let setup = || Setup {
        outputs: vec![Output::new("HDMI-A-1", 0, None), Output::new("DP-1", 1920, None)],
        ..Setup::default()
    };
    let run = MediaRun::start(setup(), Some(AutoPick::Output("DP-1".into())));
    let persistent = PickRequest {
        cursor_default_visible: true,
        persist_mode: PersistMode::Persistent,
        remember_default: true,
        ..monitor_request()
    };
    assert_eq!(
        run.ask(persistent),
        PickOutcome::Selected {
            sources: vec![(SourceRef::Output { name: "DP-1".into() }, None)],
            cursor_visible: true,
            remember: true,
        }
    );
    assert_eq!(run.ask(monitor_request()), shared_monitor("DP-1"));
    assert_eq!(run.skarn.count("create_screencast_picker"), 0);
    let windows = PickRequest {
        types: PickerTypes::WINDOW,
        ..monitor_request()
    };
    assert_eq!(run.ask(windows), PickOutcome::Unavailable);
    assert_eq!(run.skarn.count("picker show"), 1);

    let first = MediaRun::start(setup(), Some(AutoPick::First));
    assert_eq!(first.ask(monitor_request()), shared_monitor("HDMI-A-1"));

    let missing = MediaRun::start(setup(), Some(AutoPick::Output("DP-9".into())));
    assert_eq!(missing.ask(monitor_request()), PickOutcome::Unavailable);
    assert_eq!(missing.skarn.count("picker show"), 1);
}

/// What the switch answers for output `name` and [`monitor_request`].
fn shared_monitor(name: &str) -> PickOutcome {
    PickOutcome::Selected {
        sources: vec![(SourceRef::Output { name: name.into() }, None)],
        cursor_visible: false,
        remember: false,
    }
}

/*
 * The portal binary, as Skarn starts it
 */

/// DP-1 64x32 and HDMI-A-1 48x24, one window; dma-bufs on a device that is no GPU, so that the
/// portal in its own process streams memfds instead of allocating on this machine's GPU.
fn small_setup() -> Setup {
    let output = |name: &str, x, mode, identity| Output {
        mode,
        logical_size: mode,
        ..Output::new(name, x, identity)
    };
    Setup {
        outputs: vec![
            output("DP-1", 0, (64, 32), Some(["DEL", "DELL U2723QE", "7XK2F83"])),
            output("HDMI-A-1", 64, (48, 24), None),
        ],
        windows: vec![Window::new("f3a9", "org.gnome.Nautilus", "Home")],
        dmabuf_device: NOT_A_GPU,
        ..Setup::default()
    }
}

/// Skarn with its picker and all-outputs sources: DP-1 at 16,8, 64x32 logical at scale 2 (a
/// 128x64 mode), and HDMI-A-1 at 80,0, 48x24; all outputs are their bounding box, 112x40
/// logical at 16,0, captured at the larger scale, 224x80. One window of 40x30. Memfds, as in
/// [`small_setup`].
fn picker_setup() -> Setup {
    let dp1 = Output {
        position: (16, 8),
        logical_size: (64, 32),
        mode: (128, 64),
        scale: 2,
        ..Output::new("DP-1", 16, None)
    };
    let hdmi = Output {
        logical_size: (48, 24),
        mode: (48, 24),
        ..Output::new("HDMI-A-1", 80, None)
    };
    Setup {
        capabilities: Capability::Picker | Capability::AllOutputsSource,
        outputs: vec![dp1, hdmi],
        windows: vec![Window {
            size: (40, 30),
            ..Window::new("f3a9", "org.gnome.Nautilus", "Home")
        }],
        dmabuf_device: NOT_A_GPU,
        ..Setup::default()
    }
}

/// The portal binary on the fake Skarn and the private bus, accepting any sender, streaming to
/// `pipewire` if given, with `env` set.
fn spawn_portal(
    dirs: &Dirs,
    bus: &PrivateBus,
    pipewire: Option<&PrivatePipeWire>,
    env: &[(&str, &str)],
) -> (FakeSkarn, Child) {
    spawn_portal_with(small_setup(), dirs, bus, pipewire, env)
}

/// [`spawn_portal`] on a fake Skarn with `setup`.
fn spawn_portal_with(
    setup: Setup,
    dirs: &Dirs,
    bus: &PrivateBus,
    pipewire: Option<&PrivatePipeWire>,
    env: &[(&str, &str)],
) -> (FakeSkarn, Child) {
    let (skarn, portal_end) = FakeSkarn::start(setup);
    let mut command = portal(dirs);
    command
        .arg("--allow-any-sender")
        .env("WAYLAND_SOCKET", "0")
        .env("DBUS_SESSION_BUS_ADDRESS", bus.address())
        .env("SKARN_PORTAL_LOG", "off")
        .env("SKARN_PORTAL_NO_XDP_RESTART", "1")
        .env_remove(AUTOPICK_ENV)
        // Never the desktop's PipeWire.
        .env_remove("PIPEWIRE_REMOTE")
        .env_remove("PIPEWIRE_RUNTIME_DIR")
        .envs(env.iter().copied())
        .stdin(Stdio::from(OwnedFd::from(portal_end)))
        .stderr(Stdio::piped());
    if let Some(pipewire) = pipewire {
        pipewire.apply(&mut command);
    }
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

/// SIGTERM to the portal, which exits 0.
async fn terminate(child: &mut Child) {
    rustix::process::kill_process(rustix::process::Pid::from_child(child), rustix::process::Signal::TERM).unwrap();
    let status = wait_exit(child).await;
    assert_eq!(status.code(), Some(0), "stderr:\n{}", stderr_of(child));
}

/// The milestone path in a development build: with `SKARN_PORTAL_AUTOPICK=DP-1` Start shares
/// DP-1 without asking, and a consumer of its node gets the monitor's frames; closing the
/// session stops the capture. A session closed while its stream still waits for Skarn stops
/// the capture too, and its Start answers 1. In a last session the monitor goes away, which
/// ends the stream and closes the session with Closed.
#[tokio::test]
async fn the_autopicked_monitor_streams_until_it_goes_away() {
    if !cfg!(debug_assertions) {
        eprintln!("skipped: a release build ignores {AUTOPICK_ENV}");
        return;
    }
    let Some(pipewire) = PrivatePipeWire::start() else {
        return;
    };
    let bus = PrivateBus::start();
    let client = bus.connect().await;
    let dirs = Dirs::new();
    let (skarn, mut child) = spawn_portal(&dirs, &bus, Some(&pipewire), &[(AUTOPICK_ENV, "DP-1")]);
    serving(&client).await;
    let mut signals = closed_signals(&client).await;
    let destroyed = "ext_image_copy_capture_session_v1.destroy DP-1";

    selected(&client, SESSION, vec![("cursor_mode", Value::from(2u32))]).await;
    let (_handle, task) = start(&client, SESSION);
    let (response, results) = answered(task).await;
    assert_eq!(response, 0);
    let [(node, properties)] = &streams(&results)[..] else {
        panic!("one stream expected: {results:?}");
    };
    assert_eq!(property(properties, "source_type"), Value::from(1u32));
    assert_eq!(property(properties, "position"), Value::from((0, 0)));
    assert_eq!(property(properties, "size"), Value::from((64, 32)));
    assert_eq!(property(properties, "id"), Value::from("0"));
    assert_eq!(property(properties, "mapping_id"), Value::from("DP-1"));
    assert!(u64::try_from(&properties["pipewire-serial"]).is_ok());
    assert_eq!(skarn.count("create_screencast_picker"), 0, "no picker");
    assert_eq!(skarn.count("create_session DP-1 paint_cursors"), 1);

    let consumer = Consumer::start(&pipewire, *node, 1000);
    assert_eq!(consumer.frame().pixels, pattern((64, 32)));
    call_on(&client, SESSION, session::INTERFACE, "Close").await.unwrap();
    wait_count(&skarn, destroyed, 1);
    consumer.state("Paused");
    drop(consumer);

    // Skarn holds the constraints back: the stream has no node, and Start waits.
    skarn.with(|skarn, _| skarn.withhold_constraints = true);
    selected(&client, OTHER_SESSION, Vec::new()).await;
    let (_handle, task) = start(&client, OTHER_SESSION);
    until("the capture session", || skarn.count("create_session DP-1") == 1).await;
    call_on(&client, OTHER_SESSION, session::INTERFACE, "Close")
        .await
        .unwrap();
    assert_eq!(answered(task).await, (1, Results::new()));
    wait_count(&skarn, destroyed, 2);
    no_closed(&mut signals).await;

    skarn.with(|skarn, _| skarn.withhold_constraints = false);
    let last = "/org/freedesktop/portal/desktop/session/1_42/s3";
    selected(&client, last, Vec::new()).await;
    let (_handle, task) = start(&client, last);
    assert_eq!(answered(task).await.0, 0);
    assert_eq!(skarn.count("create_session DP-1"), 2, "the cursor hidden");
    skarn.with(|skarn, dh| {
        skarn.stop_capture("DP-1");
        skarn.remove_output(dh, "DP-1");
    });
    assert_eq!(next_closed(&mut signals).await, last);
    wait_count(&skarn, destroyed, 3);

    terminate(&mut child).await;
}

/// Without the switch Start asks Skarn's picker, which Skarn without the picker capability
/// answers unavailable: response 2. Without Skarn's all-outputs sources the picker offers monitors
/// and windows only. Closing the request while a picker is up closes Skarn's picker.
#[tokio::test]
async fn without_the_switch_skarns_picker_is_asked() {
    let bus = PrivateBus::start();
    let client = bus.connect().await;
    let dirs = Dirs::new();
    let (skarn, mut child) = spawn_portal(&dirs, &bus, None, &[]);
    serving(&client).await;

    selected(&client, SESSION, vec![("types", Value::from(3u32))]).await;
    let (_handle, task) = start(&client, SESSION);
    assert_eq!(answered(task).await, (2, Results::new()));
    // The portal destroys the picker as it answers, but Skarn may not have read that yet.
    wait_count(&skarn, "skarn_screencast_picker_v1.destroy", 1);
    let requests: Vec<String> = skarn
        .requests()
        .into_iter()
        .filter(|request| request.contains("picker"))
        .collect();
    assert_eq!(
        requests,
        [
            "create_screencast_picker".to_owned(),
            format!("picker set_app {APP:?} \"\""),
            "picker set_parent_window \"x11:2a\"".into(),
            "picker set_source_types 3".into(),
            "picker set_multiple 0".into(),
            "picker set_cursor_visible 0".into(),
            "picker set_persist None 1".into(),
            "picker show".into(),
            "skarn_screencast_picker_v1.destroy".into(),
        ]
    );
    assert_eq!(skarn.count("create_session DP-1"), 0);

    skarn.with(|skarn, _| skarn.picker_answer = PickerAnswer::Wait);
    selected(&client, OTHER_SESSION, Vec::new()).await;
    let (handle, task) = start(&client, OTHER_SESSION);
    until("the second picker", || skarn.count("picker show") == 2).await;
    call_on(&client, handle.as_str(), request::INTERFACE, "Close")
        .await
        .unwrap();
    assert_eq!(answered(task).await, (1, Results::new()));
    wait_count(&skarn, "skarn_screencast_picker_v1.destroy", 2);

    terminate(&mut child).await;
}

/// Any application chooses the parent window of its Start, and the frontend passes it on as it
/// is. One of about 4 KiB, too long to be a window identifier, is left out of the picker rather
/// than sent to Skarn, which could not read the request and would drop the portal's connection:
/// every screencast would end, and repeated calls would use up the portal's restarts. The
/// portal keeps serving, and the next Start's picker gets its parent window.
#[tokio::test]
async fn a_start_with_an_absurd_parent_window_keeps_skarn_connected() {
    let bus = PrivateBus::start();
    let client = bus.connect().await;
    let dirs = Dirs::new();
    let (skarn, mut child) = spawn_portal(&dirs, &bus, None, &[]);
    serving(&client).await;

    for (index, len) in [4080, 4090].into_iter().enumerate() {
        let session = format!("/org/freedesktop/portal/desktop/session/1_42/long{index}");
        selected(&client, &session, Vec::new()).await;
        let parent_window = format!("wayland:{}", "a".repeat(len - "wayland:".len()));
        let (_handle, task) = start_above(&client, &session, &parent_window);
        assert_eq!(answered(task).await, (2, Results::new()), "{len} bytes");
    }
    selected(&client, SESSION, Vec::new()).await;
    let (_handle, task) = start(&client, SESSION);
    assert_eq!(answered(task).await, (2, Results::new()));

    assert_eq!(skarn.count("disconnected"), 0);
    assert_eq!(skarn.count("picker show"), 3);
    let parents: Vec<String> = skarn
        .requests()
        .into_iter()
        .filter(|request| request.starts_with("picker set_parent_window"))
        .collect();
    assert_eq!(parents, ["picker set_parent_window \"x11:2a\""]);

    terminate(&mut child).await;
}

/// CreateSession and SelectSources with `options` on `session`, then a Start that Skarn's
/// picker answers with `answer`; returns its reply.
async fn share(
    client: &Connection,
    skarn: &FakeSkarn,
    session: &str,
    options: Vec<(&'static str, Value<'static>)>,
    answer: PickerAnswer,
) -> Reply {
    skarn.with(move |skarn, _| skarn.picker_answer = answer);
    share_with(client, session, options).await
}

/// CreateSession and SelectSources with `options` on `session`, then a Start; returns its reply.
async fn share_with(client: &Connection, session: &str, options: Vec<(&'static str, Value<'static>)>) -> Reply {
    selected(client, session, options).await;
    let (_handle, task) = start(client, session);
    answered(task).await
}

/// Several monitors through Skarn's picker: Start describes the choice to the picker (monitors
/// with "All monitors", and windows, several of them, the cursor switch on as the application
/// asked), and answers with a stream per monitor in the order the user chose them, each at its
/// logical place and size. Both play at once; the user's switch kept the cursor out.
#[tokio::test]
async fn monitors_are_shared_through_skarns_picker() {
    let Some(pipewire) = PrivatePipeWire::start() else {
        return;
    };
    let bus = PrivateBus::start();
    let client = bus.connect().await;
    let dirs = Dirs::new();
    let (skarn, mut child) = spawn_portal_with(picker_setup(), &dirs, &bus, Some(&pipewire), &[]);
    serving(&client).await;

    let options = vec![
        ("types", Value::from(3u32)),
        ("multiple", Value::from(true)),
        ("cursor_mode", Value::from(2u32)),
    ];
    let answer = PickerAnswer::Share {
        sources: vec![Picked::Output("HDMI-A-1".into()), Picked::Output("DP-1".into())],
        cursor_visible: false,
        remember: false,
    };
    let (response, results) = share(&client, &skarn, SESSION, options, answer).await;
    assert_eq!(response, 0);
    assert_eq!(
        last_picker(&skarn),
        [
            format!("set_app {APP:?} \"\""),
            "set_parent_window \"x11:2a\"".into(),
            "set_source_types 7".into(),
            "set_multiple 1".into(),
            "set_cursor_visible 1".into(),
            "set_persist None 1".into(),
            "show".into(),
        ]
    );
    let [(hdmi_node, hdmi), (dp1_node, dp1)] = &streams(&results)[..] else {
        panic!("two streams expected: {results:?}");
    };
    assert_eq!(property(hdmi, "id"), Value::from("0"));
    assert_eq!(property(hdmi, "source_type"), Value::from(1u32));
    assert_eq!(property(hdmi, "position"), Value::from((80, 0)));
    assert_eq!(property(hdmi, "size"), Value::from((48, 24)));
    assert_eq!(property(hdmi, "mapping_id"), Value::from("HDMI-A-1"));
    assert_eq!(property(dp1, "id"), Value::from("1"));
    assert_eq!(property(dp1, "source_type"), Value::from(1u32));
    assert_eq!(property(dp1, "position"), Value::from((16, 8)));
    assert_eq!(property(dp1, "size"), Value::from((64, 32)), "logical, not the mode");
    assert_eq!(property(dp1, "mapping_id"), Value::from("DP-1"));
    assert_ne!(hdmi_node, dp1_node);
    assert_eq!(
        (
            skarn.count("create_session HDMI-A-1"),
            skarn.count("create_session DP-1")
        ),
        (1, 1),
        "without the pointer"
    );

    let consumers = [(*hdmi_node, "HDMI-A-1", (48, 24)), (*dp1_node, "DP-1", (128, 64))].map(|(node, name, size)| {
        let consumer = Consumer::start(&pipewire, node, 1000);
        assert_eq!(consumer.description(), format!("Test Monitor ({name})"));
        (consumer, size)
    });
    for (consumer, size) in &consumers {
        assert_eq!(consumer.frame().pixels, pattern(*size));
    }

    call_on(&client, SESSION, session::INTERFACE, "Close").await.unwrap();
    wait_count(&skarn, "ext_image_copy_capture_session_v1.destroy HDMI-A-1", 1);
    wait_count(&skarn, "ext_image_copy_capture_session_v1.destroy DP-1", 1);
    drop(consumers);
    terminate(&mut child).await;
}

/// A window through Skarn's picker: its stream has the logical size the picker saw, no place,
/// and the window's identifier as its mapping id. The application asked for no cursor and the
/// user turned the switch on, which paints the pointer in. The window closing ends the stream,
/// and with it the session.
#[tokio::test]
async fn a_window_is_shared_at_the_size_the_picker_saw() {
    let Some(pipewire) = PrivatePipeWire::start() else {
        return;
    };
    let bus = PrivateBus::start();
    let client = bus.connect().await;
    let dirs = Dirs::new();
    let (skarn, mut child) = spawn_portal_with(picker_setup(), &dirs, &bus, Some(&pipewire), &[]);
    serving(&client).await;
    let mut signals = closed_signals(&client).await;

    let answer = PickerAnswer::Share {
        sources: vec![Picked::Toplevel("f3a9".into(), (20, 15))],
        cursor_visible: true,
        remember: false,
    };
    let options = vec![("types", Value::from(2u32))];
    let (response, results) = share(&client, &skarn, SESSION, options, answer).await;
    assert_eq!(response, 0);
    let picker = last_picker(&skarn);
    for line in ["set_source_types 2", "set_multiple 0", "set_cursor_visible 0"] {
        assert!(picker.iter().any(|request| request == line), "{line:?}: {picker:?}");
    }
    let [(node, window)] = &streams(&results)[..] else {
        panic!("one stream expected: {results:?}");
    };
    assert_eq!(property(window, "id"), Value::from("0"));
    assert_eq!(property(window, "source_type"), Value::from(2u32));
    assert!(!window.contains_key("position"), "only monitors have a position");
    assert_eq!(property(window, "size"), Value::from((20, 15)));
    assert_eq!(property(window, "mapping_id"), Value::from("window:f3a9"));
    assert_eq!(skarn.count("create_source toplevel f3a9"), 1);
    assert_eq!(skarn.count("create_session f3a9 paint_cursors"), 1);

    let consumer = Consumer::start(&pipewire, *node, 1000);
    assert_eq!(consumer.description(), "Window — Home");
    assert_eq!(consumer.frame().pixels, pattern((40, 30)));

    skarn.with(|skarn, _| {
        skarn.stop_capture("f3a9");
        skarn.close_window("f3a9");
    });
    assert_eq!(next_closed(&mut signals).await, SESSION);
    wait_count(&skarn, "ext_image_copy_capture_session_v1.destroy f3a9", 1);
    drop(consumer);
    terminate(&mut child).await;
}

/// "All monitors" beside a window: all outputs come from Skarn's portal manager and are
/// reported as one monitor at the logical bounding box of the outputs (D21), whatever the size
/// of its buffers; its node is called "All monitors" (D22).
#[tokio::test]
async fn all_monitors_are_shared_as_one_monitor() {
    let Some(pipewire) = PrivatePipeWire::start() else {
        return;
    };
    let bus = PrivateBus::start();
    let client = bus.connect().await;
    let dirs = Dirs::new();
    let (skarn, mut child) = spawn_portal_with(picker_setup(), &dirs, &bus, Some(&pipewire), &[]);
    serving(&client).await;

    let answer = PickerAnswer::Share {
        sources: vec![Picked::AllOutputs, Picked::Toplevel("f3a9".into(), (40, 30))],
        cursor_visible: false,
        remember: false,
    };
    let options = vec![("types", Value::from(3u32)), ("multiple", Value::from(true))];
    let (response, results) = share(&client, &skarn, SESSION, options, answer).await;
    assert_eq!(response, 0);
    let [(all_outputs_node, all_outputs), (_, window)] = &streams(&results)[..] else {
        panic!("two streams expected: {results:?}");
    };
    assert_eq!(property(all_outputs, "id"), Value::from("0"));
    assert_eq!(property(all_outputs, "source_type"), Value::from(1u32));
    assert_eq!(property(all_outputs, "position"), Value::from((16, 0)));
    assert_eq!(property(all_outputs, "size"), Value::from((112, 40)));
    assert_eq!(property(all_outputs, "mapping_id"), Value::from("skarn-workspace"));
    assert_eq!(property(window, "id"), Value::from("1"));
    assert_eq!(property(window, "mapping_id"), Value::from("window:f3a9"));
    assert_eq!(skarn.count("create_all_outputs_source"), 1);
    assert_eq!(skarn.count(&format!("create_session {ALL_OUTPUTS}")), 1);

    let consumer = Consumer::start(&pipewire, *all_outputs_node, 1000);
    assert_eq!(consumer.description(), "All monitors");
    // At the larger output scale.
    assert_eq!(consumer.frame().pixels, pattern((224, 80)));

    call_on(&client, SESSION, session::INTERFACE, "Close").await.unwrap();
    wait_count(
        &skarn,
        &format!("ext_image_copy_capture_session_v1.destroy {ALL_OUTPUTS}"),
        1,
    );
    wait_count(&skarn, "ext_image_copy_capture_session_v1.destroy f3a9", 1);
    drop(consumer);
    terminate(&mut child).await;
}

/// Each way Skarn's picker ends without a choice is the response D32 names: the requesting
/// window went away, 2; no picker to show, 2; the user dismissed it, 1. A choice the picker was
/// not offered (all outputs where only windows may be shared) starts nothing: 2. Asked again
/// right after the dismissal, the portal answers 1 without a picker.
#[tokio::test]
async fn each_way_the_picker_ends_is_a_response() {
    let bus = PrivateBus::start();
    let client = bus.connect().await;
    let dirs = Dirs::new();
    let (skarn, mut child) = spawn_portal_with(picker_setup(), &dirs, &bus, None, &[]);
    serving(&client).await;

    let all_outputs = PickerAnswer::Share {
        sources: vec![Picked::AllOutputs],
        cursor_visible: false,
        remember: false,
    };
    let options = vec![("types", Value::from(2u32))];
    assert_eq!(
        share(&client, &skarn, SESSION, options, all_outputs).await,
        (2, Results::new())
    );
    let cancel = PickerAnswer::Cancel;
    // The dismissal last: the application is not asked again for a while after it.
    let answers = [
        (cancel(CancelReason::ParentClosed), 2),
        (cancel(CancelReason::Unavailable), 2),
        (cancel(CancelReason::Dismissed), 1),
    ];
    for (index, (answer, response)) in answers.into_iter().enumerate() {
        let session = format!("/org/freedesktop/portal/desktop/session/1_42/cancel{index}");
        let reply = share(&client, &skarn, &session, Vec::new(), answer).await;
        assert_eq!(reply, (response, Results::new()), "answer {index}");
    }
    wait_count(&skarn, "skarn_screencast_picker_v1.destroy", 4);
    let again = share_with(&client, OTHER_SESSION, Vec::new()).await;
    assert_eq!(again, (1, Results::new()));
    assert_eq!(
        skarn.count("create_screencast_picker"),
        4,
        "no picker after the dismissal"
    );
    assert_eq!(skarn.count("create_all_outputs_source"), 0);
    assert!(
        !skarn
            .requests()
            .iter()
            .any(|request| request.starts_with("create_session"))
    );

    terminate(&mut child).await;
}

/// [`picker_setup`] with the EDID identity of the Dell monitor for DP-1, and the window on an
/// output of scale 2: 20x15 logical, captured at 40x30.
fn restore_setup() -> Setup {
    let mut setup = picker_setup();
    setup.outputs[0].identity = Some(DELL.map(String::from));
    setup.windows = vec![Window {
        size: (20, 15),
        scale: 2,
        ..Window::new("f3a9", "org.gnome.Nautilus", "Home")
    }];
    setup
}

/// A choice remembered through Skarn's picker is restored without it. The picker is asked with
/// the Remember switch on; left on, the results carry the restore data of a token. Handed back,
/// it starts the same monitor and window under the same ids, without the pointer as the user
/// had it, the window at the logical size Skarn tells when asked, and gives new restore data.
/// The monitor plugged into another port is found by its EDID identity; with the window gone,
/// the picker opens with the monitor selected.
#[tokio::test]
async fn a_remembered_choice_is_restored_without_the_picker() {
    let Some(pipewire) = PrivatePipeWire::start() else {
        return;
    };
    let bus = PrivateBus::start();
    let client = bus.connect().await;
    let dirs = Dirs::new();
    let (skarn, mut child) = spawn_portal_with(restore_setup(), &dirs, &bus, Some(&pipewire), &[]);
    serving(&client).await;
    let options = |restore_data: Option<Value<'static>>| {
        let mut options = vec![
            ("types", Value::from(3u32)),
            ("multiple", Value::from(true)),
            ("cursor_mode", Value::from(2u32)),
            ("persist_mode", Value::from(2u32)),
        ];
        options.extend(restore_data.map(|data| ("restore_data", data)));
        options
    };
    let token = |results: &Results| Value::from(results["restore_data"].try_clone().unwrap());

    let answer = PickerAnswer::Share {
        sources: vec![Picked::Output("DP-1".into()), Picked::Toplevel("f3a9".into(), (20, 15))],
        cursor_visible: false,
        remember: true,
    };
    let (response, chosen) = share(&client, &skarn, SESSION, options(None), answer).await;
    assert_eq!(response, 0);
    let picker = last_picker(&skarn);
    assert!(picker.contains(&"set_persist Persistent 1".to_owned()), "{picker:?}");
    assert_eq!(u32::try_from(&chosen["persist_mode"]), Ok(2));
    // The only Dell: found by its serial wherever it is plugged in.
    assert_eq!(restore_of(&chosen).sources[0].source, dell_on("DP-1"));
    call_on(&client, SESSION, session::INTERFACE, "Close").await.unwrap();

    // The application comes back with its token. A picker would be dismissed.
    skarn.with(|skarn, _| skarn.picker_answer = PickerAnswer::Cancel(CancelReason::Dismissed));
    let (response, restored) = share_with(&client, OTHER_SESSION, options(Some(token(&chosen)))).await;
    assert_eq!(response, 0);
    assert_eq!(skarn.count("create_screencast_picker"), 1, "no picker");
    assert_eq!(skarn.count("query_toplevel f3a9"), 1);
    let [(monitor_node, monitor), (_, window)] = &streams(&restored)[..] else {
        panic!("two streams expected: {restored:?}");
    };
    assert_eq!(property(monitor, "id"), Value::from("0"));
    assert_eq!(property(monitor, "mapping_id"), Value::from("DP-1"));
    assert_eq!(property(window, "id"), Value::from("1"));
    assert_eq!(property(window, "mapping_id"), Value::from("window:f3a9"));
    assert_eq!(
        property(window, "size"),
        Value::from((20, 15)),
        "logical, not the buffer's"
    );
    assert_eq!(skarn.count("create_session DP-1"), 2, "without the pointer both times");
    assert_eq!(u32::try_from(&restored["persist_mode"]), Ok(2));
    let consumer = Consumer::start(&pipewire, *monitor_node, 1000);
    assert_eq!(consumer.frame().pixels, pattern((128, 64)));
    drop(consumer);
    call_on(&client, OTHER_SESSION, session::INTERFACE, "Close")
        .await
        .unwrap();
    wait_count(&skarn, "ext_image_copy_capture_session_v1.destroy DP-1", 2);

    // The monitor is plugged into another port.
    skarn.with(|skarn, dh| {
        skarn.remove_output(dh, "DP-1");
        let dp3 = Output {
            position: (16, 8),
            logical_size: (64, 32),
            mode: (128, 64),
            scale: 2,
            ..Output::new("DP-3", 16, Some(DELL))
        };
        skarn.add_output(dh, dp3);
    });
    wait_count(&skarn, "bind wl_output 4 DP-3", 1);
    let moved = "/org/freedesktop/portal/desktop/session/1_42/s3";
    let (response, found) = share_with(&client, moved, options(Some(token(&restored)))).await;
    assert_eq!(response, 0);
    assert_eq!(skarn.count("create_screencast_picker"), 1, "no picker");
    let [(_, monitor), _] = &streams(&found)[..] else {
        panic!("two streams expected: {found:?}");
    };
    assert_eq!(property(monitor, "mapping_id"), Value::from("DP-3"));
    call_on(&client, moved, session::INTERFACE, "Close").await.unwrap();
    wait_count(&skarn, "ext_image_copy_capture_session_v1.destroy f3a9", 3);

    // The window closed: the picker opens with the monitor selected.
    skarn.with(|skarn, _| skarn.close_window("f3a9"));
    wait_count(&skarn, "ext_foreign_toplevel_handle_v1.destroy f3a9", 1);
    let partly = "/org/freedesktop/portal/desktop/session/1_42/s4";
    let reply = share_with(&client, partly, options(Some(token(&found)))).await;
    assert_eq!(reply, (1, Results::new()), "the user dismissed the picker");
    let picker = last_picker(&skarn);
    assert!(picker.contains(&"preselect_output DP-3".to_owned()), "{picker:?}");
    assert!(!picker.iter().any(|request| request.starts_with("preselect_toplevel")));

    terminate(&mut child).await;
}

/// With the Remember switch turned off the application gets persist mode 0, said explicitly, and
/// no restore data: the frontend makes no token.
#[tokio::test]
async fn remember_turned_off_gives_no_token() {
    let Some(pipewire) = PrivatePipeWire::start() else {
        return;
    };
    let bus = PrivateBus::start();
    let client = bus.connect().await;
    let dirs = Dirs::new();
    let (skarn, mut child) = spawn_portal_with(restore_setup(), &dirs, &bus, Some(&pipewire), &[]);
    serving(&client).await;
    let answer = PickerAnswer::Share {
        sources: vec![Picked::Output("DP-1".into())],
        cursor_visible: false,
        remember: false,
    };
    let options = vec![("persist_mode", Value::from(1u32))];
    let (response, results) = share(&client, &skarn, SESSION, options, answer).await;
    assert_eq!(response, 0);
    let picker = last_picker(&skarn);
    assert!(picker.contains(&"set_persist Transient 1".to_owned()), "{picker:?}");
    assert_eq!(u32::try_from(&results["persist_mode"]), Ok(0));
    assert!(!results.contains_key("restore_data"));
    terminate(&mut child).await;
}
