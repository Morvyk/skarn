//! The D-Bus core on a private bus: the name claim, Request and Session objects, the sender
//! check, lenient options, the session record, and the binary's exit codes.
//!
//! The portal interfaces arrive with later packages, so a test interface stands in for them: its
//! methods take a request `handle` and use the core as ScreenCast, GlobalShortcuts and
//! FileChooser will.

mod common;

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use common::*;
use futures_util::StreamExt;
use tokio::sync::mpsc;
use xdg_desktop_portal_skarn::Exit;
use xdg_desktop_portal_skarn::dbus::options::{self, Options, Response, Results};
use xdg_desktop_portal_skarn::dbus::sender::FRONTEND;
use xdg_desktop_portal_skarn::dbus::session::SessionState;
use xdg_desktop_portal_skarn::dbus::{self, BUS_NAME, PORTAL_PATH, PortalCore, request, session};
use xdg_desktop_portal_skarn::media::api::{MediaCommand, MediaEvent, MediaHandle, SessionKey};
use zbus::fdo::{self, RequestNameFlags};
use zbus::message::Header;
use zbus::zvariant::{OwnedObjectPath, OwnedValue, Value};
use zbus::{Connection, interface};

/// The test interface's name.
const TEST_INTERFACE: &str = "org.freedesktop.impl.portal.SkarnTest";

const HANDLE: &str = "/org/freedesktop/portal/desktop/request/1_42/t1";
const SESSION: &str = "/org/freedesktop/portal/desktop/session/1_42/s1";
const OTHER_SESSION: &str = "/org/freedesktop/portal/desktop/session/1_42/s2";

/// Stands in for the portal interfaces.
struct TestInterface {
    core: Arc<PortalCore>,
    /// Told the handle of every request once its object exists.
    exported: mpsc::UnboundedSender<String>,
}

#[interface(name = "org.freedesktop.impl.portal.SkarnTest")]
impl TestInterface {
    /// Opens a session, like the CreateSession methods.
    #[zbus(out_args("response", "results"))]
    async fn create_session(
        &self,
        #[zbus(header)] hdr: Header<'_>,
        handle: OwnedObjectPath,
        session_handle: OwnedObjectPath,
        app_id: String,
    ) -> fdo::Result<(u32, Results)> {
        self.core.check_sender(&hdr)?;
        let request = self.core.export_request(&handle, None).await?;
        let state = TestSession {
            media: self.core.media().clone(),
        };
        self.core.create_session(&session_handle, &app_id, state).await?;
        request.finish().await;
        Ok(Response::Success.reply())
    }

    /// Waits until the request is closed, like a method that shows a picker; `session_handle`
    /// "/" for none.
    #[zbus(out_args("response", "results"))]
    async fn wait(
        &self,
        #[zbus(header)] hdr: Header<'_>,
        handle: OwnedObjectPath,
        session_handle: OwnedObjectPath,
    ) -> fdo::Result<(u32, Results)> {
        self.core.check_sender(&hdr)?;
        let session = (session_handle.as_str() != "/").then_some(session_handle.as_str());
        let request = self.core.export_request(&handle, session).await?;
        self.exported.send(handle.to_string()).unwrap();
        let reply = match request.run(std::future::pending::<()>()).await {
            Some(()) => unreachable!(),
            None => Response::Cancelled.reply(),
        };
        request.finish().await;
        Ok(reply)
    }

    /// Answers at once with what it could read of `options`.
    #[zbus(out_args("response", "results"))]
    async fn echo(
        &self,
        #[zbus(header)] hdr: Header<'_>,
        handle: OwnedObjectPath,
        options: Options,
    ) -> fdo::Result<(u32, Results)> {
        self.core.check_sender(&hdr)?;
        let request = self.core.export_request(&handle, None).await?;
        let mut results = Results::new();
        if let Some(number) = options::get::<u32>(&options, "number") {
            options::insert(&mut results, "number", number);
        }
        if let Some(text) = options::get::<String>(&options, "text") {
            options::insert(&mut results, "text", text);
        }
        if let Some(filters) = options::get::<Vec<(String, Vec<(u32, String)>)>>(&options, "filters") {
            options::insert(&mut results, "filters", filters.len() as u32);
        }
        // Dropping the guard instead of finishing it removes the object too.
        drop(request);
        Ok(options::success(results))
    }
}

/// A session of the test interface: closing it stops "its casts", as a ScreenCast session does.
struct TestSession {
    media: MediaHandle,
}

impl SessionState for TestSession {
    fn close(self: Box<Self>, key: &SessionKey) {
        let _ = self.media.send(MediaCommand::StopCasts { session: key.clone() });
    }
}

/// A test portal with the test interface served; the returned receiver hears of exported
/// requests.
async fn portal_with_test_interface(
    bus: &PrivateBus,
    config: dbus::Config,
) -> (TestPortal, mpsc::UnboundedReceiver<String>) {
    let portal = TestPortal::new(bus, config).await;
    let (exported, requests) = mpsc::unbounded_channel();
    let interface = TestInterface {
        core: portal.core.clone(),
        exported,
    };
    assert!(
        portal
            .core
            .connection()
            .object_server()
            .at(PORTAL_PATH, interface)
            .await
            .unwrap()
    );
    (portal, requests)
}

fn path(path: &str) -> OwnedObjectPath {
    OwnedObjectPath::try_from(path).unwrap()
}

/// Calls the test interface's CreateSession.
async fn create_session(client: &Connection, handle: &str, session: &str) -> zbus::Result<(u32, Results)> {
    call(
        client,
        PORTAL_PATH,
        TEST_INTERFACE,
        "CreateSession",
        &(path(handle), path(session), "org.example.App"),
    )
    .await
}

/// Calls `method` without arguments on the object at `path`.
async fn call_on(client: &Connection, path: &str, interface: &str, method: &str) -> zbus::Result<()> {
    call(client, path, interface, method, &()).await
}

/// The Session object's `version`, or the error when there is no object.
async fn session_version(client: &Connection, session: &str) -> zbus::Result<u32> {
    let value: OwnedValue = call(
        client,
        session,
        "org.freedesktop.DBus.Properties",
        "Get",
        &(session::INTERFACE, "version"),
    )
    .await?;
    Ok(u32::try_from(value).unwrap())
}

/// The path the frontend gives the session `token` of the application `app`: its unique name
/// without the colon, dots made underscores.
fn session_of(app: &Connection, token: &str) -> String {
    let sender = app.unique_name().unwrap().trim_start_matches(':').replace('.', "_");
    format!("{PORTAL_PATH}/session/{sender}/{token}")
}

/// Takes the frontend's name for `frontend`, replacing its owner if that allowed it, and lets
/// another take it over later. The portal hears of the new owner a moment later.
async fn become_frontend(frontend: &Connection) {
    frontend
        .request_name_with_flags(
            FRONTEND,
            RequestNameFlags::AllowReplacement | RequestNameFlags::ReplaceExisting | RequestNameFlags::DoNotQueue,
        )
        .await
        .unwrap();
}

/// Calls the test interface's Wait on a task of its own.
fn wait_on(client: &Connection, handle: &str, session: &str) -> tokio::task::JoinHandle<zbus::Result<(u32, Results)>> {
    let client = client.clone();
    let body = (path(handle), path(session));
    tokio::spawn(async move { call(&client, PORTAL_PATH, TEST_INTERFACE, "Wait", &body).await })
}

/// The names of the nodes the portal serves below `path`, at any depth, as zbus introspects them;
/// none when there is no node at `path` either.
async fn nodes_below(client: &Connection, path: &str) -> Vec<String> {
    let introspected: zbus::Result<String> =
        call(client, path, "org.freedesktop.DBus.Introspectable", "Introspect", &()).await;
    match introspected {
        Ok(xml) => xml
            .split("<node name=\"")
            .skip(1)
            .map(|node| node.split('"').next().unwrap().to_owned())
            .collect(),
        Err(err) => {
            assert_eq!(error_name(&err), "org.freedesktop.DBus.Error.UnknownObject");
            Vec::new()
        }
    }
}

/// The session record's paths.
fn recorded(dirs: &Dirs) -> Vec<String> {
    std::fs::read_to_string(dirs.session_record())
        .unwrap()
        .lines()
        .filter(|line| !line.starts_with('#'))
        .map(str::to_owned)
        .collect()
}

async fn owner_of(client: &Connection, name: &'static str) -> Option<String> {
    let bus = fdo::DBusProxy::new(client).await.unwrap();
    bus.get_name_owner(name.try_into().unwrap())
        .await
        .ok()
        .map(|owner| owner.to_string())
}

#[tokio::test]
async fn the_name_is_claimed_before_ready() {
    let bus = PrivateBus::start();
    let client = bus.connect().await;
    let mut portal = TestPortal::new(&bus, config(None)).await;
    portal.start().await;
    let unique = portal.core.connection().unique_name().unwrap().to_string();
    assert_eq!(owner_of(&client, BUS_NAME).await, Some(unique));

    portal.stop();
    assert_eq!(portal.exit().await, Exit::Normal);
    assert!(matches!(portal.media.command().await, MediaCommand::Shutdown));
}

/// A name that stays taken through the retries belongs to another live instance: exit 3,
/// without `ready` and without touching that instance's session record.
#[tokio::test]
async fn a_name_that_stays_taken_is_exit_3() {
    let bus = PrivateBus::start();
    let holder = bus.connect().await;
    holder.request_name(BUS_NAME).await.unwrap();
    let dirs = Dirs::new();
    let record = dirs.session_record();
    std::fs::create_dir_all(record.parent().unwrap()).unwrap();
    std::fs::write(&record, format!("{SESSION}\n")).unwrap();
    let mut signals = closed_signals(&holder).await;

    let mut portal = TestPortal::new(&bus, config(Some(record.parent().unwrap().into()))).await;
    let started = Instant::now();
    portal.run();
    assert_eq!(portal.exit().await, Exit::NameTaken);
    assert!(
        started.elapsed() >= Duration::from_secs(2),
        "gave up after {:?}",
        started.elapsed()
    );
    assert!(
        matches!(portal.media.command().await, MediaCommand::Shutdown),
        "no Ready"
    );
    assert_eq!(std::fs::read_to_string(&record).unwrap(), format!("{SESSION}\n"));
    no_closed(&mut signals).await;
}

/// A previous instance that is still exiting frees the name during the retries.
#[tokio::test]
async fn a_name_freed_during_the_retries_is_claimed() {
    let bus = PrivateBus::start();
    let holder = bus.connect().await;
    holder.request_name(BUS_NAME).await.unwrap();
    let mut portal = TestPortal::new(&bus, config(None)).await;
    portal.run();
    tokio::time::sleep(Duration::from_millis(700)).await;
    assert!(portal.media.try_command().is_none(), "ready while the name was taken");
    holder.release_name(BUS_NAME).await.unwrap();
    portal.ready().await;
    let unique = portal.core.connection().unique_name().unwrap().to_string();
    assert_eq!(owner_of(&holder, BUS_NAME).await, Some(unique));
}

#[tokio::test]
async fn request_close_cancels_the_method_with_response_1() {
    let bus = PrivateBus::start();
    let client = bus.connect().await;
    let (mut portal, mut requests) = portal_with_test_interface(&bus, config(None)).await;
    portal.start().await;

    let pending = {
        let client = client.clone();
        tokio::spawn(async move {
            call::<_, (u32, Results)>(&client, PORTAL_PATH, TEST_INTERFACE, "Wait", &(path(HANDLE), path("/"))).await
        })
    };
    assert_eq!(within("the request", requests.recv()).await.unwrap(), HANDLE);
    call_on(&client, HANDLE, request::INTERFACE, "Close").await.unwrap();
    let (response, results) = within("the reply", pending).await.unwrap().unwrap();
    assert_eq!((response, results.len()), (1, 0));

    // The method removed its Request object when it returned.
    let err = call_on(&client, HANDLE, request::INTERFACE, "Close").await.unwrap_err();
    assert_eq!(error_name(&err), "org.freedesktop.DBus.Error.UnknownObject");
}

/// A method that returns removes its Request object, also when it just drops the guard, and
/// reads its options leniently.
#[tokio::test]
async fn options_are_read_leniently_and_the_request_goes_away() {
    let bus = PrivateBus::start();
    let client = bus.connect().await;
    let (mut portal, _requests) = portal_with_test_interface(&bus, config(None)).await;
    portal.start().await;

    let filters = vec![("Images".to_owned(), vec![(0u32, "*.png".to_owned())])];
    let options: HashMap<&str, Value> = HashMap::from([
        ("number", Value::from(7u32)),
        // The wrong type: ignored, not an error.
        ("text", Value::from(3u32)),
        ("filters", Value::from(filters)),
        ("unknown", Value::from("ignored")),
    ]);
    let (response, results): (u32, Results) =
        call(&client, PORTAL_PATH, TEST_INTERFACE, "Echo", &(path(HANDLE), options))
            .await
            .unwrap();
    assert_eq!(response, 0);
    assert_eq!(u32::try_from(&results["number"]), Ok(7));
    assert!(!results.contains_key("text"));
    assert_eq!(u32::try_from(&results["filters"]), Ok(1));

    // The dropped guard removes the object on a task of its own.
    let deadline = Instant::now() + PATIENCE;
    loop {
        let err = call_on(&client, HANDLE, request::INTERFACE, "Close").await.unwrap_err();
        if error_name(&err) == "org.freedesktop.DBus.Error.UnknownObject" {
            break;
        }
        assert!(Instant::now() < deadline, "the request object stayed: {err}");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// `Session.Close` from the frontend answers at once, releases the session (its casts stop),
/// removes the object and the record entry, and emits no `Closed`: the frontend asked.
#[tokio::test]
async fn session_close_answers_at_once_and_releases_the_session() {
    let bus = PrivateBus::start();
    let client = bus.connect().await;
    let dirs = Dirs::new();
    let config = config(Some(dirs.session_record().parent().unwrap().into()));
    let (mut portal, _requests) = portal_with_test_interface(&bus, config).await;
    portal.start().await;
    let mut signals = closed_signals(&client).await;

    assert_eq!(create_session(&client, HANDLE, SESSION).await.unwrap().0, 0);
    assert_eq!(session_version(&client, SESSION).await.unwrap(), 1);
    assert_eq!(recorded(&dirs), [SESSION]);
    assert_eq!(
        portal.core.sessions().app_id(SESSION).as_deref(),
        Some("org.example.App")
    );
    // The creating request is gone.
    let err = call_on(&client, HANDLE, request::INTERFACE, "Close").await.unwrap_err();
    assert_eq!(error_name(&err), "org.freedesktop.DBus.Error.UnknownObject");

    let started = Instant::now();
    call_on(&client, SESSION, session::INTERFACE, "Close").await.unwrap();
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "Close took {:?}",
        started.elapsed()
    );
    match portal.media.command().await {
        MediaCommand::StopCasts { session } => assert_eq!(&*session, SESSION),
        command => panic!("expected StopCasts, got {command:?}"),
    }
    let deadline = Instant::now() + PATIENCE;
    while session_version(&client, SESSION).await.is_ok() {
        assert!(Instant::now() < deadline, "the session object stayed");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(portal.core.sessions().is_empty());
    assert_eq!(recorded(&dirs), Vec::<String>::new());
    no_closed(&mut signals).await;

    // A second session at the same handle is fine now; one at a taken handle is not.
    assert_eq!(create_session(&client, "/r/2", SESSION).await.unwrap().0, 0);
    let err = create_session(&client, "/r/3", SESSION).await.unwrap_err();
    assert_eq!(error_name(&err), "org.freedesktop.DBus.Error.InvalidArgs");
    assert_eq!(portal.core.sessions().len(), 1);
}

/// A session the portal ends itself emits `Closed`, and cancels the requests of the session.
#[tokio::test]
async fn the_portal_ending_a_session_emits_closed_and_cancels_its_requests() {
    let bus = PrivateBus::start();
    let client = bus.connect().await;
    let (mut portal, mut requests) = portal_with_test_interface(&bus, config(None)).await;
    portal.start().await;
    let mut signals = closed_signals(&client).await;

    create_session(&client, "/r/1", SESSION).await.unwrap();
    let pending = {
        let client = client.clone();
        tokio::spawn(async move {
            call::<_, (u32, Results)>(
                &client,
                PORTAL_PATH,
                TEST_INTERFACE,
                "Wait",
                &(path(HANDLE), path(SESSION)),
            )
            .await
        })
    };
    within("the request", requests.recv()).await.unwrap();

    portal.core.close_session(SESSION, true).await;
    assert_eq!(next_closed(&mut signals).await, SESSION);
    let (response, _) = within("the reply", pending).await.unwrap().unwrap();
    assert_eq!(response, 1, "the session's request was not cancelled");
    assert!(matches!(portal.media.command().await, MediaCommand::StopCasts { .. }));
    let err = session_version(&client, SESSION).await.unwrap_err();
    assert_eq!(error_name(&err), "org.freedesktop.DBus.Error.UnknownObject");

    // Closing it again, from either side, does nothing.
    portal.core.close_session(SESSION, true).await;
    no_closed(&mut signals).await;
    assert!(portal.media.try_command().is_none());
}

/// Only the owner of org.freedesktop.portal.Desktop may call: the portal methods and the
/// Request and Session objects alike.
#[tokio::test]
async fn only_the_frontend_may_call() {
    let bus = PrivateBus::start();
    let stranger = bus.connect().await;
    let frontend = bus.connect().await;
    let config = dbus::Config {
        allow_any_sender: false,
        ..config(None)
    };
    let (mut portal, mut requests) = portal_with_test_interface(&bus, config).await;
    portal.start().await;
    let denied = "org.freedesktop.DBus.Error.AccessDenied";
    // The stranger is also the application whose sessions the frontend opens.
    let first = session_of(&stranger, "s1");
    let second = session_of(&stranger, "s2");

    // No frontend yet: nobody may call.
    let err = create_session(&frontend, "/r/1", &first).await.unwrap_err();
    assert_eq!(error_name(&err), denied);

    frontend
        .request_name_with_flags("org.freedesktop.portal.Desktop", RequestNameFlags::DoNotQueue.into())
        .await
        .unwrap();
    // The portal follows the owner through NameOwnerChanged.
    let deadline = Instant::now() + PATIENCE;
    while let Err(err) = create_session(&frontend, "/r/1", &first).await {
        assert_eq!(error_name(&err), denied);
        assert!(Instant::now() < deadline, "the frontend stayed refused");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(portal.core.sessions().contains(&first));

    // Others still may not: not the methods, not the frontend's sessions and requests.
    let err = create_session(&stranger, "/r/2", &second).await.unwrap_err();
    assert_eq!(error_name(&err), denied);
    let err = call_on(&stranger, &first, session::INTERFACE, "Close")
        .await
        .unwrap_err();
    assert_eq!(error_name(&err), denied);
    let pending = {
        let frontend = frontend.clone();
        tokio::spawn(async move {
            call::<_, (u32, Results)>(
                &frontend,
                PORTAL_PATH,
                TEST_INTERFACE,
                "Wait",
                &(path(HANDLE), path("/")),
            )
            .await
        })
    };
    within("the request", requests.recv()).await.unwrap();
    let err = call_on(&stranger, HANDLE, request::INTERFACE, "Close")
        .await
        .unwrap_err();
    assert_eq!(error_name(&err), denied);
    assert!(portal.core.sessions().contains(&first));
    assert!(!pending.is_finished());
    // Property reads are not checked.
    assert_eq!(session_version(&stranger, &first).await.unwrap(), 1);

    call_on(&frontend, HANDLE, request::INTERFACE, "Close").await.unwrap();
    assert_eq!(within("the reply", pending).await.unwrap().unwrap().0, 1);

    // Once the frontend is gone, its unique name is refused too.
    frontend.release_name("org.freedesktop.portal.Desktop").await.unwrap();
    let deadline = Instant::now() + PATIENCE;
    while create_session(&frontend, "/r/3", &second).await.is_ok() {
        portal.core.close_session(&second, false).await;
        assert!(Instant::now() < deadline, "the old frontend stayed allowed");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// A frontend that goes away (it crashed, or systemd restarted it) leaves sessions nobody can
/// close: the next frontend knows none of them, and their applications kept the PipeWire
/// connection the old one handed over. So the portal closes every session when the frontend's
/// name loses its owner or changes it: pending requests are cancelled (a picker closes, starting
/// casts stop) and the casts stop. No `Closed`: nobody would forward it.
#[tokio::test]
async fn the_frontends_sessions_close_when_it_goes_away() {
    let bus = PrivateBus::start();
    let app = bus.connect().await;
    let watcher = bus.connect().await;
    let mut signals = closed_signals(&watcher).await;
    let config = dbus::Config {
        allow_any_sender: false,
        ..config(None)
    };
    let (mut portal, mut requests) = portal_with_test_interface(&bus, config).await;
    portal.start().await;
    let first = session_of(&app, "s1");
    let second = session_of(&app, "s2");

    // The frontend dies with a session open and a request of it pending.
    let frontend = bus.connect().await;
    become_frontend(&frontend).await;
    let deadline = Instant::now() + PATIENCE;
    while create_session(&frontend, "/r/1", &first).await.is_err() {
        assert!(Instant::now() < deadline, "the frontend stayed refused");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let _pending = wait_on(&frontend, HANDLE, &first);
    within("the request", requests.recv()).await.unwrap();
    frontend.close().await.unwrap();
    match portal.media.command().await {
        MediaCommand::StopCasts { session } => assert_eq!(&*session, first),
        command => panic!("expected StopCasts, got {command:?}"),
    }
    let deadline = Instant::now() + PATIENCE;
    loop {
        let err = call_on(&watcher, HANDLE, request::INTERFACE, "Close")
            .await
            .unwrap_err();
        if error_name(&err) == "org.freedesktop.DBus.Error.UnknownObject" {
            break;
        }
        assert!(Instant::now() < deadline, "the pending request stayed: {err}");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(portal.core.sessions().is_empty());
    let err = session_version(&watcher, &first).await.unwrap_err();
    assert_eq!(error_name(&err), "org.freedesktop.DBus.Error.UnknownObject");

    // A new frontend opens a session, then another replaces it.
    let restarted = bus.connect().await;
    become_frontend(&restarted).await;
    let deadline = Instant::now() + PATIENCE;
    while create_session(&restarted, "/r/2", &second).await.is_err() {
        assert!(Instant::now() < deadline, "the new frontend stayed refused");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let replacement = bus.connect().await;
    become_frontend(&replacement).await;
    match portal.media.command().await {
        MediaCommand::StopCasts { session } => assert_eq!(&*session, second),
        command => panic!("expected StopCasts, got {command:?}"),
    }
    assert!(portal.core.sessions().is_empty());
    no_closed(&mut signals).await;
}

/// The frontend closes a session as soon as its application leaves the bus, even while
/// CreateSession is still running: that Close comes before the Session object exists, and finds
/// nothing. So once the object is served, the portal asks whether the application the session
/// path names is still there: it is not, so the session is closed again and CreateSession
/// fails, rather than leaving the session open until the portal exits.
#[tokio::test]
async fn a_session_whose_application_left_during_create_session_is_closed() {
    let bus = PrivateBus::start();
    let frontend = bus.connect().await;
    become_frontend(&frontend).await;
    let config = dbus::Config {
        allow_any_sender: false,
        ..config(None)
    };
    let (mut portal, _requests) = portal_with_test_interface(&bus, config).await;
    portal.start().await;
    let app = bus.connect().await;
    let app_name = app.unique_name().unwrap().to_owned();
    let session = session_of(&app, "s1");
    app.close().await.unwrap();
    let bus_proxy = fdo::DBusProxy::new(&frontend).await.unwrap();
    let deadline = Instant::now() + PATIENCE;
    while bus_proxy.name_has_owner(app_name.as_ref().into()).await.unwrap() {
        assert!(Instant::now() < deadline, "the application stayed on the bus");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    // CreateSession and, right behind it, the Close the application's leaving caused.
    let create = zbus::Message::method_call(PORTAL_PATH, "CreateSession")
        .unwrap()
        .destination(BUS_NAME)
        .unwrap()
        .interface(TEST_INTERFACE)
        .unwrap()
        .build(&(path(HANDLE), path(&session), "org.example.App"))
        .unwrap();
    let close = zbus::Message::method_call(session.as_str(), "Close")
        .unwrap()
        .destination(BUS_NAME)
        .unwrap()
        .interface(session::INTERFACE)
        .unwrap()
        .build(&())
        .unwrap();
    let serial = create.primary_header().serial_num();
    let mut replies = zbus::MessageStream::from(&frontend);
    frontend.send(&create).await.unwrap();
    frontend.send(&close).await.unwrap();
    let created = loop {
        let reply = within("the reply of CreateSession", replies.next())
            .await
            .unwrap()
            .unwrap();
        if reply.header().reply_serial() == Some(serial) {
            break reply;
        }
    };
    assert_eq!(created.message_type(), zbus::message::Type::Error, "{created:?}");
    match portal.media.command().await {
        MediaCommand::StopCasts { session: stopped } => assert_eq!(&*stopped, session),
        command => panic!("expected StopCasts, got {command:?}"),
    }
    assert!(portal.core.sessions().is_empty());
    let err = session_version(&frontend, &session).await.unwrap_err();
    assert_eq!(error_name(&err), "org.freedesktop.DBus.Error.UnknownObject");
}

/// Every application that calls the portal gets nodes of its own on the way to its objects
/// (`…/request/SENDER`, `…/session/SENDER`). They go with its last object, so that the tree does
/// not grow with every application that ever called; a node with a live object below it stays,
/// whatever was above that object.
#[tokio::test]
async fn nodes_go_with_the_last_object_below_them() {
    let bus = PrivateBus::start();
    let client = bus.connect().await;
    let (mut portal, _requests) = portal_with_test_interface(&bus, config(None)).await;
    portal.start().await;
    let requests = format!("{PORTAL_PATH}/request");
    let sessions = format!("{PORTAL_PATH}/session");

    for sender in 0..20 {
        let session = format!("{sessions}/1_{sender}/s");
        let handle = format!("{requests}/1_{sender}/t");
        assert_eq!(create_session(&client, &handle, &session).await.unwrap().0, 0);
        call_on(&client, &session, session::INTERFACE, "Close").await.unwrap();
        assert!(matches!(portal.media.command().await, MediaCommand::StopCasts { .. }));
    }
    let deadline = Instant::now() + PATIENCE;
    while !(nodes_below(&client, &requests).await.is_empty() && nodes_below(&client, &sessions).await.is_empty()) {
        assert!(
            Instant::now() < deadline,
            "nodes stayed: {:?} {:?}",
            nodes_below(&client, &requests).await,
            nodes_below(&client, &sessions).await
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    // Two sessions of one application, one nested below the other: each outlives the other.
    let outer = format!("{sessions}/1_7/s");
    let inner = format!("{outer}/nested");
    create_session(&client, "/r/1", &outer).await.unwrap();
    create_session(&client, "/r/2", &inner).await.unwrap();
    portal.core.close_session(&outer, false).await;
    assert_eq!(session_version(&client, &inner).await.unwrap(), 1);
    assert_eq!(nodes_below(&client, &sessions).await, ["1_7", "s", "nested"]);
    create_session(&client, "/r/3", &outer).await.unwrap();
    portal.core.close_session(&inner, false).await;
    assert_eq!(session_version(&client, &outer).await.unwrap(), 1);
    portal.core.close_session(&outer, false).await;
    assert!(nodes_below(&client, &sessions).await.is_empty());
    assert!(nodes_below(&client, "/r").await.is_empty());
    assert!(portal.core.sessions().is_empty());
}

/// Sessions a crashed instance recorded get `Closed` once the name is claimed, before `ready`;
/// the record then lists only live sessions.
#[tokio::test]
async fn stale_sessions_are_closed_after_the_claim() {
    let bus = PrivateBus::start();
    let client = bus.connect().await;
    let dirs = Dirs::new();
    let record = dirs.session_record();
    std::fs::create_dir_all(record.parent().unwrap()).unwrap();
    std::fs::write(&record, format!("{SESSION}\nnot a path\n{OTHER_SESSION}\n")).unwrap();
    let mut signals = closed_signals(&client).await;

    let (mut portal, _requests) = portal_with_test_interface(&bus, config(Some(record.parent().unwrap().into()))).await;
    portal.start().await;
    let mut closed = vec![next_closed(&mut signals).await, next_closed(&mut signals).await];
    closed.sort();
    assert_eq!(closed, [SESSION, OTHER_SESSION]);
    no_closed(&mut signals).await;
    assert_eq!(recorded(&dirs), Vec::<String>::new());

    create_session(&client, "/r/1", OTHER_SESSION).await.unwrap();
    assert_eq!(recorded(&dirs), [OTHER_SESSION]);
}

/// When Skarn closes the connection, every session gets `Closed`, the media thread is told to
/// shut down, the record goes away and the portal exits normally.
#[tokio::test]
async fn skarn_leaving_closes_every_session() {
    let bus = PrivateBus::start();
    let client = bus.connect().await;
    let dirs = Dirs::new();
    let config = config(Some(dirs.session_record().parent().unwrap().into()));
    let (mut portal, _requests) = portal_with_test_interface(&bus, config).await;
    portal.start().await;
    let mut signals = closed_signals(&client).await;
    create_session(&client, "/r/1", SESSION).await.unwrap();
    create_session(&client, "/r/2", OTHER_SESSION).await.unwrap();
    assert_eq!(recorded(&dirs), [SESSION, OTHER_SESSION]);

    portal.media.emit(MediaEvent::Disconnected);
    assert_eq!(portal.exit().await, Exit::Normal);
    let mut closed = vec![next_closed(&mut signals).await, next_closed(&mut signals).await];
    closed.sort();
    assert_eq!(closed, [SESSION, OTHER_SESSION]);
    for _ in 0..2 {
        assert!(matches!(portal.media.command().await, MediaCommand::StopCasts { .. }));
    }
    assert!(matches!(portal.media.command().await, MediaCommand::Shutdown));
    assert!(!dirs.session_record().exists());
}

/// SIGTERM (the D-Bus side's `stop`) closes every session with `Closed`, stops what they hold,
/// tells the media thread to shut down and removes the record; the portal exits normally. A
/// CreateSession that comes while it shuts down, or after, is refused: nothing would close that
/// session, and the record, gone, would not name it.
#[tokio::test]
async fn a_signal_closes_every_session_and_opens_none_after() {
    let bus = PrivateBus::start();
    let client = bus.connect().await;
    let dirs = Dirs::new();
    let config = config(Some(dirs.session_record().parent().unwrap().into()));
    let (mut portal, _requests) = portal_with_test_interface(&bus, config).await;
    portal.start().await;
    let mut signals = closed_signals(&client).await;
    create_session(&client, "/r/1", SESSION).await.unwrap();
    create_session(&client, "/r/2", OTHER_SESSION).await.unwrap();

    portal.stop();
    assert_eq!(portal.exit().await, Exit::Normal);
    let mut closed = vec![next_closed(&mut signals).await, next_closed(&mut signals).await];
    closed.sort();
    assert_eq!(closed, [SESSION, OTHER_SESSION]);
    for _ in 0..2 {
        assert!(matches!(portal.media.command().await, MediaCommand::StopCasts { .. }));
    }
    assert!(matches!(portal.media.command().await, MediaCommand::Shutdown));
    assert!(!dirs.session_record().exists());

    let third = "/org/freedesktop/portal/desktop/session/1_42/s3";
    let err = create_session(&client, "/r/3", third).await.unwrap_err();
    assert_eq!(error_name(&err), "org.freedesktop.DBus.Error.Failed");
    assert!(portal.core.sessions().is_empty());
    assert!(!dirs.session_record().exists());
    no_closed(&mut signals).await;
}

#[tokio::test]
async fn a_failed_media_thread_is_fatal() {
    let bus = PrivateBus::start();
    let mut portal = TestPortal::new(&bus, config(None)).await;
    portal.start().await;
    // An environment batch goes to the (private) bus, and does not end the portal.
    portal
        .media
        .emit(MediaEvent::Environment(vec![("DISPLAY".into(), ":0".into())]));
    portal
        .media
        .emit(MediaEvent::Fatal("the Wayland connection failed".into()));
    assert_eq!(portal.exit().await, Exit::Fatal);
}

/// Losing the session bus while serving is exit 1, which Skarn restarts: the bus may come back.
#[tokio::test]
async fn losing_the_session_bus_is_fatal() {
    let bus = PrivateBus::start();
    let mut portal = TestPortal::new(&bus, config(None)).await;
    portal.start().await;
    drop(bus);
    assert_eq!(portal.exit().await, Exit::Fatal);
}

/// The binary, started as Skarn starts it, with a stale record and a private bus: it closes the
/// stale session, owns the name, and exits 0 on SIGTERM, removing its record.
#[tokio::test]
async fn the_binary_serves_until_sigterm() {
    serve_until(&[rustix::process::Signal::TERM]).await;
}

/// SIGHUP ends the binary as SIGTERM does: logind sends it right after SIGTERM when it stops the
/// session (session scopes have `SendSIGHUP=yes`), and a portal it killed would leave its
/// sessions unclosed and its record behind.
#[tokio::test]
async fn the_binary_ends_on_sighup_as_on_sigterm() {
    use rustix::process::Signal;
    serve_until(&[Signal::HUP]).await;
    serve_until(&[Signal::TERM, Signal::HUP]).await;
}

/// Runs the binary as [`the_binary_serves_until_sigterm`] describes until it has closed the
/// stale session and owns the name, then sends it the `ending` signals, one right after the
/// other, and checks that it exits 0 without its record.
async fn serve_until(ending: &[rustix::process::Signal]) {
    let bus = PrivateBus::start();
    let client = bus.connect().await;
    let dirs = Dirs::new();
    let record = dirs.session_record();
    std::fs::create_dir_all(record.parent().unwrap()).unwrap();
    std::fs::write(&record, format!("{SESSION}\n")).unwrap();
    let mut signals = closed_signals(&client).await;

    let (skarn, portal_end) = FakeSkarn::new();
    let mut child = portal(&dirs)
        .env("WAYLAND_SOCKET", "0")
        .env("DBUS_SESSION_BUS_ADDRESS", bus.address())
        .env("SKARN_PORTAL_LOG", "off")
        .stdin(std::process::Stdio::from(portal_end))
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let answered = tokio::task::spawn_blocking(move || skarn.wait_bound().map(|()| skarn));
    let _skarn = within("the portal's bind", answered).await.unwrap().unwrap();

    assert_eq!(next_closed(&mut signals).await, SESSION);
    let deadline = Instant::now() + PATIENCE;
    while owner_of(&client, BUS_NAME).await.is_none() {
        assert!(Instant::now() < deadline, "the portal did not claim its name");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    for &signal in ending {
        rustix::process::kill_process(rustix::process::Pid::from_child(&child), signal).unwrap();
    }
    let status = wait_exit(&mut child).await;
    assert_eq!(
        status.code(),
        Some(0),
        "{status} after {ending:?}; stderr:\n{}",
        stderr_of(&mut child)
    );
    assert!(!record.exists(), "the record stayed");
}

/// The binary exits 3 when another instance keeps the name, and leaves that instance's record.
#[tokio::test]
async fn the_binary_exits_3_when_the_name_stays_taken() {
    let bus = PrivateBus::start();
    let holder = bus.connect().await;
    holder.request_name(BUS_NAME).await.unwrap();
    let dirs = Dirs::new();
    let record = dirs.session_record();
    std::fs::create_dir_all(record.parent().unwrap()).unwrap();
    std::fs::write(&record, format!("{SESSION}\n")).unwrap();

    let (skarn, portal_end) = FakeSkarn::new();
    let mut child = portal(&dirs)
        .env("WAYLAND_SOCKET", "0")
        .env("DBUS_SESSION_BUS_ADDRESS", bus.address())
        .env("SKARN_PORTAL_LOG", "off")
        .stdin(std::process::Stdio::from(portal_end))
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let answered = tokio::task::spawn_blocking(move || skarn.wait_bound().map(|()| skarn));
    let _skarn = within("the portal's bind", answered).await.unwrap().unwrap();

    let status = wait_exit(&mut child).await;
    assert_eq!(status.code(), Some(3), "stderr:\n{}", stderr_of(&mut child));
    assert_eq!(std::fs::read_to_string(&record).unwrap(), format!("{SESSION}\n"));
}

/// Without a session bus the binary exits 2, which Skarn does not restart.
#[tokio::test]
async fn the_binary_exits_2_without_a_session_bus() {
    let dirs = Dirs::new();
    let (skarn, portal_end) = FakeSkarn::new();
    let mut child = portal(&dirs)
        .env("WAYLAND_SOCKET", "0")
        .env("SKARN_PORTAL_LOG", "off")
        .stdin(std::process::Stdio::from(portal_end))
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let answered = tokio::task::spawn_blocking(move || skarn.wait_bound().map(|()| skarn));
    let _skarn = within("the portal's bind", answered).await.unwrap().unwrap();
    let status = wait_exit(&mut child).await;
    assert_eq!(status.code(), Some(2), "stderr:\n{}", stderr_of(&mut child));
}
