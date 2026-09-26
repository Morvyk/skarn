//! Notifications on Skarn's behalf (shell contract 03 §16.5): the fake Skarn (`common/skarn.rs`)
//! sends `skarn_notifier_v1.notify` to the real media thread, whose D-Bus side shows it on a
//! private bus, where the test serves a fake `org.freedesktop.Notifications` that records every
//! `Notify` and says what it can do, and a fake `org.freedesktop.FileManager1`. `xdg-open` is a
//! fixture script found first on the `PATH` Skarn exports, which writes what it was asked to
//! open and the display it was given to a marker file.
//!
//! Nothing reaches the desktop's session bus, notification server, file manager or compositor.

mod common;

use std::collections::HashMap;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use common::skarn::{Notification, Setup};
use common::{FakeSkarn, PATIENCE, PrivateBus, config};
use tokio::sync::oneshot;
use wayland_client::Connection as WaylandConnection;
use xdg_desktop_portal_skarn::Exit;
use xdg_desktop_portal_skarn::dbus::{self, PortalCore};
use xdg_desktop_portal_skarn::media::{self, MediaThread, api};
use zbus::Connection;
use zbus::zvariant::OwnedValue;

/// One `Notify` as the fake server received it.
#[derive(Clone, Debug)]
struct Notify {
    app_name: String,
    replaces_id: u32,
    app_icon: String,
    summary: String,
    body: String,
    actions: Vec<String>,
    hints: HashMap<String, OwnedValue>,
    expire_timeout: i32,
}

/// A notification server that records what it is asked and has the capabilities it is given.
struct FakeServer {
    capabilities: Vec<String>,
    received: Arc<Mutex<Vec<Notify>>>,
}

#[zbus::interface(name = "org.freedesktop.Notifications")]
impl FakeServer {
    async fn get_capabilities(&self) -> Vec<String> {
        self.capabilities.clone()
    }

    #[allow(clippy::too_many_arguments)]
    async fn notify(
        &self,
        app_name: String,
        replaces_id: u32,
        app_icon: String,
        summary: String,
        body: String,
        actions: Vec<String>,
        hints: HashMap<String, OwnedValue>,
        expire_timeout: i32,
    ) -> u32 {
        let mut received = self.received.lock().unwrap();
        received.push(Notify {
            app_name,
            replaces_id,
            app_icon,
            summary,
            body,
            actions,
            hints,
            expire_timeout,
        });
        // Ids start at 1; a real server's are its own.
        40 + received.len() as u32
    }
}

/// A file manager that records the items it is asked to show.
struct FakeFileManager {
    shown: Arc<Mutex<Vec<Vec<String>>>>,
}

#[zbus::interface(name = "org.freedesktop.FileManager1")]
impl FakeFileManager {
    async fn show_items(&self, uris: Vec<String>, _startup_id: String) {
        self.shown.lock().unwrap().push(uris);
    }
}

/// The fake Skarn, the media thread and the D-Bus side on a private bus, as Skarn runs the
/// portal.
struct Stack {
    bus: PrivateBus,
    skarn: FakeSkarn,
    thread: Option<MediaThread>,
    stop: Option<oneshot::Sender<()>>,
    task: Option<tokio::task::JoinHandle<Exit>>,
    /// Where the `xdg-open` fixture lives and writes its marker.
    dir: tempfile::TempDir,
}

impl Stack {
    async fn start() -> Stack {
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("bin");
        std::fs::create_dir(&bin).unwrap();
        let marker = dir.path().join("opened");
        let script = bin.join("xdg-open");
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\nprintf '%s\\n%s\\n' \"$1\" \"$WAYLAND_DISPLAY\" > '{0}.tmp' && mv '{0}.tmp' '{0}'\n",
                marker.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let path = format!("{}:{}", bin.display(), std::env::var("PATH").unwrap_or_default());
        let mut environment = Setup::default().environment.unwrap();
        environment.push(("PATH".into(), path));
        let (skarn, portal_end) = FakeSkarn::start(Setup {
            notifier: true,
            environment: Some(environment),
            ..Setup::default()
        });
        let bus = PrivateBus::start();
        let (media, events, end) = api::channels();
        let thread = media::spawn(WaylandConnection::from_socket(portal_end).unwrap(), end).unwrap();
        let core = PortalCore::new(bus.connect().await, media, config(None)).await.unwrap();
        let (stop, stopped) = oneshot::channel::<()>();
        let task = tokio::spawn(dbus::run(core, events, async move {
            let _ = stopped.await;
        }));
        let stack = Stack {
            bus,
            skarn,
            thread: Some(thread),
            stop: Some(stop),
            task: Some(task),
            dir,
        };
        stack.logged("bind skarn_notifier_v1 1").await;
        stack.logged("ready").await;
        stack
    }

    /// Waits until the fake Skarn logged `line`, without blocking the runtime the D-Bus side
    /// runs on.
    async fn logged(&self, line: &str) {
        let deadline = Instant::now() + PATIENCE;
        while !self.skarn.requests().iter().any(|request| request == line) {
            assert!(
                Instant::now() < deadline,
                "the portal never asked {line:?}: {:?}",
                self.skarn.requests()
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    /// Serves a notification server with `capabilities`; returns what it receives.
    async fn server(&self, capabilities: &[&str]) -> (Connection, Arc<Mutex<Vec<Notify>>>) {
        let received = Arc::default();
        let server = FakeServer {
            capabilities: capabilities.iter().map(|name| (*name).to_owned()).collect(),
            received: Arc::clone(&received),
        };
        let conn = zbus::connection::Builder::address(self.bus.address())
            .unwrap()
            .name("org.freedesktop.Notifications")
            .unwrap()
            .serve_at("/org/freedesktop/Notifications", server)
            .unwrap()
            .build()
            .await
            .unwrap();
        (conn, received)
    }

    /// Sends `notification` from Skarn and returns its serial.
    fn notify(&self, notification: Notification) -> u32 {
        self.skarn.query(move |skarn, _| skarn.notify(notification))
    }

    /// What the `xdg-open` fixture was asked to open, and the `WAYLAND_DISPLAY` it had.
    async fn opened(&self) -> (String, String) {
        let marker = self.dir.path().join("opened");
        let text = eventually("xdg-open to run", || std::fs::read_to_string(&marker).ok()).await;
        let mut lines = text.lines().map(str::to_owned);
        (lines.next().unwrap(), lines.next().unwrap_or_default())
    }

    fn marker(&self) -> PathBuf {
        self.dir.path().join("opened")
    }

    async fn shut_down(mut self) {
        let _ = self.stop.take().unwrap().send(());
        let exit = common::within("the D-Bus side to end", self.task.take().unwrap()).await;
        assert_eq!(exit.unwrap(), Exit::Normal);
        assert!(
            self.thread.take().unwrap().join(PATIENCE),
            "the media thread did not end"
        );
    }
}

/// Polls `check` until it gives something, failing after [`PATIENCE`] with `what`.
async fn eventually<T>(what: &str, mut check: impl FnMut() -> Option<T>) -> T {
    let deadline = Instant::now() + PATIENCE;
    loop {
        if let Some(found) = check() {
            return found;
        }
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

/// The only notification `received` holds, once it holds one.
async fn only(received: &Arc<Mutex<Vec<Notify>>>) -> Notify {
    eventually("a Notify", || received.lock().unwrap().first().cloned()).await
}

fn string(value: &OwnedValue) -> String {
    String::try_from(value.clone()).unwrap()
}

/// A screenshot file with a space and markup characters in its name, in `dir`.
fn shot(dir: &Path) -> PathBuf {
    let shots = dir.join("Screen shots");
    std::fs::create_dir_all(&shots).unwrap();
    let file = shots.join("a<b>&c.png");
    std::fs::write(&file, b"png").unwrap();
    file
}

#[tokio::test]
async fn a_plain_server_gets_text_and_no_actions() {
    let stack = Stack::start().await;
    let (_server, received) = stack.server(&["body"]).await;
    let file = shot(stack.dir.path());
    let serial = stack.notify(Notification::saved(file.to_str().unwrap()));
    assert_eq!(serial, 1);
    stack.logged("sent 1").await;

    let notify = only(&received).await;
    assert_eq!(notify.app_name, "Screenshot");
    assert_eq!(notify.replaces_id, 0);
    assert_eq!(notify.app_icon, "applets-screenshooter");
    assert_eq!(notify.summary, "Screenshot copied");
    // Shown as text: nothing to escape.
    assert_eq!(notify.body, "Saved as a<b>&c.png");
    assert!(notify.actions.is_empty(), "{:?}", notify.actions);
    assert_eq!(notify.expire_timeout, -1);
    let uri = format!("file://{}/Screen%20shots/a%3Cb%3E&c.png", stack.dir.path().display());
    assert_eq!(string(&notify.hints["image-path"]), uri);
    assert_eq!(
        Vec::<String>::try_from(notify.hints["x-kde-urls"].clone()).unwrap(),
        [uri]
    );
    assert_eq!(u8::try_from(notify.hints["urgency"].clone()).unwrap(), 1);
    stack.shut_down().await;
}

#[tokio::test]
async fn a_rich_server_gets_markup_and_actions() {
    let stack = Stack::start().await;
    let (_server, received) = stack.server(&["actions", "body", "body-markup"]).await;
    let file = shot(stack.dir.path());
    let mut notification = Notification::saved(file.to_str().unwrap());
    notification.image = String::new();
    notification.urgency = skarn_protocols::portal::v1::server::skarn_notifier_v1::Urgency::Critical;
    notification.timeout = 5000;
    stack.notify(notification);
    stack.logged("sent 1").await;

    let notify = only(&received).await;
    assert_eq!(notify.body, "Saved as a&lt;b&gt;&amp;c.png");
    assert_eq!(notify.actions, ["default", "Open", "show-in-folder", "Show in Folder"]);
    assert_eq!(notify.expire_timeout, 5000);
    assert!(!notify.hints.contains_key("image-path"), "no image, no image-path");
    assert_eq!(u8::try_from(notify.hints["urgency"].clone()).unwrap(), 2);

    // Without a file there is nothing to act on.
    let mut notification = Notification::saved(file.to_str().unwrap());
    notification.file = String::new();
    stack.notify(notification);
    stack.logged("sent 2").await;
    let second = eventually("the second Notify", || received.lock().unwrap().get(1).cloned()).await;
    assert!(second.actions.is_empty(), "{:?}", second.actions);
    assert!(!second.hints.contains_key("x-kde-urls"));
    stack.shut_down().await;
}

#[tokio::test]
async fn show_in_folder_asks_the_file_manager() {
    let stack = Stack::start().await;
    let (server, received) = stack.server(&["actions", "body"]).await;
    let shown = Arc::new(Mutex::new(Vec::new()));
    let _file_manager = zbus::connection::Builder::address(stack.bus.address())
        .unwrap()
        .name("org.freedesktop.FileManager1")
        .unwrap()
        .serve_at(
            "/org/freedesktop/FileManager1",
            FakeFileManager {
                shown: Arc::clone(&shown),
            },
        )
        .unwrap()
        .build()
        .await
        .unwrap();
    let file = shot(stack.dir.path());
    stack.notify(Notification::saved(file.to_str().unwrap()));
    stack.logged("sent 1").await;
    only(&received).await;

    emit_action(&server, 41, "show-in-folder").await;
    let uris = eventually("ShowItems", || shown.lock().unwrap().first().cloned()).await;
    assert_eq!(
        uris,
        [format!(
            "file://{}/Screen%20shots/a%3Cb%3E&c.png",
            stack.dir.path().display()
        )]
    );
    assert!(!stack.marker().exists(), "xdg-open ran beside the file manager");
    stack.shut_down().await;
}

#[tokio::test]
async fn open_runs_xdg_open_in_the_session_environment() {
    let stack = Stack::start().await;
    let (server, received) = stack.server(&["actions", "body"]).await;
    let file = shot(stack.dir.path());
    stack.notify(Notification::saved(file.to_str().unwrap()));
    stack.logged("sent 1").await;
    only(&received).await;

    // Another peer cannot invoke it, and an id the portal does not know does nothing.
    let intruder = stack.bus.connect().await;
    emit_action(&intruder, 41, "default").await;
    emit_action(&server, 99, "default").await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(!stack.marker().exists(), "xdg-open ran for a foreign signal");

    emit_action(&server, 41, "default").await;
    let (opened, display) = stack.opened().await;
    assert_eq!(opened, file.to_str().unwrap());
    // The display Skarn exported, not the portal's own connection.
    assert_eq!(display, "wayland-1");
    stack.shut_down().await;
}

#[tokio::test]
async fn show_in_folder_without_a_file_manager_opens_the_directory() {
    let stack = Stack::start().await;
    let (server, received) = stack.server(&["actions"]).await;
    let file = shot(stack.dir.path());
    stack.notify(Notification::saved(file.to_str().unwrap()));
    stack.logged("sent 1").await;
    only(&received).await;

    emit_action(&server, 41, "show-in-folder").await;
    let (opened, _) = stack.opened().await;
    assert_eq!(opened, file.parent().unwrap().to_str().unwrap());
    stack.shut_down().await;
}

#[tokio::test]
async fn no_notification_server_fails() {
    let stack = Stack::start().await;
    stack.notify(Notification::saved("/tmp/none.png"));
    stack.logged("failed 1 no org.freedesktop.Notifications").await;
    // Each notification is answered: the next fails the same way, with its own serial.
    stack.notify(Notification::saved("/tmp/none.png"));
    stack.logged("failed 2 no org.freedesktop.Notifications").await;
    stack.shut_down().await;
}

/// Emits `ActionInvoked(id, key)` from `conn`, as the server does when the user clicks.
async fn emit_action(conn: &Connection, id: u32, key: &str) {
    conn.emit_signal(
        None::<zbus::names::BusName<'_>>,
        "/org/freedesktop/Notifications",
        "org.freedesktop.Notifications",
        "ActionInvoked",
        &(id, key),
    )
    .await
    .unwrap();
}
