//! FileChooser on a private bus, against the fake Skarn and fake file choosers.
//!
//! First the media thread's side of `skarn_portal_v1` (`common/skarn.rs`): a dialog client is
//! handed to Skarn, whose display takes the socket's other end as a client, and is answered with
//! the parent Skarn found; `parent_closed` reaches the D-Bus side, and releasing the dialog
//! client destroys its object; a parent window too long for a request is left out; without the
//! manager there is nobody to hand it to. Then the portal binary as Skarn starts it, with the
//! fake choosers of `tests/fixtures` (03 §15.2): what the user chose, checked (local files only,
//! the choices offered, the portal's own copy of the filter, a file per name to save); a
//! cancelled chooser, one whose first line is no response, one that exits without a line; the
//! process contract (no arguments, `$HOME`, its own process group, the request on stdin, the
//! dialog socket as fd 3 and no other fd, or `WAYLAND_DISPLAY` without Skarn's dialog clients);
//! a hanging chooser that ignores SIGTERM, gone with what it started within two seconds of
//! `Request.Close`; the parent window going away (2, unless the chooser's answer came first);
//! the limit of 16 choosers; a chooser outliving no portal; and the real chooser's check mode
//! reading the portal's requests. Last, ignored by default since it needs the installed
//! xdg-desktop-portal, the example client through the real frontend, routed by the data files of
//! `data/`.
//!
//! Nothing reaches the desktop's session bus, compositor or file chooser.

mod common;

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read};
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc::Receiver;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use common::skarn::{NOT_A_GPU, Setup};
use common::*;
use skarn_file_chooser::ipc::{self, Choice, Filter, FsPath, RequestKind};
use skarn_protocols::portal::v1::server::skarn_portal_manager_v1::Capability;
use tokio::sync::oneshot;
use wayland_client::Connection as WaylandConnection;
use wayland_client::globals::{GlobalListContents, registry_queue_init};
use wayland_client::protocol::wl_registry::{self, WlRegistry};
use xdg_desktop_portal_skarn::dbus::options::Results;
use xdg_desktop_portal_skarn::dbus::{BUS_NAME, PORTAL_PATH, request};
use xdg_desktop_portal_skarn::file_chooser::INTERFACE;
use xdg_desktop_portal_skarn::media::api::{self, DialogParent, MediaCommand, MediaEvent, MediaEvents, MediaHandle};
use xdg_desktop_portal_skarn::media::{Ended, Media};
use zbus::Connection;
use zbus::zvariant::{OwnedObjectPath, Structure, Value};

/// The parent window of the tests' calls, and its application.
const PARENT: &str = "wayland:Rj9sWb5cQ2zhH3X1k0aB8dLmNpQrStUv";
const PARENT_APP: &str = "org.gnome.Loupe";

/// Waits until `done` holds, without blocking the runtime.
async fn until(what: &str, done: impl Fn() -> bool) {
    let deadline = Instant::now() + PATIENCE;
    while !done() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// Whether process `pid` is gone, or a zombie that nobody reaped yet.
fn gone(pid: i32) -> bool {
    match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
        Err(_) => true,
        Ok(stat) => stat.rsplit_once(") ").is_some_and(|(_, rest)| rest.starts_with('Z')),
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

    /// Hands Skarn `socket` as dialog client `id` and waits for the parent it found.
    fn create(&self, id: u64, socket: UnixStream, parent_window: &str, modal: bool) -> DialogParent {
        let (reply, answer) = oneshot::channel();
        self.media
            .send(MediaCommand::CreateDialogClient {
                id,
                socket: socket.into(),
                parent_window: parent_window.into(),
                modal,
                reply,
            })
            .unwrap();
        answer.blocking_recv().expect("the media thread dropped the reply")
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

/// The file chooser's side of a dialog client's socket, as far as the tests need it.
struct DialogProcess;

impl wayland_client::Dispatch<WlRegistry, GlobalListContents> for DialogProcess {
    fn event(
        _: &mut Self,
        _: &WlRegistry,
        _: wl_registry::Event,
        _: &GlobalListContents,
        _: &WaylandConnection,
        _: &wayland_client::QueueHandle<Self>,
    ) {
    }
}

/// Skarn with dialog clients, which knows the tests' parent window.
fn parenting() -> Setup {
    Setup {
        capabilities: Capability::DialogClients,
        // The portal in a process of its own must not allocate on this machine's GPU.
        dmabuf_device: NOT_A_GPU,
        ..Setup::default()
    }
}

/// A dialog client goes to Skarn with its socket, whose other end is then a client of Skarn's
/// display, and the parent Skarn found comes back; `parent_closed` reaches the D-Bus side, and
/// the release destroys the dialog client's object.
#[test]
fn dialog_clients_are_handed_to_skarn() {
    let mut run = MediaRun::start(parenting());
    run.skarn.with(|skarn, _| {
        skarn.dialog_parents.insert(PARENT.into(), PARENT_APP.into());
    });
    let (skarn_end, chooser_end) = UnixStream::pair().unwrap();
    assert_eq!(
        run.create(1, skarn_end, PARENT, true),
        DialogParent {
            found: true,
            app_id: PARENT_APP.into()
        }
    );
    assert_eq!(run.skarn.count(&format!("create_dialog_client {PARENT:?} modal")), 1);
    // What the chooser would do with its end: Skarn answers it.
    let chooser = WaylandConnection::from_socket(chooser_end).unwrap();
    let (globals, _queue) = registry_queue_init::<DialogProcess>(&chooser).unwrap();
    assert!(
        globals
            .contents()
            .with_list(|list| list.iter().any(|global| global.interface == "wl_output"))
    );

    // Skarn knows no such window: no parent, and not modal as asked.
    let (skarn_end, _other_chooser) = UnixStream::pair().unwrap();
    assert_eq!(run.create(2, skarn_end, "x11:0x2a", false), DialogParent::default());
    assert_eq!(run.skarn.count("create_dialog_client \"x11:0x2a\" -"), 1);

    run.skarn.with(|skarn, _| skarn.close_dialog_parent(PARENT));
    match run.event() {
        MediaEvent::DialogParentClosed { id } => assert_eq!(id, 1),
        event => panic!("expected the parent's going away, got {event:?}"),
    }
    run.media.send(MediaCommand::ReleaseDialogClient { id: 1 }).unwrap();
    wait_count(&run.skarn, "skarn_portal_dialog_v1.destroy", 1);
    run.media.send(MediaCommand::ReleaseDialogClient { id: 2 }).unwrap();
    wait_count(&run.skarn, "skarn_portal_dialog_v1.destroy", 2);
    assert_eq!(run.skarn.count("disconnected"), 0);
}

/// A parent window too long for a Wayland message is left out rather than ending the
/// connection; Skarn without dialog clients takes them without a parent, and without the
/// manager nobody takes them.
#[test]
fn dialog_clients_without_parents() {
    let run = MediaRun::start(parenting());
    let long = format!("wayland:{}", "a".repeat(4040));
    run.skarn.with({
        let long = long.clone();
        move |skarn, _| {
            skarn.dialog_parents.insert(long, PARENT_APP.into());
        }
    });
    let (skarn_end, _chooser_end) = UnixStream::pair().unwrap();
    assert_eq!(run.create(1, skarn_end, &long, true), DialogParent::default());
    assert_eq!(run.skarn.count("create_dialog_client \"\" modal"), 1);
    assert_eq!(run.skarn.count("disconnected"), 0);

    let old = MediaRun::start(Setup::default());
    old.skarn.with(|skarn, _| {
        skarn.dialog_parents.insert(PARENT.into(), PARENT_APP.into());
    });
    let (skarn_end, _chooser_end) = UnixStream::pair().unwrap();
    assert_eq!(old.create(1, skarn_end, PARENT, true), DialogParent::default());
    assert_eq!(old.skarn.count(&format!("create_dialog_client {PARENT:?} modal")), 1);

    let without = MediaRun::start(Setup {
        portal_manager: false,
        environment: None,
        ..Setup::default()
    });
    let (skarn_end, _chooser_end) = UnixStream::pair().unwrap();
    assert_eq!(without.create(1, skarn_end, PARENT, true), DialogParent::default());
}

/*
 * The portal binary, as Skarn starts it
 */

/// The fake chooser `name` (`tests/fixtures/chooser-<name>.sh`).
fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join(format!("tests/fixtures/chooser-{name}.sh"))
}

/// The portal binary on the fake Skarn with `setup` and a private bus, accepting any sender and
/// running the fake chooser `chooser`.
struct Portal {
    skarn: FakeSkarn,
    child: Child,
    client: Connection,
    dirs: Dirs,
    bus: PrivateBus,
}

impl Portal {
    async fn start(setup: Setup, chooser: &str) -> Portal {
        Portal::start_with(setup, chooser, |_| {}).await
    }

    /// With `configure` adding to the portal's command.
    async fn start_with(setup: Setup, chooser: &str, configure: impl FnOnce(&mut Command)) -> Portal {
        let bus = PrivateBus::start();
        let dirs = Dirs::new();
        let (skarn, portal_end) = FakeSkarn::start(setup);
        for dir in ["home", "chooser"] {
            std::fs::create_dir(dirs.run.join(dir)).unwrap();
        }
        let mut command = portal(&dirs);
        command
            .arg("--allow-any-sender")
            .env("WAYLAND_SOCKET", "0")
            .env("DBUS_SESSION_BUS_ADDRESS", bus.address())
            .env("SKARN_PORTAL_LOG", "off")
            .env("SKARN_PORTAL_NO_XDP_RESTART", "1")
            .env("SKARN_FILE_CHOOSER", fixture(chooser))
            .env("SKARN_FILE_CHOOSER_LOG", "off")
            .env("FAKE_CHOOSER_DIR", dirs.run.join("chooser"))
            .env("HOME", dirs.run.join("home"))
            // Never the desktop's PipeWire.
            .env_remove("PIPEWIRE_REMOTE")
            .env_remove("PIPEWIRE_RUNTIME_DIR")
            .stdin(Stdio::from(OwnedFd::from(portal_end)))
            .stderr(Stdio::piped());
        configure(&mut command);
        let child = command.spawn().unwrap();
        let client = bus.connect().await;
        let dbus = zbus::fdo::DBusProxy::new(&client).await.unwrap();
        let deadline = Instant::now() + PATIENCE;
        while dbus.get_name_owner(BUS_NAME.try_into().unwrap()).await.is_err() {
            assert!(Instant::now() < deadline, "the portal did not claim its name");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        Portal {
            skarn,
            child,
            client,
            dirs,
            bus,
        }
    }

    /// Where the fake choosers record.
    fn chooser_dir(&self) -> PathBuf {
        self.dirs.run.join("chooser")
    }

    /// The portal's `$HOME`.
    fn home(&self) -> PathBuf {
        self.dirs.run.join("home")
    }

    /// Lets the fake Skarn know the tests' parent window.
    fn know_parent(&self) {
        self.skarn.with(|skarn, _| {
            skarn.dialog_parents.insert(PARENT.into(), PARENT_APP.into());
        });
    }

    /// Calls `method` with `options` on a task of its own; returns its request handle and the
    /// task.
    fn call_task(
        &self,
        method: &'static str,
        options: Vec<(&'static str, Value<'static>)>,
    ) -> (OwnedObjectPath, tokio::task::JoinHandle<Reply>) {
        let handle = handle();
        let options: HashMap<&str, Value<'static>> = options.into_iter().collect();
        let body = (handle.clone(), "org.example.App", PARENT, "Pick", options);
        let client = self.client.clone();
        let task = tokio::spawn(async move { call(&client, PORTAL_PATH, INTERFACE, method, &body).await.unwrap() });
        (handle, task)
    }

    /// Calls `method` with `options`, and its reply.
    async fn call(&self, method: &'static str, options: Vec<(&'static str, Value<'static>)>) -> Reply {
        let (_handle, task) = self.call_task(method, options);
        within("the reply", task).await.unwrap()
    }

    /// Closes the request at `handle`.
    async fn close(&self, handle: &OwnedObjectPath) {
        let () = call(&self.client, handle.as_str(), request::INTERFACE, "Close", &())
            .await
            .unwrap();
    }

    /// SIGTERM to the portal, which exits 0.
    async fn terminate(mut self) {
        rustix::process::kill_process(
            rustix::process::Pid::from_child(&self.child),
            rustix::process::Signal::TERM,
        )
        .unwrap();
        let status = wait_exit(&mut self.child).await;
        assert_eq!(status.code(), Some(0), "stderr:\n{}", stderr_of(&mut self.child));
    }
}

/// A request handle no call used before, as the frontend makes one for every call.
fn handle() -> OwnedObjectPath {
    static NEXT: AtomicU32 = AtomicU32::new(1);
    OwnedObjectPath::try_from(format!(
        "/org/freedesktop/portal/desktop/request/1_42/t{}",
        NEXT.fetch_add(1, Ordering::Relaxed)
    ))
    .unwrap()
}

type Reply = (u32, Results);

fn images() -> Filter {
    ("Images".into(), vec![(0, "*.png".into()), (1, "image/*".into())])
}

fn all_files() -> Filter {
    ("All files".into(), vec![(0, "*".into())])
}

/// The choices the tests offer: a list and a checkbox.
fn choices() -> Vec<Choice> {
    vec![
        (
            "encoding".into(),
            "Encoding".into(),
            vec![
                ("utf8".into(), "Unicode (UTF-8)".into()),
                ("latin15".into(), "Western".into()),
            ],
            "latin15".into(),
        ),
        ("reencode".into(), "Reencode".into(), Vec::new(), "false".into()),
    ]
}

/// What an application's OpenFile asks: several images from a folder named in bytes that are
/// not UTF-8, with choices.
fn open_options() -> Vec<(&'static str, Value<'static>)> {
    vec![
        ("accept_label", Value::from("_Open")),
        ("multiple", Value::from(true)),
        ("filters", Value::from(vec![images(), all_files()])),
        ("current_filter", Value::from(Structure::from(images()))),
        ("choices", Value::from(choices())),
        ("current_folder", Value::from(b"/tmp/f\xf6lder\0".to_vec())),
    ]
}

/// The `uris` of a successful reply.
fn uris(reply: &Reply) -> Vec<String> {
    assert_eq!(reply.0, 0, "{reply:?}");
    Vec::<String>::try_from(reply.1["uris"].try_clone().unwrap()).unwrap()
}

/// The request the `ok` chooser recorded.
fn recorded(portal: &Portal) -> ipc::Request {
    let json = std::fs::read(portal.chooser_dir().join("request.json")).unwrap();
    assert!(json.ends_with(b"}\n"), "one line: {:?}", String::from_utf8_lossy(&json));
    ipc::Request::from_json(&json).unwrap()
}

/// OpenFile answers what the user chose, checked: the local files in GLib's spelling, the
/// choices offered once each, the application's own filter and `writable`. The chooser got the
/// call under its D-Bus names, the folder's bytes as they were, and the parent's application
/// from Skarn, which parented the dialog, modal by default, and whose dialog client is released
/// once the chooser exited.
#[tokio::test]
async fn open_file_answers_what_the_user_chose() {
    let portal = Portal::start(parenting(), "ok").await;
    portal.know_parent();
    let reply = portal.call("OpenFile", open_options()).await;
    assert_eq!(
        uris(&reply),
        ["file:///tmp/skarn%20test/a%20b.png", "file:///tmp/%FF.bin"]
    );
    let results = &reply.1;
    assert_eq!(
        Vec::<(String, String)>::try_from(results["choices"].try_clone().unwrap()).unwrap(),
        [("encoding".into(), "utf8".into()), ("reencode".into(), "true".into())]
    );
    assert_eq!(
        Filter::try_from(results["current_filter"].try_clone().unwrap()).unwrap(),
        images()
    );
    assert_eq!(bool::try_from(&results["writable"]), Ok(true));
    assert_eq!(results.len(), 4, "{results:?}");

    let request = recorded(&portal);
    assert_eq!(request.kind, RequestKind::OpenFile);
    assert!(
        request
            .handle
            .starts_with("/org/freedesktop/portal/desktop/request/1_42/t")
    );
    assert_eq!(request.app_id, "org.example.App");
    assert_eq!(request.parent_window, PARENT);
    assert_eq!(request.title, "Pick");
    assert_eq!(
        request.options,
        ipc::Options {
            accept_label: Some("_Open".into()),
            multiple: Some(true),
            filters: Some(vec![images(), all_files()]),
            current_filter: Some(images()),
            choices: Some(choices()),
            current_folder: Some(FsPath::Bytes(b"/tmp/f\xf6lder".to_vec())),
            ..ipc::Options::default()
        }
    );
    assert_eq!(request.context.parent_app_id.as_deref(), Some(PARENT_APP));
    assert_eq!(portal.skarn.count(&format!("create_dialog_client {PARENT:?} modal")), 1);
    wait_count(&portal.skarn, "skarn_portal_dialog_v1.destroy", 1);
    portal.terminate().await;
}

/// SaveFile needs exactly one file; SaveFiles one per name, without a filter or `writable`; a
/// dialog the application does not want modal is not.
#[tokio::test]
async fn saving_needs_a_file_per_name() {
    let portal = Portal::start(parenting(), "ok").await;
    let save = vec![
        ("current_name", Value::from("a b.png")),
        ("filters", Value::from(vec![images()])),
        ("modal", Value::from(false)),
    ];
    assert_eq!(portal.call("SaveFile", save).await, (2, Results::new()), "two files");
    assert_eq!(portal.skarn.count(&format!("create_dialog_client {PARENT:?} -")), 1);

    let files = vec![
        (
            "files",
            Value::from(vec![b"a b.png\0".to_vec(), b"\xff.bin\0".to_vec()]),
        ),
        ("choices", Value::from(choices())),
    ];
    let reply = portal.call("SaveFiles", files).await;
    assert_eq!(
        uris(&reply),
        ["file:///tmp/skarn%20test/a%20b.png", "file:///tmp/%FF.bin"]
    );
    let mut keys: Vec<&str> = reply.1.keys().map(String::as_str).collect();
    keys.sort_unstable();
    assert_eq!(keys, ["choices", "uris"]);
    assert_eq!(
        recorded(&portal).options.files,
        Some(vec![
            FsPath::Utf8("a b.png".into()),
            FsPath::Bytes(b"\xff.bin".to_vec())
        ])
    );
    let one = vec![("files", Value::from(vec![b"a\0".to_vec()]))];
    assert_eq!(portal.call("SaveFiles", one).await, (2, Results::new()), "one name");
    portal.terminate().await;
}

/// Only local files reach the application, and a filter it never gave does not.
#[tokio::test]
async fn non_file_uris_are_dropped() {
    let portal = Portal::start(parenting(), "uris").await;
    let reply = portal.call("OpenFile", open_options()).await;
    assert_eq!(uris(&reply), ["file:///tmp/one.txt", "file:///tmp/two%20%C3%A9.txt"]);
    assert!(!reply.1.contains_key("current_filter"), "{reply:?}");
    // Only the first when one file was asked for.
    let single = vec![("filters", Value::from(vec![images()]))];
    assert_eq!(uris(&portal.call("OpenFile", single).await), ["file:///tmp/one.txt"]);
    portal.terminate().await;
}

/// A cancelled chooser is response 1; one whose first line is no response, and one that exits
/// without a complete line, are 2.
#[tokio::test]
async fn cancelled_garbage_and_failed_choosers() {
    for (chooser, response) in [("cancelled", 1), ("garbage", 2), ("exit", 2)] {
        let portal = Portal::start(parenting(), chooser).await;
        assert_eq!(
            portal.call("OpenFile", open_options()).await,
            (response, Results::new()),
            "{chooser}"
        );
        wait_count(&portal.skarn, "skarn_portal_dialog_v1.destroy", 1);
        portal.terminate().await;
    }
}

/// The chooser `record` started as its pid.
async fn recording(portal: &Portal, count: usize) -> Vec<i32> {
    let dir = portal.chooser_dir();
    let ready = || -> Vec<i32> {
        std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(|entry| {
                let entry = entry.unwrap();
                entry
                    .path()
                    .join("ready")
                    .exists()
                    .then(|| entry.file_name().to_str().unwrap().parse().unwrap())
            })
            .collect()
    };
    until("the choosers to run", || ready().len() == count).await;
    let pids = ready();
    // Until the scripts have become the sleeps, with only the fds they inherited.
    until("the choosers to wait", || {
        pids.iter()
            .all(|pid| std::fs::read_to_string(format!("/proc/{pid}/comm")).is_ok_and(|comm| comm.trim() == "sleep"))
    })
    .await;
    pids
}

/// The open fds of process `pid`, and what the fd 3 is.
fn fds(pid: i32) -> (Vec<i32>, Option<String>) {
    let mut fds: Vec<i32> = std::fs::read_dir(format!("/proc/{pid}/fd"))
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_str().unwrap().parse().unwrap())
        .collect();
    fds.sort_unstable();
    let fd3 = std::fs::read_link(format!("/proc/{pid}/fd/3"))
        .ok()
        .map(|target| target.to_string_lossy().into_owned());
    (fds, fd3)
}

/// What chooser `pid` recorded as `name`.
fn record(portal: &Portal, pid: i32, name: &str) -> String {
    std::fs::read_to_string(portal.chooser_dir().join(pid.to_string()).join(name)).unwrap()
}

/// The chooser runs as §4.1 has it: no arguments, in `$HOME`, in a process group of its own,
/// the request line on its stdin, its Wayland connection the dialog socket as fd 3
/// (`WAYLAND_SOCKET=3`, no `WAYLAND_DISPLAY`) and no other fd; closing the request ends it and
/// releases its dialog client.
#[tokio::test]
async fn the_chooser_runs_as_the_contract_says() {
    let portal = Portal::start_with(parenting(), "record", |command| {
        command.env("WAYLAND_DISPLAY", "wayland-fake");
    })
    .await;
    let (handle, task) = portal.call_task("OpenFile", open_options());
    let pid = recording(&portal, 1).await[0];
    assert_eq!(record(&portal, pid, "argc").trim(), "0");
    let home = std::fs::canonicalize(portal.home()).unwrap();
    assert_eq!(Path::new(record(&portal, pid, "cwd").trim()), home);
    let env = record(&portal, pid, "env");
    assert!(env.lines().any(|line| line == "WAYLAND_SOCKET=3"), "{env}");
    assert!(!env.lines().any(|line| line.starts_with("WAYLAND_DISPLAY=")), "{env}");
    let (fds, fd3) = fds(pid);
    assert_eq!(fds, [0, 1, 2, 3]);
    assert!(fd3.is_some_and(|fd3| fd3.starts_with("socket:")));
    let pid_ = rustix::process::Pid::from_raw(pid).unwrap();
    assert_eq!(rustix::process::getpgid(Some(pid_)).unwrap(), pid_);
    let request = record(&portal, pid, "request.json");
    assert_eq!(request.lines().count(), 1);
    assert_eq!(
        ipc::Request::from_json(request.as_bytes())
            .unwrap()
            .context
            .parent_app_id,
        None,
        "Skarn does not know the parent"
    );

    portal.close(&handle).await;
    assert_eq!(within("the reply", task).await.unwrap(), (1, Results::new()));
    assert!(gone(pid));
    wait_count(&portal.skarn, "skarn_portal_dialog_v1.destroy", 1);
    portal.terminate().await;
}

/// Without Skarn's dialog clients the chooser connects through the `WAYLAND_DISPLAY` the portal
/// has, and inherits no fd but its stdio.
#[tokio::test]
async fn without_dialog_clients_the_chooser_uses_the_display() {
    let setup = Setup {
        dmabuf_device: NOT_A_GPU,
        ..Setup::default()
    };
    let portal = Portal::start_with(setup, "record", |command| {
        command.env("WAYLAND_DISPLAY", "wayland-fake");
    })
    .await;
    let (handle, task) = portal.call_task("OpenFile", open_options());
    let pid = recording(&portal, 1).await[0];
    let env = record(&portal, pid, "env");
    assert!(env.lines().any(|line| line == "WAYLAND_DISPLAY=wayland-fake"), "{env}");
    assert!(!env.lines().any(|line| line.starts_with("WAYLAND_SOCKET=")), "{env}");
    assert_eq!(fds(pid), (vec![0, 1, 2], None));
    assert!(
        !portal
            .skarn
            .requests()
            .iter()
            .any(|line| line.starts_with("create_dialog_client")),
        "{:?}",
        portal.skarn.requests()
    );
    portal.close(&handle).await;
    assert_eq!(within("the reply", task).await.unwrap(), (1, Results::new()));
    portal.terminate().await;
}

/// A chooser that hangs and ignores SIGTERM, and what it started, are gone within two seconds
/// of `Request.Close`, which answers `(1, {})`.
#[tokio::test]
async fn a_hanging_chooser_is_gone_after_close() {
    let portal = Portal::start(parenting(), "hang").await;
    let (handle, task) = portal.call_task("OpenFile", open_options());
    let dir = portal.chooser_dir();
    let written = || {
        std::fs::read_dir(&dir)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .find(|path| path.extension().is_some_and(|extension| extension == "pids"))
    };
    until("the chooser to hang", || written().is_some()).await;
    let pids: Vec<i32> = std::fs::read_to_string(written().unwrap())
        .unwrap()
        .split_whitespace()
        .map(|pid| pid.parse().unwrap())
        .collect();
    assert_eq!(pids.len(), 2);
    let closed = Instant::now();
    portal.close(&handle).await;
    assert_eq!(within("the reply", task).await.unwrap(), (1, Results::new()));
    while !pids.iter().all(|pid| gone(*pid)) {
        assert!(closed.elapsed() < Duration::from_secs(2), "{pids:?} still run");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    wait_count(&portal.skarn, "skarn_portal_dialog_v1.destroy", 1);
    portal.terminate().await;
}

/// The parent window going away ends the chooser and answers 2; an answer that came first
/// still counts, the first complete line winning.
#[tokio::test]
async fn the_parent_window_going_away_ends_the_chooser() {
    let portal = Portal::start(parenting(), "record").await;
    portal.know_parent();
    let (_handle, task) = portal.call_task("OpenFile", open_options());
    let pid = recording(&portal, 1).await[0];
    portal.skarn.with(|skarn, _| skarn.close_dialog_parent(PARENT));
    assert_eq!(within("the reply", task).await.unwrap(), (2, Results::new()));
    assert!(gone(pid));
    wait_count(&portal.skarn, "skarn_portal_dialog_v1.destroy", 1);
    portal.terminate().await;

    let portal = Portal::start(parenting(), "late").await;
    portal.know_parent();
    let (_handle, task) = portal.call_task("OpenFile", open_options());
    let dir = portal.chooser_dir();
    until("the chooser to wait", || {
        std::fs::read_dir(&dir).unwrap().next().is_some()
    })
    .await;
    portal.skarn.with(|skarn, _| skarn.close_dialog_parent(PARENT));
    assert_eq!(within("the reply", task).await.unwrap(), (1, Results::new()));
    portal.terminate().await;
}

/// At most 16 choosers run at once; the 17th call answers 2 at once.
#[tokio::test]
async fn sixteen_choosers_at_most() {
    let portal = Portal::start(parenting(), "record").await;
    let calls: Vec<_> = (0..16).map(|_| portal.call_task("OpenFile", Vec::new())).collect();
    recording(&portal, 16).await;
    assert_eq!(portal.call("OpenFile", Vec::new()).await, (2, Results::new()));
    for (handle, task) in calls {
        portal.close(&handle).await;
        assert_eq!(within("the reply", task).await.unwrap(), (1, Results::new()));
    }
    portal.terminate().await;
}

/// A chooser does not outlive a portal that died: it gets SIGTERM.
#[tokio::test]
async fn a_chooser_ends_with_its_portal() {
    let mut portal = Portal::start(parenting(), "record").await;
    let (_handle, task) = portal.call_task("OpenFile", open_options());
    let pid = recording(&portal, 1).await[0];
    // The call gets no reply.
    task.abort();
    portal.child.kill().unwrap();
    portal.child.wait().unwrap();
    until("the chooser to end", || gone(pid)).await;
}

/// The real chooser reads what the portal writes: its check mode parses and sanitises each
/// method's request as the dialog does, and answers "cancelled" (a request it could not read
/// would be 2). It is found next to the portal binary when the workspace is built; without it
/// there is nothing to check.
#[tokio::test]
async fn the_real_chooser_reads_the_portals_requests() {
    let real = Path::new(PORTAL).with_file_name("skarn-file-chooser");
    if !real.exists() {
        eprintln!("{} is not built: skipped (cargo build --workspace)", real.display());
        return;
    }
    let portal = Portal::start_with(parenting(), "check", |command| {
        command.env("FAKE_CHOOSER_REAL", &real);
    })
    .await;
    portal.know_parent();
    assert_eq!(portal.call("OpenFile", open_options()).await, (1, Results::new()));
    let save = vec![
        ("current_name", Value::from("report.pdf")),
        ("current_file", Value::from(b"/tmp/r\xe9port.pdf\0".to_vec())),
        ("filters", Value::from(vec![images()])),
        ("current_filter", Value::from(Structure::from(images()))),
    ];
    assert_eq!(portal.call("SaveFile", save).await, (1, Results::new()));
    let files = vec![
        ("current_folder", Value::from(b"/tmp\0".to_vec())),
        ("files", Value::from(vec![b"a.txt\0".to_vec(), b"\xff.bin\0".to_vec()])),
        ("choices", Value::from(choices())),
    ];
    assert_eq!(portal.call("SaveFiles", files).await, (1, Results::new()));
    portal.terminate().await;
}

/*
 * Through xdg-desktop-portal
 */

/// The installed frontend.
const FRONTEND: &str = "/usr/lib/xdg-desktop-portal";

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

/// The milestone path through the real frontend (xdg-desktop-portal 1.22, installed), on the
/// private bus with the data files of `data/`: the example opens files through the frontend,
/// which routes FileChooser to this portal, whose chooser answers, and the example prints the
/// files. Ignored by default: it needs the installed frontend and the example built
/// (`cargo test -p xdg-desktop-portal-skarn --test file_chooser -- --ignored`).
#[tokio::test]
#[ignore]
async fn the_example_opens_files_through_the_frontend() {
    let example = std::env::current_exe()
        .unwrap()
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .join("examples/file_chooser");
    assert!(example.exists(), "build the example first: {}", example.display());
    let portal = Portal::start(parenting(), "ok").await;

    // The frontend's test directory takes the place of both /usr/share/xdg-desktop-portal/portals
    // (skarn.portal) and the configuration directories (skarn-portals.conf, for the desktop
    // skarn).
    let data = Path::new(env!("CARGO_MANIFEST_DIR")).join("../data");
    let portals = portal.dirs.run.join("portals");
    std::fs::create_dir_all(&portals).unwrap();
    for file in ["skarn.portal", "skarn-portals.conf"] {
        std::fs::copy(data.join(file), portals.join(file)).unwrap();
    }
    let mut frontend = Command::new(FRONTEND)
        .arg("--verbose")
        .env_clear()
        .env("DBUS_SESSION_BUS_ADDRESS", portal.bus.address())
        .env("XDG_RUNTIME_DIR", &portal.dirs.run)
        .env("XDG_CONFIG_HOME", &portal.dirs.config)
        .env("XDG_DATA_HOME", portal.dirs.run.join("data"))
        .env("XDG_CURRENT_DESKTOP", "skarn")
        .env("XDG_DESKTOP_PORTAL_DIR", &portals)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let frontend_log = lines(frontend.stderr.take().unwrap());
    let dbus = zbus::fdo::DBusProxy::new(&portal.client).await.unwrap();
    let deadline = Instant::now() + PATIENCE;
    while dbus
        .get_name_owner("org.freedesktop.portal.Desktop".try_into().unwrap())
        .await
        .is_err()
    {
        assert!(Instant::now() < deadline, "the frontend did not start");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    let example = |args: &'static [&'static str]| {
        let app = Command::new(&example)
            .args(args)
            .env_clear()
            .env("DBUS_SESSION_BUS_ADDRESS", portal.bus.address())
            .env("XDG_RUNTIME_DIR", &portal.dirs.run)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .unwrap();
        tokio::task::spawn_blocking(move || app.wait_with_output().unwrap())
    };
    let opened = within(
        "the example",
        example(&["open", "--multiple", "--filter", "Images=*.png", "--choices"]),
    )
    .await
    .unwrap();
    let request = recorded(&portal);
    let saved = within(
        "the example",
        example(&["save-files", "--folder", "/tmp", "--file", "a b.png", "--file", "c.bin"]),
    )
    .await
    .unwrap();
    let _ = frontend.kill();
    let _ = frontend.wait();
    for output in [&opened, &saved] {
        if !output.status.success() {
            for line in frontend_log.try_iter() {
                eprintln!("frontend: {line}");
            }
            panic!("the example failed: {}", String::from_utf8_lossy(&output.stdout));
        }
        let stdout = String::from_utf8_lossy(&output.stdout);
        let printed: Vec<&str> = stdout.lines().collect();
        assert!(
            printed.contains(&"file:///tmp/skarn%20test/a%20b.png") && printed.contains(&"file:///tmp/%FF.bin"),
            "{stdout}"
        );
    }
    assert!(String::from_utf8_lossy(&opened.stdout).contains("choice encoding: utf8"));
    assert_eq!(
        (request.kind, request.options.multiple),
        (RequestKind::OpenFile, Some(true))
    );
    let request = recorded(&portal);
    assert_eq!(request.kind, RequestKind::SaveFiles);
    assert_eq!(
        request.options.files,
        Some(vec![FsPath::Utf8("a b.png".into()), FsPath::Utf8("c.bin".into())])
    );
    assert_eq!(request.options.current_folder, Some(FsPath::Utf8("/tmp".into())));
    portal.terminate().await;
}
