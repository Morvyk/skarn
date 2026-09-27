//! Desktop notifications on Skarn's behalf (`skarn_notifier_v1`, shell contract 03 §13.4).
//!
//! Skarn has no D-Bus connection of its own, so it hands each notification to the portal, which
//! passes it to the session bus's `org.freedesktop.Notifications` server (the Quickshell port's,
//! in the user's session) and answers Skarn exactly once: `sent` when the server took it,
//! `failed` otherwise, with the reason for Skarn's log. Everything here runs on the D-Bus side's
//! runtime, each notification on a task of its own, so that a slow or activating server holds
//! up neither the media thread nor the other D-Bus work.
//!
//! The server's capabilities are asked once and kept, until a `Notify` fails: the body is
//! escaped for `& < >` only when the server reads markup (`body-markup`), and the actions are
//! offered only when it shows them (`actions`); otherwise the body is plain text and the
//! notification has no buttons.
//!
//! The actions are the portal's to carry out, since Skarn hears nothing back. They are
//! remembered per notification id, and forgotten on `NotificationClosed` (or, for a server that
//! never closes, once [`MAX_SHOWN`] newer ones are remembered). Only an action this portal
//! offered for that id is carried out, and only on the signals of the server's current owner:
//!
//! * `default` ("Open") runs `xdg-open <file>`;
//! * `show-in-folder` calls `org.freedesktop.FileManager1.ShowItems` (Dolphin, Nautilus), or
//!   runs `xdg-open <directory>` when no file manager owns or can activate that name, or it
//!   fails.
//!
//! `xdg-open` runs detached, in a process group of its own with its stdio on `/dev/null`, in the
//! portal's environment overlaid with the variables Skarn last exported (`WAYLAND_DISPLAY`,
//! `DISPLAY`, `XDG_CURRENT_DESKTOP`, …; an empty value unsets). The portal itself is connected
//! through `WAYLAND_SOCKET`, which the viewer must not inherit: it finds Skarn through the
//! exported display instead.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::StreamExt;
use skarn_file_chooser::uri::file_uri;
use zbus::Connection;
use zbus::fdo;
use zbus::names::BusName;
use zbus::proxy::CacheProperties;
use zbus::zvariant::Value;

use crate::media::api::{NotifyActions, NotifyRequest};

/// The notification server's well-known name.
pub const NOTIFICATIONS: &str = "org.freedesktop.Notifications";

/// The file manager's well-known name.
pub const FILE_MANAGER: &str = "org.freedesktop.FileManager1";

/// The reason Skarn gets when nobody serves notifications.
pub const NO_SERVER: &str = "no org.freedesktop.Notifications";

/// The action id of "Open", which a server also invokes when the notification is clicked.
pub const ACTION_OPEN: &str = "default";

/// The action id of "Show in Folder".
pub const ACTION_SHOW_IN_FOLDER: &str = "show-in-folder";

/// How many notifications with actions are remembered at most: a server that never sends
/// `NotificationClosed` must not make the portal remember every screenshot of the session.
pub const MAX_SHOWN: usize = 64;

/// How long a call to the notification server or the file manager may take. The server may be
/// activated for the call; dbus-daemon gives up on an activation after 25 seconds itself.
const CALL_TIMEOUT: Duration = Duration::from_secs(30);

/// The notification server, as far as the portal uses it.
#[zbus::proxy(
    interface = "org.freedesktop.Notifications",
    default_service = "org.freedesktop.Notifications",
    default_path = "/org/freedesktop/Notifications"
)]
trait Notifications {
    /// What the server can do (`actions`, `body-markup`, …).
    fn get_capabilities(&self) -> zbus::Result<Vec<String>>;

    /// Shows a notification and answers with its id.
    #[allow(clippy::too_many_arguments)]
    fn notify(
        &self,
        app_name: &str,
        replaces_id: u32,
        app_icon: &str,
        summary: &str,
        body: &str,
        actions: &[&str],
        hints: HashMap<&str, Value<'_>>,
        expire_timeout: i32,
    ) -> zbus::Result<u32>;

    /// The user invoked action `action_key` of notification `id`.
    #[zbus(signal)]
    fn action_invoked(&self, id: u32, action_key: &str) -> zbus::Result<()>;

    /// Notification `id` is gone.
    #[zbus(signal)]
    fn notification_closed(&self, id: u32, reason: u32) -> zbus::Result<()>;
}

/// The file manager's interface, as far as "Show in Folder" needs it.
#[zbus::proxy(
    interface = "org.freedesktop.FileManager1",
    default_service = "org.freedesktop.FileManager1",
    default_path = "/org/freedesktop/FileManager1"
)]
trait FileManager1 {
    /// Opens the folders of `uris` with those items selected.
    fn show_items(&self, uris: &[&str], startup_id: &str) -> zbus::Result<()>;
}

/// What the portal uses of the server's capabilities.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ServerCaps {
    /// The server shows actions (`actions`).
    pub actions: bool,
    /// The server reads the body as markup (`body-markup`).
    pub body_markup: bool,
}

impl ServerCaps {
    /// The flags among the `GetCapabilities` answer `names`.
    pub fn from_names<S: AsRef<str>>(names: &[S]) -> Self {
        let has = |wanted: &str| names.iter().any(|name| name.as_ref() == wanted);
        ServerCaps {
            actions: has("actions"),
            body_markup: has("body-markup"),
        }
    }
}

/// The arguments of one `Notify`, built from Skarn's request for a server with `caps`.
#[derive(Clone, Debug, PartialEq)]
pub struct NotifyArgs {
    pub app_name: String,
    pub app_icon: String,
    pub summary: String,
    pub body: String,
    /// Id, label, id, label, …
    pub actions: Vec<&'static str>,
    /// The hints: `image-path` and `x-kde-urls` as strings, `urgency` as a byte.
    pub hints: Vec<(&'static str, Value<'static>)>,
    pub expire_timeout: i32,
    /// The file the actions act on, when there are any.
    pub file: Option<PathBuf>,
    /// The actions offered.
    pub offered: NotifyActions,
}

impl NotifyArgs {
    /// Builds the arguments: the body escaped only for a server that reads markup, the actions
    /// only for one that shows them and only with an absolute file, the image and the file as
    /// `file://` URIs.
    pub fn new(request: &NotifyRequest, caps: ServerCaps) -> Self {
        let file = Some(PathBuf::from(&request.file)).filter(|file| file.is_absolute());
        let target = file.as_deref().and_then(file_uri);
        let mut offered = NotifyActions::empty();
        let mut actions = Vec::new();
        if caps.actions && file.is_some() {
            if request.actions.contains(NotifyActions::OPEN) {
                offered |= NotifyActions::OPEN;
                actions.extend([ACTION_OPEN, "Open"]);
            }
            if request.actions.contains(NotifyActions::SHOW_IN_FOLDER) {
                offered |= NotifyActions::SHOW_IN_FOLDER;
                actions.extend([ACTION_SHOW_IN_FOLDER, "Show in Folder"]);
            }
        }
        let mut hints: Vec<(&'static str, Value<'static>)> = Vec::new();
        if let Some(uri) = file_uri(Path::new(&request.image)) {
            hints.push(("image-path", Value::from(uri)));
        }
        if let Some(uri) = target {
            hints.push(("x-kde-urls", Value::from(vec![uri])));
        }
        hints.push(("urgency", Value::U8(request.urgency as u8)));
        NotifyArgs {
            app_name: request.app_name.clone(),
            app_icon: request.app_icon.clone(),
            summary: request.summary.clone(),
            body: if caps.body_markup {
                escape_markup(&request.body)
            } else {
                request.body.clone()
            },
            actions,
            hints,
            expire_timeout: request.timeout,
            file: file.filter(|_| !offered.is_empty()),
            offered,
        }
    }
}

/// `text` with `&`, `<` and `>` escaped, so that a server that reads the body as markup shows
/// it as it is.
pub fn escape_markup(text: &str) -> String {
    let mut escaped = String::with_capacity(text.len());
    for char in text.chars() {
        match char {
            '&' => escaped.push_str("&amp;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            char => escaped.push(char),
        }
    }
    escaped
}

/// A notification whose actions the user may still invoke.
#[derive(Clone, Debug)]
struct Shown {
    id: u32,
    file: PathBuf,
    offered: NotifyActions,
}

/// What the signal task and the notifications share.
#[derive(Debug, Default)]
struct Shared {
    /// The notifications with actions, oldest first.
    shown: VecDeque<Shown>,
    /// The variables Skarn exported, merged batch after batch; an empty value unsets.
    environment: BTreeMap<String, String>,
}

/// The portal's notifications: the server's capabilities, the notifications with actions and the
/// session environment their programs run in. Part of the [`crate::dbus::PortalCore`].
#[derive(Debug)]
pub struct Notifier {
    shared: Arc<Mutex<Shared>>,
    /// The server's capabilities, asked once; cleared when a `Notify` fails, since the server
    /// may have been replaced.
    caps: tokio::sync::Mutex<Option<ServerCaps>>,
    /// Set once the signal task follows the server's signals.
    listening: tokio::sync::OnceCell<()>,
}

impl Notifier {
    /// Notifications whose programs start with the variables of `environment`, the first batch.
    pub fn new(environment: &[(String, String)]) -> Self {
        let notifier = Notifier {
            shared: Arc::default(),
            caps: tokio::sync::Mutex::new(None),
            listening: tokio::sync::OnceCell::new(),
        };
        notifier.export(environment);
        notifier
    }

    /// Takes in one batch of exported variables (an empty value unsets).
    pub fn export(&self, batch: &[(String, String)]) {
        let mut shared = self.shared.lock().unwrap();
        for (name, value) in batch {
            shared.environment.insert(name.clone(), value.clone());
        }
    }

    /// Shows `request` on `conn`'s notification server; `Err` holds the reason for Skarn.
    pub async fn show(&self, conn: &Connection, request: &NotifyRequest) -> Result<(), String> {
        let proxy = NotificationsProxy::builder(conn)
            .cache_properties(CacheProperties::No)
            .build()
            .await
            .map_err(|err| err.to_string())?;
        self.listen(conn, &proxy).await;
        let caps = self.caps(&proxy).await?;
        let args = NotifyArgs::new(request, caps);
        let hints: HashMap<&str, Value<'_>> = args.hints.iter().map(|(name, value)| (*name, value.clone())).collect();
        let call = proxy.notify(
            &args.app_name,
            0,
            &args.app_icon,
            &args.summary,
            &args.body,
            &args.actions,
            hints,
            args.expire_timeout,
        );
        let id = match timed(call).await {
            Ok(id) => id,
            Err(reason) => {
                *self.caps.lock().await = None;
                return Err(reason);
            }
        };
        tracing::debug!(
            id,
            summary = args.summary,
            "the notification server took a notification"
        );
        if let Some(file) = args.file {
            let mut shared = self.shared.lock().unwrap();
            shared.shown.retain(|shown| shown.id != id);
            if shared.shown.len() >= MAX_SHOWN {
                shared.shown.pop_front();
            }
            shared.shown.push_back(Shown {
                id,
                file,
                offered: args.offered,
            });
        }
        Ok(())
    }

    /// The server's capabilities, asked the first time.
    async fn caps(&self, proxy: &NotificationsProxy<'_>) -> Result<ServerCaps, String> {
        let mut cached = self.caps.lock().await;
        if let Some(caps) = *cached {
            return Ok(caps);
        }
        let names = timed(proxy.get_capabilities()).await?;
        let caps = ServerCaps::from_names(&names);
        tracing::debug!("the notification server's capabilities: {}", names.join(" "));
        *cached = Some(caps);
        Ok(caps)
    }

    /// Starts following the server's `ActionInvoked` and `NotificationClosed`, once, before the
    /// first notification goes out. The proxy's signal streams follow the name's owner, so no
    /// other peer can invoke an action.
    async fn listen(&self, conn: &Connection, proxy: &NotificationsProxy<'_>) {
        let result = self
            .listening
            .get_or_try_init(|| async {
                let invoked = proxy.receive_action_invoked().await?;
                let closed = proxy.receive_notification_closed().await?;
                tokio::spawn(follow(conn.clone(), self.shared.clone(), invoked, closed));
                Ok::<(), zbus::Error>(())
            })
            .await;
        if let Err(err) = result {
            tracing::warn!("cannot follow the notification server's actions: {err}");
        }
    }
}

/// Awaits a call for at most [`CALL_TIMEOUT`]; the error is the reason Skarn gets.
async fn timed<T>(call: impl Future<Output = zbus::Result<T>>) -> Result<T, String> {
    match tokio::time::timeout(CALL_TIMEOUT, call).await {
        Ok(result) => result.map_err(|err| reason(&err)),
        Err(_) => Err(format!("{NOTIFICATIONS} did not answer")),
    }
}

/// The reason for Skarn's log: [`NO_SERVER`] when nobody owns the name and none can be
/// activated.
fn reason(err: &zbus::Error) -> String {
    const UNKNOWN: [&str; 2] = [
        "org.freedesktop.DBus.Error.ServiceUnknown",
        "org.freedesktop.DBus.Error.NameHasNoOwner",
    ];
    let unknown = match err {
        zbus::Error::MethodError(name, _, _) => UNKNOWN.contains(&name.as_str()),
        zbus::Error::FDO(err) => matches!(**err, fdo::Error::ServiceUnknown(_) | fdo::Error::NameHasNoOwner(_)),
        _ => false,
    };
    if unknown { NO_SERVER.to_owned() } else { err.to_string() }
}

/// The signal task: carries out the actions the user invokes, forgets closed notifications.
/// It ends with the connection.
async fn follow(
    conn: Connection,
    shared: Arc<Mutex<Shared>>,
    invoked: ActionInvokedStream,
    closed: NotificationClosedStream,
) {
    let mut invoked = invoked.fuse();
    let mut closed = closed.fuse();
    loop {
        tokio::select! {
            Some(signal) = invoked.next() => {
                let Ok(args) = signal.args() else {
                    continue;
                };
                let (id, key) = (args.id, args.action_key.to_owned());
                let found = {
                    let shared = shared.lock().unwrap();
                    let shown = shared.shown.iter().find(|shown| shown.id == id).cloned();
                    shown.map(|shown| (shown, shared.environment.clone()))
                };
                let Some((shown, environment)) = found else {
                    tracing::debug!(id, key, "an action of a notification the portal does not know");
                    continue;
                };
                match key.as_str() {
                    ACTION_OPEN if shown.offered.contains(NotifyActions::OPEN) => {
                        xdg_open(shown.file.into_os_string(), &environment);
                    }
                    ACTION_SHOW_IN_FOLDER if shown.offered.contains(NotifyActions::SHOW_IN_FOLDER) => {
                        tokio::spawn(show_in_folder(conn.clone(), shown.file, environment));
                    }
                    _ => tracing::debug!(id, key, "an action the portal did not offer"),
                }
            }
            Some(signal) = closed.next() => {
                if let Ok(args) = signal.args() {
                    shared.lock().unwrap().shown.retain(|shown| shown.id != args.id);
                }
            }
            else => break,
        }
    }
}

/// Shows `file` in the file manager, or opens its directory when there is none.
async fn show_in_folder(conn: Connection, file: PathBuf, environment: BTreeMap<String, String>) {
    match file_manager_call(&conn, &file).await {
        Ok(()) => return,
        Err(Some(err)) => tracing::warn!("{FILE_MANAGER} cannot show {}: {err}", file.display()),
        Err(None) => tracing::debug!("no {FILE_MANAGER}: opening the directory instead"),
    }
    let directory = file.parent().unwrap_or(Path::new("/"));
    xdg_open(directory.as_os_str().to_owned(), &environment);
}

/// Calls `ShowItems` for `file`. `Err(None)` when no file manager owns or can activate the
/// name, `Err(Some(_))` when the call failed.
async fn file_manager_call(conn: &Connection, file: &Path) -> Result<(), Option<String>> {
    let bus = fdo::DBusProxy::new(conn).await.map_err(|err| Some(err.to_string()))?;
    let name = BusName::from_static_str(FILE_MANAGER).expect("a valid bus name");
    let owned = bus.name_has_owner(name).await.unwrap_or(false);
    let activatable = owned
        || bus
            .list_activatable_names()
            .await
            .is_ok_and(|names| names.iter().any(|known| known.as_str() == FILE_MANAGER));
    if !activatable {
        return Err(None);
    }
    let uri = file_uri(file).ok_or_else(|| Some("not an absolute path".to_owned()))?;
    let proxy = FileManager1Proxy::builder(conn)
        .cache_properties(CacheProperties::No)
        .build()
        .await
        .map_err(|err| Some(err.to_string()))?;
    match tokio::time::timeout(CALL_TIMEOUT, proxy.show_items(&[uri.as_str()], "")).await {
        Ok(result) => result.map_err(|err| Some(err.to_string())),
        Err(_) => Err(Some("no answer".to_owned())),
    }
}

/// Runs `xdg-open target` detached: its own process group, stdio on `/dev/null`, the portal's
/// environment overlaid with `environment` (an empty value unsets), without the portal's
/// `WAYLAND_SOCKET`. The process is reaped on a task of its own.
fn xdg_open(target: OsString, environment: &BTreeMap<String, String>) {
    let mut command = tokio::process::Command::new("xdg-open");
    command
        .arg(&target)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .current_dir(dirs::home_dir().unwrap_or_else(|| PathBuf::from("/")))
        .process_group(0)
        .env_remove("WAYLAND_SOCKET");
    for (name, value) in environment {
        if value.is_empty() {
            command.env_remove(name);
        } else {
            command.env(name, value);
        }
    }
    match command.spawn() {
        Ok(mut child) => {
            tracing::debug!("xdg-open {}", Path::new(&target).display());
            tokio::spawn(async move {
                let _ = child.wait().await;
            });
        }
        Err(err) => tracing::warn!("cannot run xdg-open {}: {err}", Path::new(&target).display()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::media::api::NotifyUrgency;

    fn request() -> NotifyRequest {
        NotifyRequest {
            app_name: "Screenshot".into(),
            app_icon: "applets-screenshooter".into(),
            summary: "Screenshot saved".into(),
            body: "Saved as <a & b>.png".into(),
            image: "/tmp/shots/a b.png".into(),
            file: "/tmp/shots/a b.png".into(),
            actions: NotifyActions::all(),
            urgency: NotifyUrgency::Critical,
            timeout: -1,
        }
    }

    #[test]
    fn capabilities_are_read_by_name() {
        assert_eq!(
            ServerCaps::from_names(&["body", "actions", "body-markup"]),
            ServerCaps {
                actions: true,
                body_markup: true
            }
        );
        assert_eq!(ServerCaps::from_names::<&str>(&[]), ServerCaps::default());
    }

    #[test]
    fn markup_is_escaped_for_three_characters() {
        assert_eq!(escape_markup("a<b>&c'\"d"), "a&lt;b&gt;&amp;c'\"d");
    }

    #[test]
    fn arguments_follow_the_server() {
        let plain = NotifyArgs::new(&request(), ServerCaps::default());
        assert_eq!(plain.body, "Saved as <a & b>.png");
        assert!(plain.actions.is_empty());
        assert_eq!(plain.offered, NotifyActions::empty());
        assert_eq!(plain.file, None);
        assert_eq!(
            plain.hints,
            [
                ("image-path", Value::from("file:///tmp/shots/a%20b.png")),
                ("x-kde-urls", Value::from(vec!["file:///tmp/shots/a%20b.png"])),
                ("urgency", Value::U8(2)),
            ]
        );

        let rich = NotifyArgs::new(
            &request(),
            ServerCaps {
                actions: true,
                body_markup: true,
            },
        );
        assert_eq!(rich.body, "Saved as &lt;a &amp; b&gt;.png");
        assert_eq!(rich.actions, ["default", "Open", "show-in-folder", "Show in Folder"]);
        assert_eq!(rich.file.as_deref(), Some(Path::new("/tmp/shots/a b.png")));
    }

    #[test]
    fn no_file_no_actions() {
        let caps = ServerCaps {
            actions: true,
            body_markup: false,
        };
        let args = NotifyArgs::new(
            &NotifyRequest {
                image: String::new(),
                file: String::new(),
                ..request()
            },
            caps,
        );
        assert!(args.actions.is_empty());
        assert_eq!(args.hints, [("urgency", Value::U8(2))]);
        // A relative path is none either.
        let args = NotifyArgs::new(
            &NotifyRequest {
                file: "shots/a.png".into(),
                ..request()
            },
            caps,
        );
        assert!(args.actions.is_empty());
        assert_eq!(args.file, None);
    }
}
