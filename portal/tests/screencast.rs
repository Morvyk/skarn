//! ScreenCast on a private bus.
//!
//! First the D-Bus side against the fake media thread (`common/mod.rs`): the properties, the
//! order of the methods, what Start asks the media thread and how the answers become responses
//! (D32) and results, closing the request or the session while Start waits, and the end of the
//! streams. Then the media thread's pickers and `SKARN_PORTAL_AUTOPICK` against the fake Skarn
//! (`common/skarn.rs`). Last the portal binary as Skarn starts it, with the fake Skarn and a
//! private PipeWire daemon (`common/pipewire.rs`): a monitor shared through the switch reaches a
//! consumer, and the session ends with the monitor; without the switch Skarn's picker is asked,
//! which at this stage answers unavailable.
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
use common::skarn::{NOT_A_GPU, Output, Picked, PickerAnswer, Setup, Window, pattern};
use common::*;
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
use xdg_desktop_portal_skarn::media::skarn_portal::{AUTOPICK_ENV, AutoPick};
use xdg_desktop_portal_skarn::media::{Ended, Media};
use xdg_desktop_portal_skarn::screencast::INTERFACE;
use xdg_desktop_portal_skarn::screencast::session::ScreenCastSession;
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
    let config = dbus::Config {
        capabilities: skarn_capabilities(),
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

type Reply = (u32, Results);

/// The options of a call.
fn options(entries: Vec<(&'static str, Value<'static>)>) -> HashMap<&'static str, Value<'static>> {
    entries.into_iter().collect()
}

async fn create_session(client: &Connection, session: &str) -> zbus::Result<Reply> {
    let body = (handle(), path(session), APP, options(Vec::new()));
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
    let handle = handle();
    let body = (handle.clone(), path(session), APP, "x11:2a", options(Vec::new()));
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
    let (response, results) = create_session(client, session).await.unwrap();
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
/// stream's node and properties, and persist mode 0 for an application that asked to persist.
/// Closing the session stops the stream, without Closed.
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
            // Monitors only, one of them, and nothing remembered, for now.
            types: PickerTypes::MONITOR,
            multiple: false,
            persist_mode: PersistMode::None,
            cursor_default_visible: true,
            remember_default: false,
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

    // Windows only, which are not offered yet: the picker gets nothing to show, and the media
    // thread answers that it cannot show it.
    let (_handle, task) = start(&client, SESSION);
    let (_id, req, reply) = picked(&mut portal.media).await;
    assert_eq!(req.types, PickerTypes::empty());
    assert!(!req.cursor_default_visible);
    reply.send(PickOutcome::Unavailable).unwrap();
    assert_eq!(answered(task).await, (2, Results::new()));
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
/// Closed. (The picker answers two monitors here, as one that lets the user choose several
/// will.)
#[tokio::test]
async fn the_session_closes_with_its_last_stream() {
    let bus = PrivateBus::start();
    let client = bus.connect().await;
    let mut portal = screencast_portal(&bus).await;
    let mut signals = closed_signals(&client).await;
    selected(&client, SESSION, Vec::new()).await;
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
        selected(&client, session, Vec::new()).await;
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
        self.skarn
            .requests()
            .into_iter()
            .filter_map(|request| request.strip_prefix("picker ").map(str::to_owned))
            .collect()
    }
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
                Picked::Workspace,
            ],
            cursor_visible: true,
            remember: true,
        }
    });
    let outcome = run.ask(PickRequest {
        app_id: APP.into(),
        app_name: "Recorder".into(),
        parent_window: "wayland:2f1e".into(),
        types: PickerTypes::MONITOR | PickerTypes::WINDOW | PickerTypes::WORKSPACE,
        multiple: true,
        persist_mode: PersistMode::Persistent,
        cursor_default_visible: true,
        remember_default: true,
        preselect: vec![
            SourceRef::Output { name: "DP-1".into() },
            SourceRef::Toplevel {
                identifier: "f3a9c0de5b7a4e1f".into(),
            },
            SourceRef::Workspace,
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
                (SourceRef::Workspace, None),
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
            "preselect_workspace".into(),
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
    // Unset strings are not sent, and Skarn would refuse strings over 4096 bytes.
    let long = PickRequest {
        parent_window: "x".repeat(4097),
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

/// The portal binary on the fake Skarn and the private bus, accepting any sender, streaming to
/// `pipewire` if given, with `env` set.
fn spawn_portal(
    dirs: &Dirs,
    bus: &PrivateBus,
    pipewire: Option<&PrivatePipeWire>,
    env: &[(&str, &str)],
) -> (FakeSkarn, Child) {
    let (skarn, portal_end) = FakeSkarn::start(small_setup());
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

/// Without the switch Start asks Skarn's picker for a monitor, which Skarn without the picker
/// capability answers unavailable: response 2. Closing the request while a picker is up closes
/// Skarn's picker.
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
            "picker set_source_types 1".into(),
            "picker set_multiple 0".into(),
            "picker set_cursor_visible 0".into(),
            "picker set_persist None 0".into(),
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
