//! GlobalShortcuts on a private bus, against the fake Skarn.
//!
//! First the media thread's side of `skarn_portal_v1` (`common/skarn.rs`): a grab is answered
//! once, reports presses and releases in milliseconds and can be taken back; a shortcuts dialog
//! is described row by row and brings the user's assignments, or how it was cancelled; without
//! the manager there are neither. Then the portal binary as Skarn starts it (03 §15.2): the
//! interface's version; new shortcuts bound through Skarn's dialog, then grabbed, and stored
//! (0600) with their descriptions; known ones bound without asking, one grab shared by two
//! sessions, whose presses reach both, released with the last session; the assignments across a
//! restart of the portal and ListShortcuts of a session that bound nothing; each way the dialog
//! ends; a Skarn without the shortcuts capability; refused triggers listed without a
//! description and kept in the store, and a grab taken back by a configuration reload
//! (`ShortcutsChanged`); ConfigureShortcuts swapping two triggers (released before registered,
//! C6) and telling every session; an answer later than a second; and an edit of the store by
//! hand. Then the D-Bus side against the fake media thread, with a store of the test's own: an
//! application that asks again right after its user dismissed the dialog is not asked for a
//! while, and a shortcut held down when its grab goes is deactivated by the portal. Last,
//! ignored by default since it needs the installed xdg-desktop-portal, the example
//! client through the real frontend, routed by the data files of `data/`.
//!
//! Nothing reaches the desktop's session bus, compositor or configuration.

mod common;

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read};
use std::os::fd::OwnedFd;
use std::process::{Child, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc::Receiver;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use common::skarn::{self, DialogAnswer, GrabState, NOT_A_GPU, Setup};
use common::*;
use futures_util::StreamExt;
use skarn_protocols::portal::v1::server::skarn_portal_manager_v1::Capability;
use skarn_protocols::portal::v1::server::skarn_shortcuts_dialog_v1::CancelReason;
use tokio::sync::oneshot;
use wayland_client::Connection as WaylandConnection;
use xdg_desktop_portal_skarn::dbus::options::Results;
use xdg_desktop_portal_skarn::dbus::{self, BUS_NAME, PORTAL_PATH, request, session};
use xdg_desktop_portal_skarn::media::api::{
    self, Assignment, Capabilities, DialogMode, MediaCommand, MediaEvent, MediaEvents, MediaHandle, Registration,
    RejectReason, ShortcutKey, ShortcutRow, ShortcutsDialogOutcome, ShortcutsDialogRequest,
};
use xdg_desktop_portal_skarn::media::{Ended, Media};
use xdg_desktop_portal_skarn::shortcuts::INTERFACE;
use xdg_desktop_portal_skarn::shortcuts::store::{self, Assignments};
use zbus::message::Type;
use zbus::zvariant::{OwnedObjectPath, OwnedValue, Value};
use zbus::{Connection, MatchRule, MessageStream};

const APP: &str = "com.obsproject.Studio";
const SESSION: &str = "/org/freedesktop/portal/desktop/session/1_42/s1";
const OTHER_SESSION: &str = "/org/freedesktop/portal/desktop/session/1_42/s2";

/// Waits until `done` holds, without blocking the runtime.
async fn until(what: &str, done: impl Fn() -> bool) {
    let deadline = Instant::now() + PATIENCE;
    while !done() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/*
 * The media thread against the fake Skarn
 */

/// The fake Skarn with `setup`, and the media thread on its socket.
struct MediaRun {
    skarn: FakeSkarn,
    media: MediaHandle,
    events: MediaEvents,
    thread: Option<JoinHandle<Result<(), Ended>>>,
}

impl MediaRun {
    fn start(setup: Setup) -> MediaRun {
        let (skarn, portal_end) = FakeSkarn::start(setup);
        let (media, events, end) = api::channels();
        // The media side is not Send: it is made on its thread, as media::spawn makes it.
        let thread = std::thread::spawn(move || {
            let media = Media::connect(WaylandConnection::from_socket(portal_end).unwrap(), end.events)?;
            media.run(end.commands)
        });
        MediaRun {
            skarn,
            media,
            events,
            thread: Some(thread),
        }
    }

    /// Asks for a grab of shortcut `id` of [`APP`] and waits for Skarn's first answer.
    fn register(&self, id: &str, trigger: &str) -> Registration {
        let (reply, answer) = oneshot::channel();
        self.media
            .send(MediaCommand::RegisterShortcut {
                key: key(id),
                trigger: trigger.into(),
                reply,
            })
            .unwrap();
        answer.blocking_recv().expect("the media thread dropped the reply")
    }

    /// Shows dialog `id` for `req`; returns where its answer arrives.
    fn dialog(&self, id: u64, req: ShortcutsDialogRequest) -> oneshot::Receiver<ShortcutsDialogOutcome> {
        let (reply, answer) = oneshot::channel();
        self.media
            .send(MediaCommand::ShortcutsDialog { id, req, reply })
            .unwrap();
        answer
    }

    /// The next event of the media thread but the environment batches.
    fn event(&mut self) -> MediaEvent {
        let deadline = Instant::now() + PATIENCE;
        loop {
            match self.events.try_recv() {
                Ok(MediaEvent::Environment(_)) => continue,
                Ok(event) => return event,
                Err(_) => {}
            }
            assert!(Instant::now() < deadline, "no media event");
            std::thread::sleep(Duration::from_millis(5));
        }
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

fn key(id: &str) -> ShortcutKey {
    ShortcutKey {
        app_id: APP.into(),
        shortcut_id: id.into(),
    }
}

/// Skarn with the shortcuts capability.
fn shortcuts_setup() -> Setup {
    Setup {
        capabilities: Capability::Shortcuts,
        // The portal in a process of its own must not allocate on this machine's GPU.
        dmabuf_device: NOT_A_GPU,
        ..Setup::default()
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

/// A grab is answered once with Skarn's canonical trigger, reports presses and releases with
/// their monotonic time in milliseconds (and the activation token when there is one), and is
/// taken back by a configuration reload; a refused grab is refused with Skarn's reason, and a
/// released one is destroyed.
#[test]
fn grabs_are_answered_and_report_their_presses() {
    let mut run = MediaRun::start(shortcuts_setup());
    assert_eq!(
        run.register("record", "LOGO+SHIFT+r"),
        Registration::Registered {
            trigger: "Super+Shift+r".into(),
            trigger_description: "Super+Shift+R".into(),
        }
    );
    assert_eq!(
        run.skarn.count(&format!("register_shortcut {APP} record LOGO+SHIFT+r")),
        1
    );
    // The seconds do not fit in 32 bits.
    let long_ago = Duration::from_secs((1 << 32) + 7) + Duration::from_millis(250);
    run.skarn
        .with(move |skarn, _| skarn.press(APP, "record", long_ago, Some("token-1")));
    match run.event() {
        MediaEvent::ShortcutActivated {
            key: pressed,
            time_ms,
            activation_token,
        } => {
            assert_eq!(pressed, key("record"));
            assert_eq!(time_ms, ((1 << 32) + 7) * 1000 + 250);
            assert_eq!(activation_token.as_deref(), Some("token-1"));
        }
        event => panic!("expected the activation, got {event:?}"),
    }
    run.skarn
        .with(|skarn, _| skarn.release(APP, "record", Duration::from_millis(12_345)));
    match run.event() {
        MediaEvent::ShortcutDeactivated { key: released, time_ms } => {
            assert_eq!((released, time_ms), (key("record"), 12_345));
        }
        event => panic!("expected the deactivation, got {event:?}"),
    }

    // A reload gives the trigger to Skarn: the grab is taken back and gone.
    run.skarn.with(|skarn, _| skarn.reserve("Super+Shift+r"));
    match run.event() {
        MediaEvent::ShortcutRejected { key: taken, reason } => {
            assert_eq!((taken, reason), (key("record"), RejectReason::Reserved));
        }
        event => panic!("expected the rejection, got {event:?}"),
    }
    wait_count(&run.skarn, &format!("skarn_shortcut_v1.destroy {APP} record"), 1);

    assert_eq!(
        run.register("keylog", "SHIFT+a"),
        Registration::Rejected(RejectReason::Unsafe)
    );
    assert_eq!(
        run.register("record", "Super+Shift+r"),
        Registration::Rejected(RejectReason::Reserved)
    );
    assert_eq!(
        run.register("talk", "CTRL+ALT+t"),
        Registration::Registered {
            trigger: "Ctrl+Alt+t".into(),
            trigger_description: "Ctrl+Alt+T".into(),
        }
    );
    run.media
        .send(MediaCommand::UnregisterShortcut { key: key("talk") })
        .unwrap();
    wait_count(&run.skarn, &format!("skarn_shortcut_v1.destroy {APP} talk"), 1);
    // A request that would not fit in a Wayland message is refused, not sent.
    assert_eq!(
        run.register(&"x".repeat(3000), &format!("CTRL+{}", "y".repeat(1500))),
        Registration::Rejected(RejectReason::Invalid)
    );
    assert_eq!(run.skarn.count("disconnected"), 0);
}

/// Rows as the D-Bus side describes them.
fn row(id: &str, preferred: Option<&str>, current: Option<&str>, new: bool) -> ShortcutRow {
    ShortcutRow {
        id: id.into(),
        description: format!("Do {id}"),
        preferred_trigger: preferred.map(str::to_owned),
        current_trigger: current.map(str::to_owned),
        new,
    }
}

fn dialog_request(mode: DialogMode, rows: Vec<ShortcutRow>) -> ShortcutsDialogRequest {
    ShortcutsDialogRequest {
        app_id: APP.into(),
        app_name: String::new(),
        parent_window: "x11:2a".into(),
        mode,
        rows,
    }
}

/// A dialog is described row by row and shown; the user's assignments come back, one per row;
/// a dialog closed by the D-Bus side is destroyed without an answer; one dismissed or
/// unavailable says so. Strings too long for a request are cut or left out, and the connection
/// survives.
#[test]
fn dialogs_bring_the_users_assignments() {
    let run = MediaRun::start(shortcuts_setup());
    run.skarn
        .with(|skarn, _| skarn.dialog_answer = DialogAnswer::Confirm(vec![("talk".into(), "CTRL+ALT+t".into())]));
    let rows = vec![
        row("record", Some("Super+Shift+r"), None, true),
        row("talk", None, None, true),
        row("mute", None, Some("Ctrl+Alt+m"), false),
    ];
    let outcome = run.dialog(1, dialog_request(DialogMode::Bind, rows)).blocking_recv();
    let assigned = |id: &str, trigger: &str, description: &str| Assignment {
        id: id.into(),
        trigger: trigger.into(),
        trigger_description: description.into(),
    };
    assert_eq!(
        outcome.unwrap(),
        ShortcutsDialogOutcome::Done(vec![
            assigned("record", "Super+Shift+r", "Super+Shift+R"),
            assigned("talk", "Ctrl+Alt+t", "Ctrl+Alt+T"),
            assigned("mute", "Ctrl+Alt+m", "Ctrl+Alt+M"),
        ])
    );
    let requests = run.skarn.requests();
    let created = requests
        .iter()
        .position(|request| request.starts_with("create_shortcuts_dialog"))
        .unwrap();
    assert_eq!(
        requests[created..created + 5],
        [
            format!("create_shortcuts_dialog {APP} \"\" \"x11:2a\" Bind"),
            "dialog add_shortcut record \"Do record\" Some(\"Super+Shift+r\") None new".to_owned(),
            "dialog add_shortcut talk \"Do talk\" None None new".to_owned(),
            "dialog add_shortcut mute \"Do mute\" None Some(\"Ctrl+Alt+m\")".to_owned(),
            "dialog show".to_owned(),
        ]
    );
    wait_count(&run.skarn, "skarn_shortcuts_dialog_v1.destroy", 1);

    run.skarn
        .with(|skarn, _| skarn.dialog_answer = DialogAnswer::Cancel(CancelReason::Dismissed));
    let rows = vec![row("record", None, Some("Super+Shift+r"), false)];
    assert_eq!(
        run.dialog(2, dialog_request(DialogMode::Configure, rows.clone()))
            .blocking_recv()
            .unwrap(),
        ShortcutsDialogOutcome::Cancelled
    );
    assert!(
        run.skarn
            .requests()
            .contains(&format!("create_shortcuts_dialog {APP} \"\" \"x11:2a\" Configure"))
    );
    run.skarn
        .with(|skarn, _| skarn.dialog_answer = DialogAnswer::Unavailable);
    assert_eq!(
        run.dialog(3, dialog_request(DialogMode::Bind, rows.clone()))
            .blocking_recv()
            .unwrap(),
        ShortcutsDialogOutcome::Unavailable
    );

    run.skarn.with(|skarn, _| skarn.dialog_answer = DialogAnswer::Wait);
    let answer = run.dialog(4, dialog_request(DialogMode::Bind, rows));
    wait_count(&run.skarn, "dialog show", 4);
    run.media.send(MediaCommand::CancelShortcutsDialog { id: 4 }).unwrap();
    wait_count(&run.skarn, "skarn_shortcuts_dialog_v1.destroy", 4);
    assert!(answer.blocking_recv().is_err(), "a closed dialog has no answer");
    assert_eq!(run.skarn.query(|skarn, _| skarn.waiting_dialogs()), 0);

    // Too long for one request each, though each string alone is short enough: the parent
    // window is left out, the description cut.
    run.skarn.with(|skarn, _| skarn.dialog_answer = DialogAnswer::confirm());
    let mut req = dialog_request(
        DialogMode::Bind,
        vec![ShortcutRow {
            description: "d".repeat(4090),
            ..row("long", Some(&format!("CTRL+{}", "k".repeat(1000))), None, true)
        }],
    );
    req.parent_window = format!("wayland:{}", "h".repeat(2000));
    req.app_name = "n".repeat(2000);
    let outcome = run.dialog(5, req).blocking_recv().unwrap();
    assert!(matches!(outcome, ShortcutsDialogOutcome::Done(_)), "{outcome:?}");
    assert!(run.skarn.requests().iter().any(|request| {
        request.starts_with(&format!("create_shortcuts_dialog {APP} \"nnn")) && request.ends_with("\"\" Bind")
    }));
    assert_eq!(run.skarn.count("disconnected"), 0);
}

/// Without Skarn's manager every grab is refused as unavailable and no dialog can be shown; a
/// Skarn without the shortcuts capability answers so itself.
#[test]
fn without_skarns_shortcuts_there_are_neither_grabs_nor_dialogs() {
    let without = MediaRun::start(Setup {
        portal_manager: false,
        environment: None,
        ..Setup::default()
    });
    assert_eq!(
        without.register("record", "Super+Shift+r"),
        Registration::Rejected(RejectReason::Unavailable)
    );
    let rows = vec![row("record", None, None, true)];
    assert_eq!(
        without
            .dialog(1, dialog_request(DialogMode::Bind, rows.clone()))
            .blocking_recv()
            .unwrap(),
        ShortcutsDialogOutcome::Unavailable
    );

    let old = MediaRun::start(Setup::default());
    assert_eq!(
        old.register("record", "Super+Shift+r"),
        Registration::Rejected(RejectReason::Unavailable)
    );
    old.skarn.with(|skarn, _| skarn.dialog_answer = DialogAnswer::confirm());
    assert_eq!(
        old.dialog(1, dialog_request(DialogMode::Bind, rows))
            .blocking_recv()
            .unwrap(),
        ShortcutsDialogOutcome::Unavailable
    );
}

/*
 * The portal binary, as Skarn starts it
 */

/// The portal binary on the fake Skarn with `setup` and the private bus, accepting any sender,
/// with its configuration in `dirs`.
fn spawn_portal(setup: Setup, dirs: &Dirs, bus: &PrivateBus) -> (FakeSkarn, Child) {
    let (skarn, portal_end) = FakeSkarn::start(setup);
    let mut command = portal(dirs);
    command
        .arg("--allow-any-sender")
        .env("WAYLAND_SOCKET", "0")
        .env("DBUS_SESSION_BUS_ADDRESS", bus.address())
        .env("SKARN_PORTAL_LOG", "off")
        .env("SKARN_PORTAL_NO_XDP_RESTART", "1")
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

/// SIGTERM to the portal, which exits 0.
async fn terminate(child: &mut Child) {
    rustix::process::kill_process(rustix::process::Pid::from_child(child), rustix::process::Signal::TERM).unwrap();
    let status = wait_exit(child).await;
    assert_eq!(status.code(), Some(0), "stderr:\n{}", stderr_of(child));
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

/// A shortcut an application asks for: its id, its description and the trigger it suggests.
type Asked = (&'static str, &'static str, Option<&'static str>);

fn empty() -> HashMap<&'static str, Value<'static>> {
    HashMap::new()
}

async fn create_session(client: &Connection, session: &str) -> Reply {
    let body = (handle(), path(session), APP, empty());
    call(client, PORTAL_PATH, INTERFACE, "CreateSession", &body)
        .await
        .unwrap()
}

/// Calls BindShortcuts for `shortcuts` on a task of its own; returns its request handle and the
/// task.
fn bind_task(
    client: &Connection,
    session: &str,
    shortcuts: &[Asked],
) -> (OwnedObjectPath, tokio::task::JoinHandle<Reply>) {
    let handle = handle();
    let shortcuts: Vec<(&str, HashMap<&str, Value<'static>>)> = shortcuts
        .iter()
        .map(|(id, description, preferred)| {
            let mut options = HashMap::from([("description", Value::from(*description))]);
            if let Some(preferred) = preferred {
                options.insert("preferred_trigger", Value::from(*preferred));
            }
            (*id, options)
        })
        .collect();
    let body = (handle.clone(), path(session), shortcuts, "x11:2a", empty());
    let client = client.clone();
    let task = tokio::spawn(async move {
        call(&client, PORTAL_PATH, INTERFACE, "BindShortcuts", &body)
            .await
            .unwrap()
    });
    (handle, task)
}

/// BindShortcuts for `shortcuts`, and its reply.
async fn bind(client: &Connection, session: &str, shortcuts: &[Asked]) -> Reply {
    let (_handle, task) = bind_task(client, session, shortcuts);
    within("the reply of BindShortcuts", task).await.unwrap()
}

async fn list(client: &Connection, session: &str) -> Reply {
    let body = (handle(), path(session));
    call(client, PORTAL_PATH, INTERFACE, "ListShortcuts", &body)
        .await
        .unwrap()
}

/// Calls `Close` of `interface` on the object at `path`.
async fn close(client: &Connection, path: &str, interface: &str) -> zbus::Result<()> {
    call(client, path, interface, "Close", &()).await
}

async fn configure(client: &Connection, session: &str) {
    let body = (path(session), "x11:2a", empty());
    let () = call(client, PORTAL_PATH, INTERFACE, "ConfigureShortcuts", &body)
        .await
        .unwrap();
}

/// One listed shortcut: its id, description and trigger description.
type Listed = (String, String, String);

/// A list of shortcuts as D-Bus has it, `a(sa{sv})`.
type Shortcuts = Vec<(String, HashMap<String, OwnedValue>)>;

fn listed_value(value: &OwnedValue) -> Vec<Listed> {
    assert_eq!(value.value_signature(), "a(sa{sv})");
    listed_of(Shortcuts::try_from(value.try_clone().unwrap()).unwrap())
}

fn listed_of(shortcuts: Shortcuts) -> Vec<Listed> {
    shortcuts
        .into_iter()
        .map(|(id, properties)| {
            let text = |key: &str| String::try_from(properties[key].try_clone().unwrap()).unwrap();
            assert_eq!(properties.len(), 2, "{properties:?}");
            (id, text("description"), text("trigger_description"))
        })
        .collect()
}

/// The `shortcuts` of a successful reply.
fn listed(reply: &Reply) -> Vec<Listed> {
    assert_eq!(reply.0, 0, "{reply:?}");
    listed_value(&reply.1["shortcuts"])
}

fn shortcut(id: &str, description: &str, trigger_description: &str) -> Listed {
    (id.into(), description.into(), trigger_description.into())
}

/// The signals `member` of the interface that `client` receives from now on.
async fn signals(client: &Connection, member: &'static str) -> MessageStream {
    let rule = MatchRule::builder()
        .msg_type(Type::Signal)
        .interface(INTERFACE)
        .unwrap()
        .member(member)
        .unwrap()
        .build();
    MessageStream::for_match_rule(rule, client, None).await.unwrap()
}

/// An `Activated` or `Deactivated`: the session, the shortcut, the time and the options.
type Activation = (OwnedObjectPath, String, u64, HashMap<String, OwnedValue>);

async fn next_activation(stream: &mut MessageStream) -> (String, String, u64, Option<String>) {
    let message = within("an activation", stream.next()).await.unwrap().unwrap();
    assert_eq!(message.header().path().unwrap().as_str(), PORTAL_PATH);
    let (session, id, time, options): Activation = message.body().deserialize().unwrap();
    let token = options
        .get("activation_token")
        .map(|token| String::try_from(token.try_clone().unwrap()).unwrap());
    (session.to_string(), id, time, token)
}

async fn next_change(stream: &mut MessageStream) -> (String, Vec<Listed>) {
    let message = within("ShortcutsChanged", stream.next()).await.unwrap().unwrap();
    assert_eq!(message.header().path().unwrap().as_str(), PORTAL_PATH);
    let (session, shortcuts): (OwnedObjectPath, Shortcuts) = message.body().deserialize().unwrap();
    (session.to_string(), listed_of(shortcuts))
}

/// Asserts that no signal is pending on `stream` after a short wait.
async fn quiet(stream: &mut MessageStream) {
    if let Ok(Some(message)) = tokio::time::timeout(Duration::from_millis(200), stream.next()).await {
        panic!("unexpected {:?}", message.unwrap().header().member());
    }
}

/// The assignments stored in `dirs`.
fn stored(dirs: &Dirs) -> Assignments {
    store::parse(&std::fs::read_to_string(dirs.shortcuts_file()).unwrap()).unwrap()
}

/// The stored entry of `id` of [`APP`] as (trigger, trigger description).
fn stored_trigger(dirs: &Dirs, id: &str) -> (String, String) {
    let entry = &stored(dirs)[APP][id];
    (entry.trigger.clone(), entry.trigger_description.clone())
}

/// What the tests ask for: recording with a suggested trigger, push-to-talk without one, and a
/// suggestion that would type.
const ASKED: [Asked; 3] = [
    ("record", "Start recording", Some("LOGO+SHIFT+r")),
    ("talk", "Push to talk", None),
    ("typing", "Type", Some("SHIFT+a")),
];

/// The interface is served with version 2, the property the frontend copies.
#[tokio::test]
async fn the_interface_has_its_version() {
    let bus = PrivateBus::start();
    let client = bus.connect().await;
    let mut portal = TestPortal::new(&bus, config(None)).await;
    portal.start().await;
    let properties: HashMap<String, OwnedValue> = call(
        &client,
        PORTAL_PATH,
        "org.freedesktop.DBus.Properties",
        "GetAll",
        &(INTERFACE,),
    )
    .await
    .unwrap();
    assert_eq!(u32::try_from(&properties["version"]), Ok(2));
    assert_eq!(properties.len(), 1, "{properties:?}");
}

/// New shortcuts go through Skarn's dialog, which gets every row with the suggestion in Skarn's
/// spelling (none for one that would type); what the user allowed is grabbed, stored with its
/// description (0600) and listed with how to press it, the unassigned ones with "".
#[tokio::test]
async fn new_shortcuts_are_bound_through_the_dialog() {
    let bus = PrivateBus::start();
    let client = bus.connect().await;
    let dirs = Dirs::new();
    let (skarn, mut child) = spawn_portal(shortcuts_setup(), &dirs, &bus);
    serving(&client).await;
    skarn.with(|skarn, _| skarn.dialog_answer = DialogAnswer::confirm());

    assert_eq!(create_session(&client, SESSION).await, (0, Results::new()));
    let reply = bind(&client, SESSION, &ASKED).await;
    let expected = [
        shortcut("record", "Start recording", "Super+Shift+R"),
        shortcut("talk", "Push to talk", ""),
        shortcut("typing", "Type", ""),
    ];
    assert_eq!(listed(&reply), expected);
    let requests: Vec<String> = skarn
        .requests()
        .into_iter()
        .filter(|request| request.contains("dialog") || request.contains("shortcut"))
        .collect();
    assert_eq!(
        requests,
        [
            format!("create_shortcuts_dialog {APP} \"\" \"x11:2a\" Bind"),
            "dialog add_shortcut record \"Start recording\" Some(\"Super+Shift+r\") None new".into(),
            "dialog add_shortcut talk \"Push to talk\" None None new".into(),
            "dialog add_shortcut typing \"Type\" None None new".into(),
            "dialog show".into(),
            "skarn_shortcuts_dialog_v1.destroy".into(),
            format!("register_shortcut {APP} record Super+Shift+r"),
        ]
    );

    assert_eq!(
        stored_trigger(&dirs, "record"),
        ("Super+Shift+r".into(), "Super+Shift+R".into())
    );
    assert_eq!(stored_trigger(&dirs, "talk"), (String::new(), String::new()));
    assert_eq!(stored(&dirs)[APP]["typing"].description, "Type");
    use std::os::unix::fs::PermissionsExt;
    let mode = std::fs::metadata(dirs.shortcuts_file()).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o600);

    assert_eq!(listed(&list(&client, SESSION).await), expected, "the bound list");
    terminate(&mut child).await;
}

/// Shortcuts the application was assigned before are bound without a dialog, and two sessions
/// share one grab: a press reaches both, with its time in milliseconds and the activation
/// token, a release too. Closing one session keeps the grab for the other; closing the last
/// releases it.
#[tokio::test]
async fn known_shortcuts_are_bound_without_asking_and_shared() {
    let bus = PrivateBus::start();
    let client = bus.connect().await;
    let dirs = Dirs::new();
    let (skarn, mut child) = spawn_portal(shortcuts_setup(), &dirs, &bus);
    serving(&client).await;
    skarn.with(|skarn, _| skarn.dialog_answer = DialogAnswer::confirm());
    create_session(&client, SESSION).await;
    bind(&client, SESSION, &ASKED).await;

    create_session(&client, OTHER_SESSION).await;
    // The application may describe its shortcuts differently now.
    let asked = [("record", "Record", Some("CTRL+ALT+r")), ("talk", "Push to talk", None)];
    let reply = bind(&client, OTHER_SESSION, &asked).await;
    assert_eq!(
        listed(&reply),
        [
            shortcut("record", "Record", "Super+Shift+R"),
            shortcut("talk", "Push to talk", "")
        ]
    );
    assert_eq!(
        skarn.count(&format!("create_shortcuts_dialog {APP} \"\" \"x11:2a\" Bind")),
        1,
        "no dialog"
    );
    assert_eq!(
        skarn.count(&format!("register_shortcut {APP} record Super+Shift+r")),
        1,
        "one grab"
    );
    assert_eq!(stored(&dirs)[APP]["record"].description, "Record");

    let mut activated = signals(&client, "Activated").await;
    let mut deactivated = signals(&client, "Deactivated").await;
    let pressed = Duration::from_secs(1000) + Duration::from_millis(250);
    skarn.with(move |skarn, _| skarn.press(APP, "record", pressed, Some("token-1")));
    let mut sessions = Vec::new();
    for _ in 0..2 {
        let (session, id, time, token) = next_activation(&mut activated).await;
        assert_eq!(
            (id.as_str(), time, token.as_deref()),
            ("record", 1_000_250, Some("token-1"))
        );
        sessions.push(session);
    }
    sessions.sort();
    assert_eq!(sessions, [SESSION, OTHER_SESSION]);
    skarn.with(|skarn, _| skarn.release(APP, "record", Duration::from_millis(1_000_400)));
    for _ in 0..2 {
        let (_, id, time, token) = next_activation(&mut deactivated).await;
        assert_eq!((id.as_str(), time, token), ("record", 1_000_400, None));
    }

    close(&client, SESSION, session::INTERFACE).await.unwrap();
    let released = format!("skarn_shortcut_v1.destroy {APP} record");
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(skarn.count(&released), 0, "the other session holds it");
    skarn.with(|skarn, _| skarn.press(APP, "record", Duration::from_secs(1001), None));
    let (session, _, _, token) = next_activation(&mut activated).await;
    assert_eq!((session.as_str(), token), (OTHER_SESSION, None));
    quiet(&mut activated).await;

    close(&client, OTHER_SESSION, session::INTERFACE).await.unwrap();
    until("the grab's release", || skarn.count(&released) == 1).await;
    terminate(&mut child).await;
}

/// The assignments outlive the portal: after a restart a session that bound nothing lists the
/// assigned shortcuts from the store, and binding them asks nobody.
#[tokio::test]
async fn assignments_survive_a_restart() {
    let bus = PrivateBus::start();
    let client = bus.connect().await;
    let dirs = Dirs::new();
    let (skarn, mut child) = spawn_portal(shortcuts_setup(), &dirs, &bus);
    serving(&client).await;
    skarn.with(|skarn, _| skarn.dialog_answer = DialogAnswer::confirm());
    create_session(&client, SESSION).await;
    bind(&client, SESSION, &ASKED).await;
    terminate(&mut child).await;
    drop(skarn);

    let (skarn, mut child) = spawn_portal(shortcuts_setup(), &dirs, &bus);
    serving(&client).await;
    create_session(&client, OTHER_SESSION).await;
    assert_eq!(
        listed(&list(&client, OTHER_SESSION).await),
        [shortcut("record", "Start recording", "Super+Shift+R")],
        "the assigned ones"
    );
    let reply = bind(&client, OTHER_SESSION, &ASKED).await;
    assert_eq!(
        listed(&reply)[0],
        shortcut("record", "Start recording", "Super+Shift+R")
    );
    assert!(
        !skarn
            .requests()
            .iter()
            .any(|request| request.starts_with("create_shortcuts_dialog"))
    );
    terminate(&mut child).await;
}

/// The dialog decides: unavailable is 2, dismissed 1, and both bind and store nothing; closing
/// the request or the session while the dialog is up closes the dialog and answers 1. Asked
/// again right after the dismissal, the portal answers 1 without a dialog.
#[tokio::test]
async fn each_way_the_dialog_ends_is_a_response() {
    let bus = PrivateBus::start();
    let client = bus.connect().await;
    let dirs = Dirs::new();
    let (skarn, mut child) = spawn_portal(shortcuts_setup(), &dirs, &bus);
    serving(&client).await;
    create_session(&client, SESSION).await;

    skarn.with(|skarn, _| skarn.dialog_answer = DialogAnswer::Unavailable);
    assert_eq!(bind(&client, SESSION, &ASKED).await, (2, Results::new()));

    skarn.with(|skarn, _| skarn.dialog_answer = DialogAnswer::Wait);
    let (handle, task) = bind_task(&client, SESSION, &ASKED);
    until("the dialog", || skarn.count("dialog show") == 2).await;
    close(&client, handle.as_str(), request::INTERFACE).await.unwrap();
    assert_eq!(within("BindShortcuts", task).await.unwrap(), (1, Results::new()));
    until("the dialog's end", || {
        skarn.count("skarn_shortcuts_dialog_v1.destroy") == 2
    })
    .await;

    let (_handle, task) = bind_task(&client, SESSION, &ASKED);
    until("the dialog", || skarn.count("dialog show") == 3).await;
    close(&client, SESSION, session::INTERFACE).await.unwrap();
    assert_eq!(within("BindShortcuts", task).await.unwrap(), (1, Results::new()));
    until("the dialog's end", || {
        skarn.count("skarn_shortcuts_dialog_v1.destroy") == 3
    })
    .await;
    assert_eq!(skarn.query(|skarn, _| skarn.waiting_dialogs()), 0);

    // Neither closing held the application back; the user's dismissal does.
    create_session(&client, OTHER_SESSION).await;
    skarn.with(|skarn, _| skarn.dialog_answer = DialogAnswer::Cancel(CancelReason::Dismissed));
    assert_eq!(bind(&client, OTHER_SESSION, &ASKED).await, (1, Results::new()));
    assert_eq!(bind(&client, OTHER_SESSION, &ASKED).await, (1, Results::new()));
    assert_eq!(skarn.count("dialog show"), 4, "not asked again at once");
    assert!(!dirs.shortcuts_file().exists(), "nothing stored");
    assert_eq!(listed(&list(&client, OTHER_SESSION).await), [], "nothing bound");
    terminate(&mut child).await;
}

/// A Skarn that neither grabs shortcuts nor shows the dialog: BindShortcuts answers 2 without
/// asking, ConfigureShortcuts shows nothing, ListShortcuts lists nothing.
#[tokio::test]
async fn without_the_capability_nothing_is_bound() {
    let bus = PrivateBus::start();
    let client = bus.connect().await;
    let dirs = Dirs::new();
    let setup = Setup {
        dmabuf_device: NOT_A_GPU,
        ..Setup::default()
    };
    let (skarn, mut child) = spawn_portal(setup, &dirs, &bus);
    serving(&client).await;
    create_session(&client, SESSION).await;
    assert_eq!(bind(&client, SESSION, &ASKED).await, (2, Results::new()));
    configure(&client, SESSION).await;
    assert_eq!(listed(&list(&client, SESSION).await), []);
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(
        !skarn.requests().iter().any(|request| request.contains("shortcut")),
        "{:?}",
        skarn.requests()
    );
    terminate(&mut child).await;
}

/// A trigger Skarn refuses (one of its bindings has it) is listed without a description and
/// stays assigned, inactive, in the store. A configuration reload that gives Skarn an active
/// trigger takes the grab back: the session hears `ShortcutsChanged` with "", and the store
/// keeps the trigger without its description.
#[tokio::test]
async fn refused_triggers_stay_assigned_without_a_description() {
    let bus = PrivateBus::start();
    let client = bus.connect().await;
    let dirs = Dirs::new();
    let (skarn, mut child) = spawn_portal(shortcuts_setup(), &dirs, &bus);
    serving(&client).await;
    skarn.with(|skarn, _| {
        skarn.reserved.push("Ctrl+Alt+t".into());
        skarn.dialog_answer = DialogAnswer::Confirm(vec![("talk".into(), "CTRL+ALT+t".into())]);
    });
    create_session(&client, SESSION).await;
    let reply = bind(&client, SESSION, &ASKED).await;
    assert_eq!(
        listed(&reply)[..2],
        [
            shortcut("record", "Start recording", "Super+Shift+R"),
            shortcut("talk", "Push to talk", "")
        ]
    );
    assert_eq!(stored_trigger(&dirs, "talk"), ("Ctrl+Alt+t".into(), String::new()));
    // A rejected grab is inert: the portal destroys it.
    until("the refused grab's release", || {
        skarn.count(&format!("skarn_shortcut_v1.destroy {APP} talk")) == 1
    })
    .await;
    let grabs = skarn.query(|skarn, _| skarn.grabs());
    assert_eq!(
        grabs,
        [(
            APP.into(),
            "record".into(),
            "Super+Shift+r".into(),
            GrabState::Registered
        )]
    );

    let mut changes = signals(&client, "ShortcutsChanged").await;
    skarn.with(|skarn, _| skarn.reserve("Super+Shift+r"));
    let (session, shortcuts) = next_change(&mut changes).await;
    assert_eq!(session, SESSION);
    assert_eq!(
        shortcuts,
        [
            shortcut("record", "Start recording", ""),
            shortcut("talk", "Push to talk", ""),
            shortcut("typing", "Type", "")
        ]
    );
    assert_eq!(stored_trigger(&dirs, "record"), ("Super+Shift+r".into(), String::new()));
    until("the rejected grab's release", || {
        skarn.count(&format!("skarn_shortcut_v1.destroy {APP} record")) == 1
    })
    .await;
    assert_eq!(
        listed(&list(&client, SESSION).await)[0],
        shortcut("record", "Start recording", "")
    );
    quiet(&mut changes).await;
    terminate(&mut child).await;
}

/// ConfigureShortcuts opens the dialog for the session's shortcuts with their triggers and
/// returns at once. The user swaps two triggers: both grabs are released before either is
/// registered again (C6: the other way round each would find its trigger taken), and every
/// session that bound them hears `ShortcutsChanged`.
#[tokio::test]
async fn configure_shortcuts_swaps_triggers_and_tells_every_session() {
    let bus = PrivateBus::start();
    let client = bus.connect().await;
    let dirs = Dirs::new();
    let (skarn, mut child) = spawn_portal(shortcuts_setup(), &dirs, &bus);
    serving(&client).await;
    skarn.with(|skarn, _| {
        skarn.dialog_answer = DialogAnswer::Confirm(vec![("talk".into(), "CTRL+ALT+t".into())]);
    });
    create_session(&client, SESSION).await;
    bind(&client, SESSION, &ASKED).await;
    create_session(&client, OTHER_SESSION).await;
    let asked = &ASKED[..2];
    bind(&client, OTHER_SESSION, asked).await;

    let mut changes = signals(&client, "ShortcutsChanged").await;
    skarn.with(|skarn, _| {
        skarn.dialog_answer = DialogAnswer::Wait;
    });
    let before = skarn.requests().len();
    configure(&client, OTHER_SESSION).await;
    until("the configure dialog", || skarn.count("dialog show") == 2).await;
    assert_eq!(
        skarn.requests()[before..],
        [
            format!("create_shortcuts_dialog {APP} \"\" \"x11:2a\" Configure"),
            "dialog add_shortcut record \"Start recording\" None Some(\"Super+Shift+r\")".into(),
            "dialog add_shortcut talk \"Push to talk\" None Some(\"Ctrl+Alt+t\")".into(),
            "dialog show".into(),
        ]
    );
    skarn.with(|skarn, _| {
        skarn.answer_dialogs(DialogAnswer::Confirm(vec![
            ("record".into(), "CTRL+ALT+t".into()),
            ("talk".into(), "Super+Shift+r".into()),
        ]))
    });
    let mut changed = vec![next_change(&mut changes).await, next_change(&mut changes).await];
    changed.sort();
    assert_eq!(
        changed,
        [
            (
                SESSION.to_owned(),
                vec![
                    shortcut("record", "Start recording", "Ctrl+Alt+T"),
                    shortcut("talk", "Push to talk", "Super+Shift+R"),
                    shortcut("typing", "Type", ""),
                ]
            ),
            (
                OTHER_SESSION.to_owned(),
                vec![
                    shortcut("record", "Start recording", "Ctrl+Alt+T"),
                    shortcut("talk", "Push to talk", "Super+Shift+R"),
                ]
            ),
        ]
    );
    let requests = skarn.requests();
    let after: Vec<&String> = requests[before..]
        .iter()
        .filter(|request| request.contains("shortcut_v1.destroy") || request.starts_with("register_shortcut"))
        .collect();
    assert_eq!(
        after,
        [
            &format!("skarn_shortcut_v1.destroy {APP} record"),
            &format!("skarn_shortcut_v1.destroy {APP} talk"),
            &format!("register_shortcut {APP} record Ctrl+Alt+t"),
            &format!("register_shortcut {APP} talk Super+Shift+r"),
        ]
    );
    assert_eq!(
        stored_trigger(&dirs, "record"),
        ("Ctrl+Alt+t".into(), "Ctrl+Alt+T".into())
    );
    assert_eq!(
        stored_trigger(&dirs, "talk"),
        ("Super+Shift+r".into(), "Super+Shift+R".into())
    );
    quiet(&mut changes).await;
    terminate(&mut child).await;
}

/// Skarn answering a grab later than a second: BindShortcuts answers without it (""), and the
/// session hears the description through `ShortcutsChanged` once the answer comes.
#[tokio::test]
async fn a_late_answer_arrives_as_shortcuts_changed() {
    let bus = PrivateBus::start();
    let client = bus.connect().await;
    let dirs = Dirs::new();
    let (skarn, mut child) = spawn_portal(shortcuts_setup(), &dirs, &bus);
    serving(&client).await;
    skarn.with(|skarn, _| {
        skarn.dialog_answer = DialogAnswer::confirm();
        skarn.answer_grabs = false;
    });
    create_session(&client, SESSION).await;
    let mut changes = signals(&client, "ShortcutsChanged").await;
    let asked = Instant::now();
    let reply = bind(&client, SESSION, &ASKED[..1]).await;
    assert!(asked.elapsed() >= Duration::from_millis(900), "{:?}", asked.elapsed());
    assert_eq!(listed(&reply), [shortcut("record", "Start recording", "")]);
    quiet(&mut changes).await;
    skarn.with(|skarn, _| skarn.answer_waiting_grabs());
    assert_eq!(
        next_change(&mut changes).await,
        (
            SESSION.to_owned(),
            vec![shortcut("record", "Start recording", "Super+Shift+R")]
        )
    );
    terminate(&mut child).await;
}

/// An edit of the store by hand is read at the next call: a changed trigger is grabbed instead
/// of the old one and the sessions hear of it; a trigger that would type is not grabbed at all.
#[tokio::test]
async fn an_edit_by_hand_is_picked_up() {
    let bus = PrivateBus::start();
    let client = bus.connect().await;
    let dirs = Dirs::new();
    let (skarn, mut child) = spawn_portal(shortcuts_setup(), &dirs, &bus);
    serving(&client).await;
    skarn.with(|skarn, _| skarn.dialog_answer = DialogAnswer::confirm());
    create_session(&client, SESSION).await;
    bind(&client, SESSION, &ASKED[..1]).await;
    let mut changes = signals(&client, "ShortcutsChanged").await;

    let edit = |trigger: &str| {
        let mut assignments = stored(&dirs);
        let record = assignments.get_mut(APP).unwrap().get_mut("record").unwrap();
        record.trigger = trigger.into();
        record.trigger_description = String::new();
        // As an editor saves: a new file renamed over the old.
        let temporary = dirs.shortcuts_file().with_extension("edit");
        std::fs::write(&temporary, store::render(&assignments)).unwrap();
        std::fs::rename(&temporary, dirs.shortcuts_file()).unwrap();
    };
    edit("ALT+F4");
    create_session(&client, OTHER_SESSION).await;
    assert_eq!(
        next_change(&mut changes).await,
        (
            SESSION.to_owned(),
            vec![shortcut("record", "Start recording", "Alt+F4")]
        )
    );
    let requests = skarn.requests();
    assert!(requests.contains(&format!("skarn_shortcut_v1.destroy {APP} record")));
    assert_eq!(
        requests.last().unwrap(),
        &format!("register_shortcut {APP} record ALT+F4")
    );
    assert_eq!(
        stored_trigger(&dirs, "record"),
        ("Alt+F4".into(), "Alt+F4".into()),
        "canonical"
    );

    edit("Shift+q");
    assert_eq!(
        listed(&list(&client, SESSION).await),
        [shortcut("record", "Start recording", "")]
    );
    assert_eq!(
        next_change(&mut changes).await,
        (SESSION.to_owned(), vec![shortcut("record", "Start recording", "")])
    );
    assert_eq!(
        skarn.count(&format!("register_shortcut {APP} record Shift+q")),
        0,
        "never grabbed"
    );
    terminate(&mut child).await;
}

/*
 * The D-Bus side against the fake media thread, with a store of the test's own
 */

/// The D-Bus side with Skarn's shortcuts, its store in `dirs`, holding a dialog back for
/// `cooldown` after a dismissal.
async fn shortcuts_portal(bus: &PrivateBus, dirs: &Dirs, cooldown: Duration) -> TestPortal {
    let config = dbus::Config {
        capabilities: Capabilities {
            shortcuts: true,
            ..Capabilities::default()
        },
        dismissal_cooldown: cooldown,
        shortcuts_store: Some(dirs.shortcuts_file()),
        ..config(None)
    };
    let mut portal = TestPortal::new(bus, config).await;
    portal.start().await;
    portal
}

/// CreateSession of application `app_id` at `session`.
async fn create_session_of(client: &Connection, session: &str, app_id: &str) {
    let body = (handle(), path(session), app_id, empty());
    let reply: Reply = call(client, PORTAL_PATH, INTERFACE, "CreateSession", &body)
        .await
        .unwrap();
    assert_eq!(reply.0, 0);
}

/// The shortcuts dialog the D-Bus side asked the fake media thread for next.
async fn dialog_asked(media: &mut FakeMedia) -> (ShortcutsDialogRequest, oneshot::Sender<ShortcutsDialogOutcome>) {
    match media.command().await {
        MediaCommand::ShortcutsDialog { req, reply, .. } => (req, reply),
        command => panic!("expected a shortcuts dialog, got {command:?}"),
    }
}

/// Answers the grab the D-Bus side asks for next as Skarn registers it.
async fn grab_registered(media: &mut FakeMedia) {
    match media.command().await {
        MediaCommand::RegisterShortcut { trigger, reply, .. } => {
            let (trigger, trigger_description) = skarn::canonical(&trigger).unwrap();
            reply
                .send(Registration::Registered {
                    trigger,
                    trigger_description,
                })
                .unwrap();
        }
        command => panic!("expected a grab, got {command:?}"),
    }
}

/// The shortcuts dialog is system-modal like the picker, so an application that asks again
/// right after its user dismissed the dialog is not asked for a while: its BindShortcuts of new
/// shortcuts answer 1 without a dialog, its ConfigureShortcuts show none, and another
/// application is asked. After the cooldown the dialog comes back, and an answer through it
/// forgets the dismissals; a dismissed ConfigureShortcuts holds the application back as well.
#[tokio::test]
async fn an_application_is_not_asked_again_right_after_a_dismissal() {
    let bus = PrivateBus::start();
    let client = bus.connect().await;
    let dirs = Dirs::new();
    let cooldown = Duration::from_secs(1);
    let mut portal = shortcuts_portal(&bus, &dirs, cooldown).await;
    let session = |name: &str| format!("/org/freedesktop/portal/desktop/session/1_42/{name}");
    let after = |instant: Instant| tokio::time::sleep_until(tokio::time::Instant::from_std(instant));

    // Dismissed, then asked for again at once: nobody is asked.
    create_session(&client, &session("b1")).await;
    let (_handle, task) = bind_task(&client, &session("b1"), &ASKED[..1]);
    let (req, reply) = dialog_asked(&mut portal.media).await;
    assert_eq!((req.app_id.as_str(), req.mode), (APP, DialogMode::Bind));
    reply.send(ShortcutsDialogOutcome::Cancelled).unwrap();
    assert_eq!(within("BindShortcuts", task).await.unwrap(), (1, Results::new()));
    let dismissed = Instant::now();
    create_session(&client, &session("b2")).await;
    assert_eq!(bind(&client, &session("b2"), &ASKED[..1]).await, (1, Results::new()));
    assert!(portal.media.try_command().is_none(), "no dialog");

    // Another application is asked.
    let other = session("o1");
    create_session_of(&client, &other, "org.example.Other").await;
    let (_handle, task) = bind_task(&client, &other, &ASKED[..1]);
    let (req, reply) = dialog_asked(&mut portal.media).await;
    assert_eq!(req.app_id, "org.example.Other");
    reply.send(ShortcutsDialogOutcome::Cancelled).unwrap();
    assert_eq!(within("BindShortcuts", task).await.unwrap(), (1, Results::new()));

    // The cooldown over, the dialog comes back; the user allows the shortcut.
    after(dismissed + cooldown).await;
    let (_handle, task) = bind_task(&client, &session("b2"), &ASKED[..1]);
    let (_req, reply) = dialog_asked(&mut portal.media).await;
    let allowed = Assignment {
        id: "record".into(),
        trigger: "Super+Shift+r".into(),
        trigger_description: "Super+Shift+R".into(),
    };
    reply.send(ShortcutsDialogOutcome::Done(vec![allowed])).unwrap();
    grab_registered(&mut portal.media).await;
    let reply = within("BindShortcuts", task).await.unwrap();
    assert_eq!(listed(&reply), [shortcut("record", "Start recording", "Super+Shift+R")]);

    // The answer forgot the dismissal: ConfigureShortcuts asks at once. Dismissed, it holds back
    // the next ConfigureShortcuts, and a BindShortcuts of a new shortcut.
    configure(&client, &session("b2")).await;
    let (req, reply) = dialog_asked(&mut portal.media).await;
    assert_eq!(req.mode, DialogMode::Configure);
    reply.send(ShortcutsDialogOutcome::Cancelled).unwrap();
    // The answer is taken on a task of its own.
    tokio::time::sleep(Duration::from_millis(100)).await;
    configure(&client, &session("b2")).await;
    create_session(&client, &session("b3")).await;
    assert_eq!(bind(&client, &session("b3"), &ASKED[1..2]).await, (1, Results::new()));
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(portal.media.try_command().is_none(), "no dialog");
    // What is known binds without a dialog, whatever the cooldown.
    let reply = bind(&client, &session("b3"), &ASKED[..1]).await;
    assert_eq!(listed(&reply), [shortcut("record", "Start recording", "Super+Shift+R")]);
}

/// The next command must release the grab of `id`.
async fn grab_released(media: &mut FakeMedia, id: &str) {
    match media.command().await {
        MediaCommand::UnregisterShortcut { key: released } => assert_eq!(released, key(id)),
        command => panic!("expected the release of {id}, got {command:?}"),
    }
}

/// CLOCK_MONOTONIC in milliseconds, the clock of the activations' times.
fn monotonic_ms() -> u64 {
    let now = rustix::time::clock_gettime(rustix::time::ClockId::Monotonic);
    now.tv_sec as u64 * 1000 + now.tv_nsec as u64 / 1_000_000
}

/// Skarn reports a press (`down`) or a release of `id`.
fn press(media: &FakeMedia, id: &str, down: bool) {
    let key = key(id);
    media.emit(match down {
        true => MediaEvent::ShortcutActivated {
            key,
            time_ms: 5_000,
            activation_token: None,
        },
        false => MediaEvent::ShortcutDeactivated { key, time_ms: 6_000 },
    });
}

/// The sessions (with the times) of the next `count` activations on `stream`, which must be of
/// `id`, sorted.
async fn activations(stream: &mut MessageStream, id: &str, count: usize) -> Vec<(String, u64)> {
    let mut sessions = Vec::new();
    for _ in 0..count {
        let (session, activated, time, _) = next_activation(stream).await;
        assert_eq!(activated, id);
        sessions.push((session, time));
    }
    sessions.sort();
    sessions
}

/// Skarn tells nothing of a grab the portal releases while its trigger is held down, so the
/// portal does: when an edit of the store changes the trigger of a shortcut held down, every
/// session that bound it hears `Deactivated` as the grab goes, at that moment; a session that
/// binds another list without a shortcut held down hears it for that shortcut, the others not.
/// A session that closes hears nothing, and Skarn's own deactivation of a grab that went reaches
/// nobody a second time.
#[tokio::test]
async fn a_shortcut_held_down_is_deactivated_when_its_grab_goes() {
    let bus = PrivateBus::start();
    let client = bus.connect().await;
    let dirs = Dirs::new();
    // The user assigned both shortcuts before; the store is edited by hand later.
    let assign = |record: &str| {
        let entry = |description: &str, trigger: &str| store::Entry {
            description: description.into(),
            trigger: trigger.into(),
            trigger_description: String::new(),
        };
        let app = store::AppShortcuts::from([
            ("record".into(), entry("Start recording", record)),
            ("talk".into(), entry("Push to talk", "Ctrl+Alt+t")),
        ]);
        let file = dirs.shortcuts_file();
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        let temporary = file.with_extension("edit");
        std::fs::write(&temporary, store::render(&Assignments::from([(APP.into(), app)]))).unwrap();
        std::fs::rename(&temporary, &file).unwrap();
    };
    assign("Super+Shift+r");
    let mut portal = shortcuts_portal(&bus, &dirs, Duration::ZERO).await;
    let mut activated = signals(&client, "Activated").await;
    let mut deactivated = signals(&client, "Deactivated").await;
    create_session_of(&client, SESSION, APP).await;
    create_session_of(&client, OTHER_SESSION, APP).await;
    let asked = [("record", "Start recording", None), ("talk", "Push to talk", None)];
    let (_handle, task) = bind_task(&client, SESSION, &asked);
    grab_registered(&mut portal.media).await;
    grab_registered(&mut portal.media).await;
    assert_eq!(within("BindShortcuts", task).await.unwrap().0, 0);
    assert_eq!(bind(&client, OTHER_SESSION, &asked[..1]).await.0, 0, "one grab");

    // Record is held down when an edit changes its trigger: its grab goes, and both sessions
    // hear that it is no longer, at the time it went.
    press(&portal.media, "record", true);
    activations(&mut activated, "record", 2).await;
    assign("Ctrl+Alt+x");
    let before = monotonic_ms();
    let listing = tokio::spawn({
        let client = client.clone();
        async move { list(&client, SESSION).await }
    });
    grab_released(&mut portal.media, "record").await;
    grab_registered(&mut portal.media).await;
    assert_eq!(within("ListShortcuts", listing).await.unwrap().0, 0);
    let after = monotonic_ms();
    let told = activations(&mut deactivated, "record", 2).await;
    let sessions: Vec<&str> = told.iter().map(|(session, _)| session.as_str()).collect();
    assert_eq!(sessions, [SESSION, OTHER_SESSION]);
    for (_, time) in &told {
        assert!((before..=after).contains(time), "{time} not within {before}..={after}");
    }
    // Skarn's release of the old grab, on its way meanwhile: told already.
    press(&portal.media, "record", false);
    quiet(&mut deactivated).await;

    // Talk is held down when the only session holding it binds a list without it: that session
    // hears that it is no longer, and the grab goes.
    press(&portal.media, "talk", true);
    assert_eq!(activations(&mut activated, "talk", 1).await[0].0, SESSION);
    assert_eq!(bind(&client, SESSION, &asked[..1]).await.0, 0);
    grab_released(&mut portal.media, "talk").await;
    assert_eq!(activations(&mut deactivated, "talk", 1).await[0].0, SESSION);
    press(&portal.media, "talk", false);
    quiet(&mut deactivated).await;

    // A session that closes while record is held down hears nothing; the other hears the
    // release. Closed while held, the last session takes whether it was down along: a new
    // session of the shortcut hears no release it did not press.
    press(&portal.media, "record", true);
    activations(&mut activated, "record", 2).await;
    close(&client, OTHER_SESSION, session::INTERFACE).await.unwrap();
    press(&portal.media, "record", false);
    assert_eq!(activations(&mut deactivated, "record", 1).await[0].0, SESSION);
    quiet(&mut deactivated).await;
    press(&portal.media, "record", true);
    activations(&mut activated, "record", 1).await;
    close(&client, SESSION, session::INTERFACE).await.unwrap();
    grab_released(&mut portal.media, "record").await;
    quiet(&mut deactivated).await;
    let third = "/org/freedesktop/portal/desktop/session/1_42/s3";
    create_session_of(&client, third, APP).await;
    let (_handle, task) = bind_task(&client, third, &asked[..1]);
    grab_registered(&mut portal.media).await;
    assert_eq!(within("BindShortcuts", task).await.unwrap().0, 0);
    press(&portal.media, "record", false);
    quiet(&mut deactivated).await;
}

/*
 * Through xdg-desktop-portal
 */

/// The installed frontend.
const FRONTEND: &str = "/usr/lib/xdg-desktop-portal";

/// The application id the example registers.
const EXAMPLE_APP: &str = "org.example.Shortcuts";

/// The lines of `pipe`, read on a thread of their own.
fn lines(pipe: impl Read + Send + 'static) -> Receiver<String> {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        for line in BufReader::new(pipe).lines() {
            let Ok(line) = line else { break };
            if tx.send(line).is_err() {
                break;
            }
        }
    });
    rx
}

/// Waits for a line of `lines` that contains `text`, and returns it.
fn line_with(lines: &Receiver<String>, text: &str, seen: &mut Vec<String>) -> String {
    let deadline = Instant::now() + PATIENCE;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        match lines.recv_timeout(left) {
            Ok(line) if line.contains(text) => return line,
            Ok(line) => seen.push(line),
            Err(_) => panic!("no line with {text:?}; seen {seen:?}"),
        }
    }
}

/// The milestone path through the real frontend (xdg-desktop-portal 1.22, installed), on the
/// private bus with the data files of `data/`: the example binds its shortcut through the
/// frontend, which routes GlobalShortcuts to this portal, Skarn's dialog assigns the suggested
/// trigger, and a press reaches the example as `Activated`, a release as `Deactivated`. Then
/// ConfigureShortcuts opens the dialog again, the user assigns another trigger, and the example
/// hears `ShortcutsChanged`. Ignored by default: it needs the installed frontend and the
/// example built (`cargo test -p xdg-desktop-portal-skarn --test shortcuts -- --ignored`).
#[tokio::test]
#[ignore]
async fn the_example_binds_through_the_frontend() {
    let example = std::env::current_exe()
        .unwrap()
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .join("examples/shortcuts");
    assert!(example.exists(), "build the example first: {}", example.display());
    let bus = PrivateBus::start();
    let client = bus.connect().await;
    let dirs = Dirs::new();
    let (skarn, mut child) = spawn_portal(shortcuts_setup(), &dirs, &bus);
    serving(&client).await;
    skarn.with(|skarn, _| skarn.dialog_answer = DialogAnswer::Wait);

    // The frontend's test directory takes the place of both /usr/share/xdg-desktop-portal/portals
    // (skarn.portal) and the configuration directories (skarn-portals.conf, for the desktop
    // skarn). The example registers its application id, which the frontend's host registry
    // takes only with a desktop file.
    let data = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../data");
    let portals = dirs.run.join("portals");
    std::fs::create_dir_all(&portals).unwrap();
    for file in ["skarn.portal", "skarn-portals.conf"] {
        std::fs::copy(data.join(file), portals.join(file)).unwrap();
    }
    let applications = dirs.run.join("data/applications");
    std::fs::create_dir_all(&applications).unwrap();
    std::fs::write(
        applications.join(format!("{EXAMPLE_APP}.desktop")),
        "[Desktop Entry]\nType=Application\nName=Shortcuts example\nExec=true\nNoDisplay=true\n",
    )
    .unwrap();
    let mut frontend = std::process::Command::new(FRONTEND)
        .arg("--verbose")
        .env_clear()
        .env("DBUS_SESSION_BUS_ADDRESS", bus.address())
        .env("XDG_RUNTIME_DIR", &dirs.run)
        .env("XDG_CONFIG_HOME", &dirs.config)
        .env("XDG_DATA_HOME", dirs.run.join("data"))
        .env("XDG_CURRENT_DESKTOP", "skarn")
        .env("XDG_DESKTOP_PORTAL_DIR", &portals)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let frontend_log = lines(frontend.stderr.take().unwrap());
    let dbus = zbus::fdo::DBusProxy::new(&client).await.unwrap();
    until_async("the frontend", || async {
        dbus.get_name_owner("org.freedesktop.portal.Desktop".try_into().unwrap())
            .await
            .is_ok()
    })
    .await;

    let mut app = std::process::Command::new(&example)
        .arg("--configure")
        .env_clear()
        .env("DBUS_SESSION_BUS_ADDRESS", bus.address())
        .env("XDG_RUNTIME_DIR", &dirs.run)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .unwrap();
    let lines = lines(app.stdout.take().unwrap());
    until("the bind dialog", || skarn.count("dialog show") == 1).await;
    skarn.with(|skarn, _| skarn.answer_dialogs(DialogAnswer::confirm()));
    let mut seen = Vec::new();
    let waiting = tokio::task::spawn_blocking(move || {
        line_with(&lines, &format!("binding as {EXAMPLE_APP}"), &mut seen);
        let bound = line_with(&lines, "record: Start recording", &mut seen);
        line_with(&lines, "waiting for the shortcuts", &mut seen);
        (lines, seen, bound)
    });
    let (lines, mut seen, bound) = match within("the example to bind", waiting).await {
        Ok(bound) => bound,
        Err(err) => {
            let _ = frontend.kill();
            panic!("{err}; frontend: {:?}", frontend_log.try_iter().collect::<Vec<_>>());
        }
    };
    assert!(bound.contains("Ctrl+Alt+R"), "{bound}");
    assert!(
        skarn
            .requests()
            .contains(&format!("register_shortcut {EXAMPLE_APP} record Ctrl+Alt+r")),
        "{:?}",
        skarn.requests()
    );
    skarn.with(|skarn, _| skarn.press(EXAMPLE_APP, "record", Duration::from_millis(5_000_250), None));
    let activated = line_with(&lines, "Activated record", &mut seen);
    assert!(activated.contains("5000.25s"), "{activated}");
    skarn.with(|skarn, _| skarn.release(EXAMPLE_APP, "record", Duration::from_secs(5001)));
    line_with(&lines, "Deactivated record", &mut seen);

    until("the configure dialog", || skarn.count("dialog show") == 2).await;
    assert!(
        skarn
            .requests()
            .contains(&format!("create_shortcuts_dialog {EXAMPLE_APP} \"\" \"\" Configure")),
        "{:?}",
        skarn.requests()
    );
    skarn.with(|skarn, _| skarn.answer_dialogs(DialogAnswer::Confirm(vec![("record".into(), "LOGO+SHIFT+r".into())])));
    line_with(&lines, "ShortcutsChanged", &mut seen);
    let changed = line_with(&lines, "record: Start recording", &mut seen);
    assert!(changed.contains("Super+Shift+R"), "{changed}");

    rustix::process::kill_process(rustix::process::Pid::from_child(&app), rustix::process::Signal::INT).unwrap();
    assert!(wait_exit(&mut app).await.success());
    // The reassignment released the first grab, the end of the session the second.
    until("the grab's release", || {
        skarn.count(&format!("skarn_shortcut_v1.destroy {EXAMPLE_APP} record")) == 2
    })
    .await;
    let _ = frontend.kill();
    let _ = frontend.wait();
    for line in frontend_log.try_iter() {
        eprintln!("frontend: {line}");
    }
    terminate(&mut child).await;
}

/// Waits until `done` resolves to true.
async fn until_async<F: Future<Output = bool>>(what: &str, done: impl Fn() -> F) {
    let deadline = Instant::now() + PATIENCE;
    while !done().await {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}
