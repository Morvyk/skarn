//! The notification server (`org.freedesktop.Notifications`, specification 1.3; 01 §6.3.3,
//! §7.3.3, contract A9, A17, A18): the history Skarn replicates as the `Notifications` domain, and
//! the D-Bus side applications talk to.
//!
//! * **The name** is claimed with `DoNotQueue` before anything else (contract A16,
//!   [`super::Buses::connect`]); this service claims it again when it starts (the answer is then
//!   `AlreadyOwner`), when `[panel.notifications] enable` comes back on, and when another daemon
//!   that held it lets it go (`NameOwnerChanged` to nobody). While another program holds it the
//!   state is `Taken` and the domain is empty; `enable = false` releases it (`Disabled`).
//! * **`Notify`** runs in the object server's task: the sender's pid comes from the bus
//!   (`GetConnectionUnixProcessID`, never the forgeable `sender-pid` hint) with its ancestors, the
//!   body goes through [`markup::parse`] (contract A9: Skarn never parses markup), every string is
//!   cut to 01 §5.7's bounds, and images are decoded on the pool. Only then does the service's own
//!   loop give the notification its id, so the loop never waits for a decoder.
//! * **Ids** come from a counter persisted in `notifications.json`, increasing and wrapping to 1,
//!   never one in use. `replaces_id` replaces the notification only when the same connection sent
//!   it; from another sender, or for an id no longer shown, it is a new notification (KDE's
//!   behaviour).
//! * **Signals**: `ActivationToken` then `ActionInvoked` when Skarn invokes an action (the
//!   specification's order), then `NotificationClosed(2)` unless the notification is resident;
//!   `NotificationClosed(2)` for Skarn's dismissals, `(3)` for `CloseNotification`, `(1)` when a
//!   transient one or an old one expires. A toast that times out is not a close (01 ARC-19).
//! * **History** ([`FILE`], 0600, debounced): every entry but the transient ones (contract A18:
//!   those toast, and are removed [`TRANSIENT_LIFETIME`] after they arrived, never written),
//!   within `history_size` and `history_days`. Images are kept as PNGs under
//!   `$XDG_CACHE_HOME/skarn/panel/notif-images/` and sent again after a restart. A restored entry
//!   is `alive` while its sender is still connected (`NameHasOwner`); a sender that leaves the bus
//!   makes its entries not alive, whose actions can no longer be invoked.
//! * **Floods**: past [`FLOOD_LIMIT`] notifications within [`FLOOD_WINDOW`] from one connection,
//!   the rest are stored without `NotificationArrived` (history only, no toast); storms of
//!   replacements coalesce in the publisher.
//! * **DND** is the `Prefs` singleton's `dnd` ([`super::prefs`]), set by `SetDnd`; Skarn decides
//!   what DND means.

use std::collections::{HashMap, VecDeque};
use std::io::{Cursor, Read};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use skarn_panel_proto::common::{Unavailable, bounds};
use skarn_panel_proto::panel::{
    Answer, AppId, Domain, Event, Failure, IconRef, ImageId, ImageSizes, ImageUse, NotifAction, NotifId, Notification,
    NotificationSettings, Object, ObjectRef, Req, Service, ServiceState, Urgency,
};
use tokio::sync::{mpsc, oneshot, watch};
use tokio::time::Instant;
use zbus::zvariant::{OwnedValue, Value};

use super::apps::AppsEnv;
use super::desktop::DesktopFile;
use super::markup;
use super::prefs::PrefsStore;
use super::{NameClaim, ServiceCx, ServiceSpec};
use crate::images::{self, DecodeError, Fit, Images, Input, Limits, Origin, Pixels};
use crate::persist::{self, Debounced};

/// The bus name, object path and interface.
pub const NAME: &str = "org.freedesktop.Notifications";
pub const PATH: &str = "/org/freedesktop/Notifications";

/// The history file in the state directory, and the images' directory in the cache.
pub const FILE: &str = "notifications.json";
pub const IMAGES: &str = "notif-images";

/// What the server supports (01 §7.3.3): not `body-images` (the server would fetch what a sender
/// names) nor `sound`.
pub const CAPABILITIES: [&str; 7] = [
    "actions",
    "action-icons",
    "body",
    "body-markup",
    "body-hyperlinks",
    "icon-static",
    "persistence",
];

/// `GetServerInformation`'s name, vendor and specification version.
pub const SERVER_NAME: &str = "Skarn";
pub const SPEC_VERSION: &str = "1.3";

/// How long a transient notification stays (contract A18).
pub const TRANSIENT_LIFETIME: Duration = Duration::from_secs(60);

/// More notifications than this from one connection within [`FLOOD_WINDOW`] do not toast.
pub const FLOOD_LIMIT: usize = 20;
pub const FLOOD_WINDOW: Duration = Duration::from_secs(1);

/// How often the history is checked for entries older than `history_days`.
const PRUNE_INTERVAL: Duration = Duration::from_secs(3600);

/// The largest desktop id taken from a hint (a file name, less `.desktop`).
const MAX_APP_ID: usize = 255;

/// The largest desktop file read for an icon.
const MAX_DESKTOP_FILE: u64 = 1 << 20;

/// `NotificationClosed`'s reasons.
pub mod reason {
    pub const EXPIRED: u32 = 1;
    pub const DISMISSED: u32 = 2;
    pub const CLOSED: u32 = 3;
}

/// What the service depends on besides its context: the applications directories icons are
/// looked up in, and the transient lifetime (the tests shorten it).
#[derive(Clone, Debug)]
pub struct Options {
    pub app_dirs: Vec<PathBuf>,
    pub transient_lifetime: Duration,
}

/// The notification server, with this process's applications directories.
pub fn spec() -> ServiceSpec {
    spec_with(Options {
        app_dirs: AppsEnv::from_env().dirs,
        transient_lifetime: TRANSIENT_LIFETIME,
    })
}

/// The notification server with `options`.
pub fn spec_with(options: Options) -> ServiceSpec {
    let options = Arc::new(options);
    ServiceSpec::new(Service::Notifications, Some(Domain::Notifications), move |cx| {
        run(cx, options.clone())
    })
}

// ---------------------------------------------------------------------------------------------
// Entries and the history file
// ---------------------------------------------------------------------------------------------

/// A notification and what only the helper needs of it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct Entry {
    notification: Notification,
    /// The unique bus name of the connection that sent it.
    sender: String,
    /// The key `ActionInvoked` names for Skarn's `default`: `default`, or a single action's with
    /// an empty label.
    #[serde(default)]
    default_key: Option<String>,
    /// The PNGs (in [`IMAGES`]) the app icon and the image were kept as.
    #[serde(default)]
    icon_file: Option<String>,
    #[serde(default)]
    image_file: Option<String>,
    /// When a transient one arrived; never written.
    #[serde(skip)]
    arrived: Option<Instant>,
}

impl Entry {
    fn id(&self) -> NotifId {
        self.notification.id
    }

    fn transient(&self) -> bool {
        self.notification.transient
    }

    fn files(&self) -> impl Iterator<Item = &String> {
        self.icon_file.iter().chain(self.image_file.iter())
    }
}

/// `notifications.json`.
#[derive(Debug, Default, Serialize, Deserialize)]
struct HistoryFile {
    next_id: u32,
    entries: Vec<Entry>,
}

// ---------------------------------------------------------------------------------------------
// The D-Bus side
// ---------------------------------------------------------------------------------------------

/// A notification ready for its id.
#[derive(Debug)]
struct Incoming {
    sender: String,
    replaces_id: u32,
    entry: Entry,
}

/// What the object server asks of the service's loop.
enum Command {
    /// A new notification: its id, or `None` while the server does not serve.
    Notify(Box<Incoming>, oneshot::Sender<Option<u32>>),
    /// `CloseNotification`: whether the id existed.
    Close(u32, oneshot::Sender<bool>),
}

/// What preparing a notification needs; shared by the object server's calls. It holds no
/// connection (the call brings its own): the object server holding its connection would keep
/// both alive for ever, and the name with them.
struct Prep {
    images: Images,
    sizes: watch::Receiver<ImageSizes>,
    images_dir: PathBuf,
    app_dirs: Vec<PathBuf>,
}

/// The object at [`PATH`].
struct Server {
    commands: mpsc::UnboundedSender<Command>,
    prep: Arc<Prep>,
}

#[zbus::interface(name = "org.freedesktop.Notifications")]
impl Server {
    fn get_capabilities(&self) -> Vec<String> {
        CAPABILITIES.iter().map(|capability| (*capability).to_owned()).collect()
    }

    fn get_server_information(&self) -> (String, String, String, String) {
        (
            SERVER_NAME.to_owned(),
            SERVER_NAME.to_owned(),
            crate::VERSION.to_owned(),
            SPEC_VERSION.to_owned(),
        )
    }

    #[allow(clippy::too_many_arguments)]
    async fn notify(
        &self,
        #[zbus(header)] header: zbus::message::Header<'_>,
        #[zbus(connection)] bus: &zbus::Connection,
        app_name: String,
        replaces_id: u32,
        app_icon: String,
        summary: String,
        body: String,
        actions: Vec<String>,
        hints: HashMap<String, OwnedValue>,
        expire_timeout: i32,
    ) -> zbus::fdo::Result<u32> {
        let sender = header
            .sender()
            .map(|sender| sender.to_string())
            .ok_or_else(|| zbus::fdo::Error::Failed("a notification needs a sender".into()))?;
        let args = NotifyArgs {
            app_name,
            app_icon,
            summary,
            body,
            actions,
            hints,
            expire_timeout,
        };
        let entry = self.prep.prepare(bus, &sender, args).await;
        let (tx, rx) = oneshot::channel();
        let incoming = Incoming {
            sender,
            replaces_id,
            entry,
        };
        self.commands
            .send(Command::Notify(Box::new(incoming), tx))
            .map_err(|_| zbus::fdo::Error::Failed("the notification server is restarting".into()))?;
        match rx.await {
            Ok(Some(id)) => Ok(id),
            _ => Err(zbus::fdo::Error::Failed(
                "the notification server is not serving".into(),
            )),
        }
    }

    /// Unknown ids get an empty error, as the specification says.
    async fn close_notification(&self, id: u32) -> zbus::fdo::Result<()> {
        let (tx, rx) = oneshot::channel();
        self.commands
            .send(Command::Close(id, tx))
            .map_err(|_| zbus::fdo::Error::Failed(String::new()))?;
        match rx.await {
            Ok(true) => Ok(()),
            _ => Err(zbus::fdo::Error::Failed(String::new())),
        }
    }
}

/// `Notify`'s arguments, as sent.
struct NotifyArgs {
    app_name: String,
    app_icon: String,
    summary: String,
    body: String,
    actions: Vec<String>,
    hints: HashMap<String, OwnedValue>,
    expire_timeout: i32,
}

impl Prep {
    /// Turns `Notify`'s arguments into an entry within 01 §5.7's bounds (id 0 until the loop
    /// gives it one), with its images decoded and sent and, unless it is transient, kept.
    async fn prepare(&self, bus: &zbus::Connection, sender: &str, args: NotifyArgs) -> Entry {
        let NotifyArgs {
            app_name,
            app_icon,
            summary,
            body,
            actions,
            mut hints,
            expire_timeout,
        } = args;
        let sender_pids = sender_pids(bus, sender).await;
        let flag = |name: &str| hints.get(name).and_then(as_bool).unwrap_or(false);
        let transient = flag("transient");
        let resident = flag("resident");
        let action_icons = flag("action-icons");
        let urgency = match hints.get("urgency").and_then(as_u32) {
            Some(0) => Urgency::Low,
            Some(2) => Urgency::Critical,
            _ => Urgency::Normal,
        };
        let category = hints
            .get("category")
            .and_then(|value| as_str(value))
            .filter(|category| !category.is_empty() && category.len() <= bounds::STRING)
            .map(|category| markup::clean(category, bounds::STRING));
        let desktop_hint = hints
            .get("desktop-entry")
            .and_then(|value| as_str(value))
            .and_then(app_id);
        let (actions, default_key) = parse_actions(&actions);

        let (app_icon, icon_pixels, desktop_entry) = self.app_icon(desktop_hint, &app_name, &app_icon).await;
        let (image, image_pixels) = self.image(&mut hints).await;
        let (icon_file, image_file) = if transient {
            (None, None)
        } else {
            (self.keep(icon_pixels).await, self.keep(image_pixels).await)
        };

        let notification = Notification {
            id: NotifId(0),
            app_name: markup::clean(&app_name, bounds::STRING),
            app_icon,
            desktop_entry,
            sender_pids,
            summary: markup::clean(&summary, bounds::NOTIF_SUMMARY),
            body: markup::parse(&body),
            default_action: default_key.is_some(),
            actions,
            action_icons,
            image,
            urgency,
            category,
            resident,
            transient,
            expire_timeout_ms: expire_timeout,
            received_unix_ms: 0,
            alive: true,
        };
        Entry {
            notification,
            sender: sender.to_owned(),
            default_key,
            icon_file,
            image_file,
            arrived: None,
        }
    }

    /// The app icon (01 §6.3.3): the `desktop-entry` hint's `Icon=`, then that of the desktop
    /// entry the app name names, then `app_icon`; with the pixels decoded for a file, and the
    /// desktop entry found.
    async fn app_icon(
        &self,
        hint: Option<AppId>,
        app_name: &str,
        app_icon: &str,
    ) -> (IconRef, Option<Pixels>, Option<AppId>) {
        let by_name = app_id(&app_name.to_lowercase());
        let dirs = self.app_dirs.clone();
        let candidates: Vec<AppId> = hint.iter().chain(by_name.iter()).cloned().collect();
        let found = tokio::task::spawn_blocking(move || {
            candidates
                .into_iter()
                .find_map(|id| desktop_icon(&dirs, &id).map(|icon| (id, icon)))
        })
        .await
        .ok()
        .flatten();
        let (icon, desktop_entry) = match found {
            Some((id, icon)) => (icon, Some(id)),
            None => (app_icon.to_owned(), hint),
        };
        let (icon, pixels) = self.icon(&icon, ImageUse::NotifIcon).await;
        (icon, pixels, desktop_entry)
    }

    /// An icon string: a file (`file://` or absolute) decoded as `usage`, else a theme name.
    async fn icon(&self, icon: &str, usage: ImageUse) -> (IconRef, Option<Pixels>) {
        let icon = icon.trim();
        if let Some(path) = file_path(icon) {
            match self.decode_file(path, usage).await {
                Some((id, pixels)) => (IconRef::Image(id), Some(pixels)),
                None => (IconRef::None, None),
            }
        } else if !icon.is_empty() && icon.len() <= bounds::STRING && !icon.chars().any(char::is_control) {
            (IconRef::Name(icon.to_owned()), None)
        } else {
            (IconRef::None, None)
        }
    }

    /// The notification's image (the specification's §5.1 order): `image-data`, `image-path`,
    /// then the deprecated `icon_data`.
    async fn image(&self, hints: &mut HashMap<String, OwnedValue>) -> (Option<ImageId>, Option<Pixels>) {
        for key in ["image-data", "image_data"] {
            if let Some(value) = hints.remove(key) {
                return self.image_data(value).await;
            }
        }
        for key in ["image-path", "image_path"] {
            if let Some(path) = hints.get(key).and_then(|value| as_str(value)).and_then(file_path) {
                let path = path.to_owned();
                if let Some((id, pixels)) = self.decode_file(path, ImageUse::NotifImage).await {
                    return (Some(id), Some(pixels));
                }
            }
        }
        if let Some(value) = hints.remove("icon_data") {
            return self.image_data(value).await;
        }
        (None, None)
    }

    /// Decodes an `(iiibiiay)` hint (checked field by field by the decoder: sides ≤ 4096, 8 bits,
    /// 3 or 4 channels, a consistent rowstride and length).
    async fn image_data(&self, value: OwnedValue) -> (Option<ImageId>, Option<Pixels>) {
        type Data = (i32, i32, i32, bool, i32, i32, Vec<u8>);
        let Ok((width, height, rowstride, has_alpha, bits_per_sample, channels, data)) = Data::try_from(value) else {
            tracing::debug!("notifications: an image-data hint of the wrong type");
            return (None, None);
        };
        let side = size(self.sizes.borrow().notif_image, ImageUse::NotifImage);
        let decoded = self
            .images
            .run(move || {
                let input = Input::ImageData {
                    width,
                    height,
                    rowstride,
                    has_alpha,
                    bits_per_sample,
                    channels,
                    data: &data,
                };
                images::decode_for(input, ImageUse::NotifImage, Fit::square(side), &Limits::ICON)
            })
            .await;
        self.send(decoded, ImageUse::NotifImage, None).await
    }

    /// Reads and decodes the file at `path`; Skarn can have it again from the same file.
    async fn decode_file(&self, path: impl Into<PathBuf>, usage: ImageUse) -> Option<(ImageId, Pixels)> {
        let path = path.into();
        let side = size(self.sizes.borrow().size(usage), usage);
        let origin: Origin = Arc::new(move || {
            let bytes = read_limited(&path, Limits::PICTURE.input as u64)
                .map_err(|err| DecodeError::Failed(format!("cannot read the image: {err}")))?;
            images::decode_for(Input::Encoded(&bytes), usage, Fit::square(side), &Limits::PICTURE)
        });
        let job = origin.clone();
        let decoded = self.images.run(move || job()).await;
        match self.send(decoded, usage, Some(origin)).await {
            (Some(id), Some(pixels)) => Some((id, pixels)),
            _ => None,
        }
    }

    /// Sends decoded pixels to Skarn; the id and a copy of the pixels (to keep as a PNG).
    async fn send(
        &self,
        decoded: Result<Pixels, DecodeError>,
        usage: ImageUse,
        origin: Option<Origin>,
    ) -> (Option<ImageId>, Option<Pixels>) {
        let pixels = match decoded {
            Ok(pixels) => pixels,
            Err(err) => {
                tracing::debug!("notifications: an image not decoded: {err}");
                return (None, None);
            }
        };
        match self.images.send(usage, pixels.clone(), origin).await {
            Ok(id) => (Some(id), Some(pixels)),
            Err(err) => {
                tracing::debug!("notifications: an image not sent: {err}");
                (None, None)
            }
        }
    }

    /// Keeps `pixels` as a PNG in the images directory (once per content) and returns its file
    /// name.
    async fn keep(&self, pixels: Option<Pixels>) -> Option<String> {
        let pixels = pixels?;
        let dir = self.images_dir.clone();
        let name = format!("{}.png", hex(pixels.id()));
        let file = name.clone();
        let written = tokio::task::spawn_blocking(move || {
            let path = dir.join(&file);
            if path.exists() {
                return Ok(());
            }
            persist::write_atomic(&path, &png(&pixels)?)
        })
        .await;
        match written {
            Ok(Ok(())) => Some(name),
            Ok(Err(err)) => {
                tracing::warn!("notifications: cannot keep an image: {err}");
                None
            }
            Err(_) => None,
        }
    }
}

/// The sender's pid as the bus knows it, then its ancestors (contract §1.5).
async fn sender_pids(bus: &zbus::Connection, sender: &str) -> Vec<u32> {
    let pid = async {
        let proxy = zbus::fdo::DBusProxy::new(bus).await.ok()?;
        let name = zbus::names::BusName::try_from(sender).ok()?;
        proxy.get_connection_unix_process_id(name).await.ok()
    };
    match pid.await {
        Some(pid) => super::audio::with_ancestors(pid, parent_pid),
        None => Vec::new(),
    }
}

/// `ImageSizes`' size for `usage`.
trait SizeFor {
    fn size(&self, usage: ImageUse) -> u32;
}

impl SizeFor for ImageSizes {
    fn size(&self, usage: ImageUse) -> u32 {
        match usage {
            ImageUse::NotifIcon => self.notif_icon,
            _ => self.notif_image,
        }
    }
}

/// The size to decode at: what Skarn asked for, or the use's largest before it said.
fn size(asked: u32, usage: ImageUse) -> u32 {
    if asked == 0 { usage.limit().0 } else { asked }
}

/// The value inside a variant a sender wrapped once too often.
fn unwrap_value<'a>(value: &'a Value<'a>) -> &'a Value<'a> {
    match value {
        Value::Value(inner) => inner.as_ref(),
        other => other,
    }
}

fn as_bool(value: &OwnedValue) -> Option<bool> {
    match unwrap_value(value) {
        Value::Bool(b) => Some(*b),
        _ => None,
    }
}

/// An integer hint, whatever integer type the sender picked (`urgency` is a byte by the
/// specification, an `int32` from some senders).
fn as_u32(value: &OwnedValue) -> Option<u32> {
    match unwrap_value(value) {
        Value::U8(v) => Some(u32::from(*v)),
        Value::U16(v) => Some(u32::from(*v)),
        Value::U32(v) => Some(*v),
        Value::I16(v) => u32::try_from(*v).ok(),
        Value::I32(v) => u32::try_from(*v).ok(),
        Value::I64(v) => u32::try_from(*v).ok(),
        Value::U64(v) => u32::try_from(*v).ok(),
        _ => None,
    }
}

fn as_str(value: &OwnedValue) -> Option<&str> {
    match unwrap_value(value) {
        Value::Str(s) => Some(s.as_str()),
        _ => None,
    }
}

/// A desktop id from a hint: `.desktop` dropped, only the characters of a file name that desktop
/// ids use.
fn app_id(text: &str) -> Option<AppId> {
    let id = text.trim();
    let id = id.strip_suffix(".desktop").unwrap_or(id);
    let valid = !id.is_empty()
        && id.len() <= MAX_APP_ID
        && !id.starts_with('.')
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'));
    valid.then(|| AppId(id.to_owned()))
}

/// The `Icon=` of desktop entry `id` in the first of `dirs` that has it.
fn desktop_icon(dirs: &[PathBuf], id: &AppId) -> Option<String> {
    for dir in dirs {
        let path = dir.join(format!("{}.desktop", id.0));
        let Ok(bytes) = read_limited(&path, MAX_DESKTOP_FILE) else {
            continue;
        };
        let text = String::from_utf8_lossy(&bytes);
        return DesktopFile::parse(&text)
            .ok()?
            .main()
            .string("Icon")
            .filter(|icon| !icon.is_empty());
    }
    None
}

/// The path a `file://` URI or an absolute path names.
fn file_path(icon: &str) -> Option<PathBuf> {
    if let Some(rest) = icon.strip_prefix("file://") {
        // `file:///x` or `file://localhost/x`.
        let path = rest.strip_prefix("localhost").unwrap_or(rest);
        return path.starts_with('/').then(|| PathBuf::from(percent_decode(path)));
    }
    icon.starts_with('/').then(|| PathBuf::from(icon))
}

/// Decodes `%XX` escapes (bytes; the result is a path, not necessarily UTF-8).
fn percent_decode(text: &str) -> std::ffi::OsString {
    use std::os::unix::ffi::OsStringExt;
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let hex = |at: usize| bytes.get(at).and_then(|b| (*b as char).to_digit(16));
        if bytes[i] == b'%' {
            if let (Some(hi), Some(lo)) = (hex(i + 1), hex(i + 2)) {
                out.push((hi * 16 + lo) as u8);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    std::ffi::OsString::from_vec(out)
}

/// Reads at most `limit` bytes of `path`; a longer file is an error.
fn read_limited(path: &Path, limit: u64) -> std::io::Result<Vec<u8>> {
    let file = std::fs::File::open(path)?;
    let mut bytes = Vec::new();
    file.take(limit + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > limit {
        return Err(std::io::Error::other("the file is too large"));
    }
    Ok(bytes)
}

/// A process's parent, from `/proc/<pid>/stat` (the field after the command, which may itself
/// hold spaces and parentheses).
fn parent_pid(pid: u32) -> Option<u32> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let (_, rest) = stat.rsplit_once(')')?;
    rest.split_whitespace().nth(1)?.parse().ok()
}

/// `Notify`'s actions (`[key, label, …]`) within the bounds, and the key of the default action:
/// the `default` key, or the only action when its label is empty. Keys too long to name exactly
/// are dropped (a cut key would invoke nothing), labels are cut.
fn parse_actions(raw: &[String]) -> (Vec<NotifAction>, Option<String>) {
    let pairs: Vec<(&String, &String)> = raw.chunks_exact(2).map(|pair| (&pair[0], &pair[1])).collect();
    let mut default_key = None;
    let mut actions = Vec::new();
    for (key, label) in &pairs {
        if key.is_empty() || key.len() > bounds::STRING || key.chars().any(char::is_control) {
            continue;
        }
        if *key == "default" || (pairs.len() == 1 && label.trim().is_empty()) {
            default_key.get_or_insert_with(|| (*key).clone());
            continue;
        }
        if actions.len() < bounds::NOTIF_ACTIONS && !actions.iter().any(|action: &NotifAction| action.key == **key) {
            actions.push(NotifAction {
                key: (*key).clone(),
                label: markup::clean(label, bounds::NOTIF_ACTION_LABEL),
            });
        }
    }
    (actions, default_key)
}

/// An image id as 32 hex digits (the PNG's file name).
fn hex(id: ImageId) -> String {
    id.0.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// Encodes premultiplied B, G, R, A pixels as a straight-alpha RGBA PNG.
fn png(pixels: &Pixels) -> std::io::Result<Vec<u8>> {
    let mut rgba = Vec::with_capacity(pixels.bytes().len());
    for px in pixels.bytes().chunks_exact(4) {
        let a = u32::from(px[3]);
        // A fully transparent pixel has no colour left to recover.
        let straight = |c: u8| {
            (u32::from(c) * 255 + a / 2)
                .checked_div(a)
                .map_or(0, |v| v.min(255) as u8)
        };
        rgba.extend_from_slice(&[straight(px[2]), straight(px[1]), straight(px[0]), px[3]]);
    }
    let image = image::RgbaImage::from_raw(pixels.width(), pixels.height(), rgba)
        .ok_or_else(|| std::io::Error::other("the pixels do not fill the image"))?;
    let mut out = Cursor::new(Vec::new());
    image
        .write_to(&mut out, image::ImageFormat::Png)
        .map_err(std::io::Error::other)?;
    Ok(out.into_inner())
}

/// Milliseconds since the Unix epoch.
fn unix_ms(now: SystemTime) -> i64 {
    now.duration_since(UNIX_EPOCH)
        .map_or(0, |since| i64::try_from(since.as_millis()).unwrap_or(i64::MAX))
}

// ---------------------------------------------------------------------------------------------
// The service's loop
// ---------------------------------------------------------------------------------------------

/// The history and the state of the name.
struct Notifs {
    cx: ServiceCx,
    options: Arc<Options>,
    bus: Option<zbus::Connection>,
    prefs: Arc<PrefsStore>,
    /// Oldest first.
    entries: Vec<Entry>,
    next_id: u32,
    settings: Option<NotificationSettings>,
    /// Whether the helper owns the name and publishes the history.
    serving: bool,
    history: Debounced<HistoryFile>,
    images_dir: PathBuf,
    /// When each connection's latest notifications arrived, for the flood rule.
    floods: HashMap<String, VecDeque<Instant>>,
    /// When the history is next checked for old entries.
    prune_at: Instant,
}

async fn run(cx: ServiceCx, options: Arc<Options>) {
    let prefs = PrefsStore::shared(&cx.dirs, &cx.persist);
    prefs.publish(&cx.publish);
    let images_dir = cx.dirs.cache.join(IMAGES);
    let path = cx.dirs.state.join(FILE);
    let loaded = {
        let path = path.clone();
        tokio::task::spawn_blocking(move || persist::load_json::<HistoryFile>(&path).ok())
            .await
            .ok()
            .flatten()
            .unwrap_or_default()
    };
    let settings = cx.config.borrow().notifications;
    let mut notifs = Notifs {
        bus: cx.buses.session.clone(),
        history: Debounced::new(path, &cx.persist),
        cx,
        options,
        prefs,
        entries: loaded.entries.into_iter().filter(|entry| !entry.transient()).collect(),
        next_id: loaded.next_id.max(1),
        settings,
        serving: false,
        images_dir,
        floods: HashMap::new(),
        prune_at: Instant::now() + PRUNE_INTERVAL,
    };
    notifs.restore().await;

    let (commands_tx, mut commands) = mpsc::unbounded_channel();
    let mut owners = None;
    if let Some(bus) = notifs.bus.clone() {
        let prep = Arc::new(Prep {
            images: notifs.cx.images.clone(),
            sizes: notifs.cx.sizes.clone(),
            images_dir: notifs.images_dir.clone(),
            app_dirs: notifs.options.app_dirs.clone(),
        });
        let server = Server {
            commands: commands_tx,
            prep,
        };
        // A restart after a panic finds the dead incarnation's object: replace it.
        let _ = bus.object_server().remove::<Server, _>(PATH).await;
        if let Err(err) = bus.object_server().at(PATH, server).await {
            tracing::warn!("notifications: cannot serve {PATH}: {err}");
        }
        owners = match zbus::fdo::DBusProxy::new(&bus).await {
            Ok(proxy) => proxy.receive_name_owner_changed().await.ok(),
            Err(_) => None,
        };
    }
    if notifs.settings.is_some() {
        notifs.claim().await;
    } else {
        notifs.stop_serving(ServiceState::Disabled);
    }

    let mut config = notifs.cx.config.clone();
    let mut config_open = true;
    loop {
        let deadline = notifs.deadline();
        tokio::select! {
            command = commands.recv() => match command {
                Some(Command::Notify(incoming, reply)) => {
                    let id = notifs.notify(*incoming).await;
                    let _ = reply.send(id);
                }
                Some(Command::Close(id, reply)) => {
                    let closed = notifs.serving && notifs.close(NotifId(id), Some(reason::CLOSED)).await;
                    let _ = reply.send(closed);
                }
                None => {}
            },
            request = notifs.cx.next_request() => match request {
                Some(request) => {
                    let result = notifs.request(request.body).await;
                    request.reply.send(result);
                }
                None => break,
            },
            changed = config.changed(), if config_open => match changed {
                Ok(()) => {
                    let settings = config.borrow_and_update().notifications;
                    notifs.configure(settings).await;
                }
                Err(_) => config_open = false,
            },
            Some(signal) = next_signal(&mut owners) => notifs.owner_changed(signal).await,
            () = tokio::time::sleep_until(deadline) => notifs.expire().await,
        }
    }
}

/// The next `NameOwnerChanged`, or never without a stream.
async fn next_signal(stream: &mut Option<zbus::fdo::NameOwnerChangedStream>) -> Option<zbus::fdo::NameOwnerChanged> {
    match stream {
        Some(stream) => stream.next().await,
        None => std::future::pending().await,
    }
}

impl Notifs {
    /// Checks the loaded history against the settings, whether its senders are still connected,
    /// and sends its images to Skarn again from their PNGs.
    async fn restore(&mut self) {
        self.prune(SystemTime::now()).await;
        let proxy = match &self.bus {
            Some(bus) => zbus::fdo::DBusProxy::new(bus).await.ok(),
            None => None,
        };
        if let Some(proxy) = proxy {
            for entry in &mut self.entries {
                let alive = match zbus::names::BusName::try_from(entry.sender.as_str()) {
                    Ok(name) => proxy.name_has_owner(name).await.unwrap_or(false),
                    Err(_) => false,
                };
                entry.notification.alive = alive;
            }
        } else {
            for entry in &mut self.entries {
                entry.notification.alive = false;
            }
        }
        let sizes = *self.cx.sizes.borrow();
        let mut kept: Vec<String> = Vec::new();
        for i in 0..self.entries.len() {
            if let Some(file) = self.entries[i].icon_file.clone() {
                let id = self.restore_image(&file, ImageUse::NotifIcon, &sizes).await;
                let entry = &mut self.entries[i];
                match id {
                    Some(id) => entry.notification.app_icon = IconRef::Image(id),
                    None => {
                        entry.notification.app_icon = IconRef::None;
                        entry.icon_file = None;
                    }
                }
            }
            if let Some(file) = self.entries[i].image_file.clone() {
                let id = self.restore_image(&file, ImageUse::NotifImage, &sizes).await;
                let entry = &mut self.entries[i];
                entry.notification.image = id;
                if id.is_none() {
                    entry.image_file = None;
                }
            }
            kept.extend(self.entries[i].files().cloned());
        }
        // PNGs no entry refers to any more (a crash between a removal and its clean-up).
        let dir = self.images_dir.clone();
        let _ = tokio::task::spawn_blocking(move || {
            let Ok(read) = std::fs::read_dir(&dir) else {
                return;
            };
            for file in read.flatten() {
                let name = file.file_name();
                let name = name.to_string_lossy();
                if name.ends_with(".png") && !kept.iter().any(|kept| **kept == *name) {
                    let _ = std::fs::remove_file(file.path());
                }
            }
        })
        .await;
    }

    /// Decodes a kept PNG and sends it to Skarn again.
    async fn restore_image(&self, file: &str, usage: ImageUse, sizes: &ImageSizes) -> Option<ImageId> {
        if file.contains('/') {
            return None;
        }
        let path = self.images_dir.join(file);
        let side = size(sizes.size(usage), usage);
        let origin: Origin = Arc::new(move || {
            let bytes = read_limited(&path, Limits::PICTURE.input as u64)
                .map_err(|err| DecodeError::Failed(format!("cannot read the kept image: {err}")))?;
            images::decode_for(Input::Encoded(&bytes), usage, Fit::square(side), &Limits::PICTURE)
        });
        let job = origin.clone();
        let pixels = self.cx.images.run(move || job()).await.ok()?;
        self.cx.images.send(usage, pixels, Some(origin)).await.ok()
    }

    /// Claims the name (again) and serves when the helper owns it.
    async fn claim(&mut self) {
        let Some(bus) = self.bus.clone() else {
            self.stop_serving(ServiceState::Unavailable {
                reason: Unavailable::NoSessionBus,
                detail: String::new(),
            });
            return;
        };
        match super::claim(&bus, NAME).await {
            NameClaim::Owned => {
                tracing::info!("notifications: serving {NAME}");
                self.serving = true;
                self.cx.status(ServiceState::Ready);
                self.cx.publish.snapshot(
                    Domain::Notifications,
                    self.entries
                        .iter()
                        .map(|entry| Object::Notification(entry.notification.clone())),
                );
            }
            claim => {
                tracing::info!("notifications: {NAME} is not ours: {claim:?}");
                self.stop_serving(claim.state());
            }
        }
    }

    /// Stops publishing the history (it stays on disk) and reports `state`.
    fn stop_serving(&mut self, state: ServiceState) {
        self.serving = false;
        self.cx.status(state);
        self.cx.publish.snapshot(Domain::Notifications, []);
    }

    /// A new `[panel.notifications]`: switched off releases the name, switched on claims it; new
    /// limits apply at once.
    async fn configure(&mut self, settings: Option<NotificationSettings>) {
        let was = std::mem::replace(&mut self.settings, settings);
        match (was.is_some(), settings.is_some()) {
            (true, false) => {
                if let (true, Some(bus)) = (self.serving, &self.bus) {
                    if let Err(err) = bus.release_name(NAME).await {
                        tracing::warn!("notifications: cannot release {NAME}: {err}");
                    }
                }
                self.stop_serving(ServiceState::Disabled);
            }
            (false, true) => self.claim().await,
            _ => {}
        }
        if self.prune(SystemTime::now()).await {
            self.save();
        }
    }

    /// Someone's name changed hands: our own (lost, or free to claim again) or a sender's (gone,
    /// its entries no longer alive).
    async fn owner_changed(&mut self, signal: zbus::fdo::NameOwnerChanged) {
        let Ok(args) = signal.args() else {
            return;
        };
        let name = args.name().as_str();
        let new_owner = args.new_owner().as_ref().map(|owner| owner.as_str().to_owned());
        if name == NAME {
            let ours = self
                .bus
                .as_ref()
                .and_then(|bus| bus.unique_name())
                .map(|unique| unique.as_str().to_owned());
            match new_owner {
                None if !self.serving && self.settings.is_some() => self.claim().await,
                Some(owner) if self.serving && Some(&owner) != ours.as_ref() => {
                    tracing::warn!("notifications: lost {NAME}");
                    self.claim().await;
                }
                _ => {}
            }
            return;
        }
        if new_owner.is_some() || !name.starts_with(':') {
            return;
        }
        self.floods.remove(name);
        let mut changed = false;
        for entry in &mut self.entries {
            if entry.sender == name && entry.notification.alive {
                entry.notification.alive = false;
                changed = true;
                if self.serving {
                    self.cx.publish.upsert(Object::Notification(entry.notification.clone()));
                }
            }
        }
        if changed {
            self.save();
        }
    }

    /// A notification from the bus: its id, or `None` while not serving.
    async fn notify(&mut self, incoming: Incoming) -> Option<u32> {
        if !self.serving {
            return None;
        }
        let Incoming {
            sender,
            replaces_id,
            mut entry,
        } = incoming;
        let now = Instant::now();
        let replaced = (replaces_id != 0)
            .then(|| {
                self.entries
                    .iter()
                    .position(|old| old.id() == NotifId(replaces_id) && old.sender == sender)
            })
            .flatten();
        let old = replaced.map(|at| self.entries.remove(at));
        let id = match &old {
            Some(old) => old.id(),
            None => self.fresh_id(),
        };
        entry.notification.id = id;
        entry.notification.received_unix_ms = unix_ms(SystemTime::now());
        entry.notification.alive = true;
        if entry.transient() {
            entry.arrived = Some(now);
        }
        let flooded = self.flooded(&sender, now);
        self.cx.publish.upsert(Object::Notification(entry.notification.clone()));
        if flooded {
            tracing::debug!("notifications: {sender} floods; {id:?} goes to the history only");
        } else {
            self.cx.publish.event(Event::NotificationArrived {
                id,
                replaced: old.is_some(),
            });
        }
        self.entries.push(entry);
        if let Some(old) = old {
            self.forget_files(&old);
        }
        self.prune(SystemTime::now()).await;
        self.save();
        Some(id.0)
    }

    /// The next id: increasing, wrapping to 1, never one in use.
    fn fresh_id(&mut self) -> NotifId {
        loop {
            let id = self.next_id.max(1);
            self.next_id = if id == u32::MAX { 1 } else { id + 1 };
            if !self.entries.iter().any(|entry| entry.id().0 == id) {
                return NotifId(id);
            }
        }
    }

    /// Records a notification from `sender` at `now`; whether it is one too many.
    fn flooded(&mut self, sender: &str, now: Instant) -> bool {
        let times = self.floods.entry(sender.to_owned()).or_default();
        while times.front().is_some_and(|at| now.duration_since(*at) >= FLOOD_WINDOW) {
            times.pop_front();
        }
        times.push_back(now);
        times.len() > FLOOD_LIMIT
    }

    /// Removes `id`, telling its sender `reason` when there is one. Whether it existed.
    async fn close(&mut self, id: NotifId, reason: Option<u32>) -> bool {
        let Some(at) = self.entries.iter().position(|entry| entry.id() == id) else {
            return false;
        };
        let entry = self.entries.remove(at);
        if let Some(reason) = reason {
            self.signal("NotificationClosed", &(id.0, reason)).await;
        }
        self.cx.publish.remove(ObjectRef::Notification(id));
        self.forget_files(&entry);
        if !entry.transient() {
            self.save();
        }
        true
    }

    /// Skarn's requests.
    async fn request(&mut self, body: Req) -> Result<Answer, Failure> {
        match body {
            Req::SetDnd { on } => {
                self.prefs.update(&self.cx.publish, |prefs| prefs.dnd = on);
                return Ok(Answer::Ok);
            }
            _ if !self.serving => return Err(Failure::Unavailable(Service::Notifications)),
            _ => {}
        }
        match body {
            Req::NotifInvoke { id, key, token } => self.invoke(id, &key, &token).await,
            Req::NotifDismiss { ids } => {
                for id in ids {
                    self.close(id, Some(reason::DISMISSED)).await;
                }
                Ok(Answer::Ok)
            }
            Req::NotifClearAll => {
                let ids: Vec<NotifId> = self.entries.iter().map(Entry::id).collect();
                for id in ids {
                    self.close(id, Some(reason::DISMISSED)).await;
                }
                Ok(Answer::Ok)
            }
            _ => Err(Failure::Invalid("not a notification request".into())),
        }
    }

    /// `NotifInvoke` (01 §6.3.3): `ActivationToken`, `ActionInvoked`, then the close unless the
    /// notification is resident. `default` names the default action whatever its key.
    async fn invoke(&mut self, id: NotifId, key: &str, token: &str) -> Result<Answer, Failure> {
        let Some(entry) = self.entries.iter().find(|entry| entry.id() == id) else {
            return Err(Failure::Gone);
        };
        if !entry.notification.alive {
            return Err(Failure::Gone);
        }
        let invoked = if key == "default" {
            entry.default_key.clone()
        } else {
            entry
                .notification
                .actions
                .iter()
                .find(|action| action.key == key)
                .map(|action| action.key.clone())
        };
        let Some(invoked) = invoked else {
            return Err(Failure::Invalid("the notification has no such action".into()));
        };
        let resident = entry.notification.resident;
        if !token.is_empty() {
            self.signal("ActivationToken", &(id.0, token)).await;
        }
        self.signal("ActionInvoked", &(id.0, invoked.as_str())).await;
        if !resident {
            self.close(id, Some(reason::DISMISSED)).await;
        }
        Ok(Answer::Ok)
    }

    /// Emits one of the interface's signals to everyone listening.
    async fn signal<B>(&self, name: &'static str, body: &B)
    where
        B: serde::Serialize + zbus::zvariant::DynamicType,
    {
        let Some(bus) = &self.bus else {
            return;
        };
        if let Err(err) = bus.emit_signal(None::<&str>, PATH, NAME, name, body).await {
            tracing::debug!("notifications: cannot emit {name}: {err}");
        }
    }

    /// When the next transient notification expires, or the history is next pruned.
    fn deadline(&self) -> Instant {
        let lifetime = self.options.transient_lifetime;
        self.entries
            .iter()
            .filter_map(|entry| entry.arrived)
            .map(|arrived| arrived + lifetime)
            .min()
            .map_or(self.prune_at, |transient| transient.min(self.prune_at))
    }

    /// Removes the transient notifications whose time is up, and prunes the history when due.
    async fn expire(&mut self) {
        let now = Instant::now();
        let lifetime = self.options.transient_lifetime;
        let due: Vec<NotifId> = self
            .entries
            .iter()
            .filter(|entry| entry.arrived.is_some_and(|arrived| arrived + lifetime <= now))
            .map(Entry::id)
            .collect();
        for id in due {
            self.close(id, Some(reason::EXPIRED)).await;
        }
        if now >= self.prune_at {
            self.prune_at = now + PRUNE_INTERVAL;
            if self.prune(SystemTime::now()).await {
                self.save();
            }
        }
    }

    /// Drops the entries beyond `history_size` (the oldest first) and those older than
    /// `history_days`; transient ones are not counted (contract A18). Whether any went.
    async fn prune(&mut self, now: SystemTime) -> bool {
        let Some(settings) = self.settings else {
            return false;
        };
        let oldest = unix_ms(now).saturating_sub(i64::from(settings.history_days) * 86_400_000);
        let mut kept = self.entries.iter().filter(|entry| !entry.transient()).count();
        let mut gone = Vec::new();
        for entry in &self.entries {
            if entry.transient() {
                continue;
            }
            let too_many = kept > settings.history_size as usize;
            if too_many || entry.notification.received_unix_ms < oldest {
                gone.push(entry.id());
                kept -= 1;
            }
        }
        for id in &gone {
            // Only a sender still listening hears it: the history's end is an expiry to it.
            let alive = self
                .entries
                .iter()
                .any(|entry| entry.id() == *id && entry.notification.alive);
            let reason = alive.then_some(reason::EXPIRED);
            self.close(*id, reason).await;
        }
        !gone.is_empty()
    }

    /// Deletes the PNGs of a removed entry that no other entry uses.
    fn forget_files(&self, removed: &Entry) {
        let unused: Vec<PathBuf> = removed
            .files()
            .filter(|file| {
                !self
                    .entries
                    .iter()
                    .any(|entry| entry.files().any(|other| other == *file))
            })
            .filter(|file| !file.contains('/'))
            .map(|file| self.images_dir.join(file))
            .collect();
        if !unused.is_empty() {
            tokio::task::spawn_blocking(move || {
                for path in unused {
                    let _ = std::fs::remove_file(path);
                }
            });
        }
    }

    /// Writes the history (debounced): everything but the transient entries.
    fn save(&self) {
        self.history.set(HistoryFile {
            next_id: self.next_id,
            entries: self
                .entries
                .iter()
                .filter(|entry| !entry.transient())
                .cloned()
                .collect(),
        });
    }
}

#[cfg(test)]
mod tests {
    use std::thread::JoinHandle;

    use skarn_panel_proto::BUILD_ID;
    use skarn_panel_proto::panel::{
        ImageDef, PanelHelperConfig, Prefs, ReqId, SkarnHello, Span, ToHelper, ToSkarn, WatchSet,
    };
    use skarn_panel_proto::testing::{Peer, PeerError};
    use skarn_testkit::{NotifyClient, PrivateBus};
    use zbus::zvariant::Structure;

    use super::*;
    use crate::services::prefs;
    use crate::{BusAddresses, Dirs, Environment, Exit, Seams, serve};

    /// How long the tests wait for the helper.
    const WAIT: Duration = Duration::from_secs(10);

    /// How long a test watches for something that must not happen.
    const QUIET: Duration = Duration::from_millis(300);

    fn settings() -> NotificationSettings {
        NotificationSettings {
            history_size: 200,
            history_days: 7,
        }
    }

    fn config(dir: &Path, notifications: Option<NotificationSettings>) -> PanelHelperConfig {
        PanelHelperConfig {
            favourites_file: dir.join("favourites.json"),
            calculator: Default::default(),
            currency_rates: false,
            weather: None,
            notifications,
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

    fn dirs(root: &Path) -> Dirs {
        Dirs {
            state_root: root.join("state/skarn"),
            state: root.join("state/skarn/panel"),
            cache_root: root.join("cache/skarn"),
            cache: root.join("cache/skarn/panel"),
            thumbnails: root.join("cache/thumbnails"),
            qalculate: root.join("data/qalculate"),
        }
    }

    fn options() -> Options {
        Options {
            app_dirs: Vec::new(),
            transient_lifetime: TRANSIENT_LIFETIME,
        }
    }

    /// Polls `check` until it holds, or fails after [`WAIT`].
    fn wait(what: &str, check: impl FnMut() -> bool) {
        let mut check = check;
        skarn_testkit::wait_until(what, WAIT, || check().then_some(()));
    }

    /// The helper's core with the notification service alone, on a thread of its own, on a
    /// private session bus.
    struct Helper {
        peer: Peer,
        thread: Option<JoinHandle<Exit>>,
        /// The latest state each service reported.
        statuses: HashMap<Service, ServiceState>,
        /// Every message read, in order.
        seen: Vec<ToSkarn>,
    }

    impl Helper {
        fn start(bus: &PrivateBus, root: &Path, options: Options) -> Helper {
            Helper::start_with(bus, root, options, Some(settings()))
        }

        fn start_with(
            bus: &PrivateBus,
            root: &Path,
            options: Options,
            notifications: Option<NotificationSettings>,
        ) -> Helper {
            let (mut peer, theirs) = Peer::pair().unwrap();
            peer.set_timeout(WAIT);
            let env = Environment {
                seams: Seams::default().into(),
                dirs: dirs(root).into(),
                buses: BusAddresses {
                    session: Some(bus.address().to_owned()),
                    system: None,
                },
            };
            let hello = SkarnHello {
                build: BUILD_ID,
                skarn_pid: std::process::id(),
                config: config(root, notifications),
                sizes: ImageSizes::default(),
                held_images: Vec::new(),
                locked: false,
                watch: WatchSet::empty(),
            };
            let thread = std::thread::spawn(move || {
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .unwrap();
                runtime.block_on(serve(
                    theirs,
                    hello,
                    env,
                    vec![spec_with(options)],
                    std::future::pending(),
                ))
            });
            let mut helper = Helper {
                peer,
                thread: Some(thread),
                statuses: HashMap::new(),
                seen: Vec::new(),
            };
            let ToSkarn::Hello(answer) = helper.peer.recv::<ToSkarn>().expect("the Hello").0 else {
                panic!("the Hello comes first");
            };
            assert!(answer.services.contains(&Service::Notifications));
            helper
        }

        fn read(&mut self) -> ToSkarn {
            match self.peer.recv::<ToSkarn>() {
                Ok((msg, _)) => {
                    if let ToSkarn::Status { service, state } = &msg {
                        self.statuses.insert(*service, state.clone());
                    }
                    self.seen.push(msg.clone());
                    msg
                }
                Err(err) => panic!(
                    "reading from the helper: {err} (have {:?}, read {:#?})",
                    self.statuses, self.seen
                ),
            }
        }

        /// Reads until `want` picks a message, and returns what it picked.
        fn until<T>(&mut self, mut want: impl FnMut(&ToSkarn) -> Option<T>) -> T {
            loop {
                let msg = self.read();
                if let Some(found) = want(&msg) {
                    return found;
                }
            }
        }

        /// Reads until the service's latest state is `state`.
        fn status(&mut self, state: ServiceState) {
            while self.statuses.get(&Service::Notifications) != Some(&state) {
                self.read();
            }
        }

        /// Reads everything the helper sends within [`QUIET`].
        fn quiet(&mut self) {
            std::thread::sleep(QUIET);
            while let Some((msg, _)) = self.peer.try_recv::<ToSkarn>().unwrap() {
                self.seen.push(msg);
            }
        }

        /// The notification `id` as next upserted, with the rest of its batch (its event) read.
        fn upserted(&mut self, id: u32) -> Notification {
            let found = self.until(|msg| match msg {
                ToSkarn::Upsert(Object::Notification(n)) if n.id == NotifId(id) => Some(n.clone()),
                _ => None,
            });
            self.until(|msg| matches!(msg, ToSkarn::Done { .. }).then_some(()));
            found
        }

        /// The last upsert of `id` read so far.
        fn last_upsert(&self, id: u32) -> Notification {
            self.seen
                .iter()
                .rev()
                .find_map(|msg| match msg {
                    ToSkarn::Upsert(Object::Notification(n)) if n.id == NotifId(id) => Some(n.clone()),
                    _ => None,
                })
                .expect("an upsert")
        }

        /// Waits for the removal of `id`, which a request's reply may have read already.
        fn removed(&mut self, id: u32) {
            let removal =
                |msg: &ToSkarn| matches!(msg, ToSkarn::Remove(ObjectRef::Notification(n)) if *n == NotifId(id));
            if !self.seen.iter().any(removal) {
                self.until(|msg| removal(msg).then_some(()));
            }
        }

        fn send(&self, msg: ToHelper) {
            self.peer.send(&msg, Vec::new()).unwrap();
        }

        fn request(&mut self, req: u32, body: Req) -> Result<Answer, Failure> {
            self.send(ToHelper::Request { req: ReqId(req), body });
            self.until(|msg| match msg {
                ToSkarn::Reply { req: r, result } if *r == ReqId(req) => Some(result.clone()),
                _ => None,
            })
        }

        fn finish(mut self) {
            self.send(ToHelper::Shutdown);
            assert_eq!(self.thread.take().unwrap().join().unwrap(), Exit::Normal);
            match self.peer.wait_closed() {
                Ok(()) | Err(PeerError::Closed) => {}
                Err(err) => panic!("{err}"),
            }
        }
    }

    fn arrived(messages: &[ToSkarn]) -> Vec<(u32, bool)> {
        messages
            .iter()
            .filter_map(|msg| match msg {
                ToSkarn::Event(Event::NotificationArrived { id, replaced }) => Some((id.0, *replaced)),
                _ => None,
            })
            .collect()
    }

    fn hint<'a>(value: impl Into<Value<'a>>) -> OwnedValue {
        value.into().try_to_owned().unwrap()
    }

    fn history(root: &Path) -> HistoryFile {
        persist::load_json(&dirs(root).state.join(FILE))
            .ok()
            .expect("the history file")
    }

    #[test]
    fn capabilities_information_and_dnd() {
        let Ok(bus) = PrivateBus::session() else { return };
        let root = tempfile::tempdir().unwrap();
        let mut helper = Helper::start(&bus, root.path(), options());
        helper.status(ServiceState::Ready);
        let client = NotifyClient::connect(bus.address());
        assert_eq!(client.capabilities().unwrap(), CAPABILITIES);
        assert_eq!(
            client.server_information().unwrap(),
            (
                "Skarn".to_owned(),
                "Skarn".to_owned(),
                crate::VERSION.to_owned(),
                "1.3".to_owned()
            )
        );
        assert_eq!(helper.request(1, Req::SetDnd { on: true }), Ok(Answer::Ok));
        let dnd = ToSkarn::Upsert(Object::Prefs(Prefs {
            dnd: true,
            wallpaper: None,
            launcher_size: None,
            pinned: Vec::new(),
        }));
        assert!(helper.seen.contains(&dnd));
        helper.finish();
        let saved: prefs::PrefsFile = persist::load_json(&dirs(root.path()).state.join(prefs::FILE))
            .ok()
            .unwrap();
        assert!(saved.dnd, "DND is kept");
    }

    #[test]
    fn ids_increase_and_persist_across_a_restart() {
        let Ok(bus) = PrivateBus::session() else { return };
        let root = tempfile::tempdir().unwrap();
        let mut helper = Helper::start(&bus, root.path(), options());
        helper.status(ServiceState::Ready);
        let client = NotifyClient::connect(bus.address());
        assert_eq!(client.notify("app", "One", "<b>Hi</b> &amp; bye"), 1);
        let one = helper.upserted(1);
        let bold = Span {
            text: "Hi".into(),
            bold: true,
            ..Span::default()
        };
        let plain = Span {
            text: " & bye".into(),
            ..Span::default()
        };
        assert_eq!(one.body.spans, [bold, plain], "the markup is parsed by the helper");
        assert_eq!(one.summary, "One");
        assert_eq!(
            one.sender_pids.first(),
            Some(&std::process::id()),
            "the pid comes from the bus"
        );
        assert!(one.alive && one.received_unix_ms > 0);
        let transient = HashMap::from([("transient".to_owned(), hint(true))]);
        assert_eq!(client.send("app", 0, "", "Two", "", &[], transient, -1), 2);
        assert_eq!(client.notify("app", "Three", ""), 3);
        helper.upserted(3);
        assert_eq!(arrived(&helper.seen), [(1, false), (2, false), (3, false)]);
        helper.finish();
        let file = history(root.path());
        assert_eq!(file.next_id, 4);
        let kept: Vec<u32> = file.entries.iter().map(|entry| entry.id().0).collect();
        assert_eq!(kept, [1, 3], "the transient notification is never written");

        let mut helper = Helper::start(&bus, root.path(), options());
        helper.status(ServiceState::Ready);
        assert!(helper.upserted(3).alive, "the sender is still connected");
        assert_eq!(client.notify("app", "Four", ""), 4);
        helper.upserted(4);
        helper.finish();
        drop(client);

        // With the sender gone, what the next start restores cannot be invoked.
        let mut helper = Helper::start(&bus, root.path(), options());
        assert!(!helper.upserted(4).alive);
        helper.finish();
    }

    #[test]
    fn replaces_id_replaces_only_its_senders() {
        let Ok(bus) = PrivateBus::session() else { return };
        let root = tempfile::tempdir().unwrap();
        let mut helper = Helper::start(&bus, root.path(), options());
        helper.status(ServiceState::Ready);
        let first = NotifyClient::connect(bus.address());
        let second = NotifyClient::connect(bus.address());
        let send = |client: &NotifyClient, replaces: u32, body: &str| {
            client.send("app", replaces, "", "Downloading", body, &[], HashMap::new(), -1)
        };
        let id = send(&first, 0, "1%");
        assert_eq!(send(&first, id, "50%"), id);
        let other = send(&second, id, "hijack");
        assert_ne!(other, id, "another sender's replaces_id is a new notification");
        let unknown = send(&first, 9999, "new");
        assert!(unknown != 9999 && unknown != other);
        helper.upserted(unknown);
        assert_eq!(
            arrived(&helper.seen),
            [(id, false), (id, true), (other, false), (unknown, false)]
        );
        assert_eq!(helper.last_upsert(id).body.spans[0].text, "50%");
        helper.finish();
    }

    #[test]
    fn closing_and_dismissing_tell_the_sender_why() {
        let Ok(bus) = PrivateBus::session() else { return };
        let root = tempfile::tempdir().unwrap();
        let mut helper = Helper::start(&bus, root.path(), options());
        helper.status(ServiceState::Ready);
        let client = NotifyClient::connect(bus.address());
        let a = client.notify("app", "A", "");
        let b = client.notify("app", "B", "");
        let c = client.notify("app", "C", "");
        client.close(a).unwrap();
        assert_eq!(
            client.wait_signal(&format!("NotificationClosed {a} ")),
            format!("NotificationClosed {a} 3")
        );
        helper.removed(a);
        assert!(client.close(a).is_err(), "an unknown id is an error");
        let dismiss = Req::NotifDismiss { ids: vec![NotifId(b)] };
        assert_eq!(helper.request(1, dismiss), Ok(Answer::Ok));
        assert_eq!(
            client.wait_signal(&format!("NotificationClosed {b} ")),
            format!("NotificationClosed {b} 2")
        );
        helper.removed(b);
        assert_eq!(helper.request(2, Req::NotifClearAll), Ok(Answer::Ok));
        assert_eq!(
            client.wait_signal(&format!("NotificationClosed {c} ")),
            format!("NotificationClosed {c} 2")
        );
        helper.removed(c);
        helper.finish();
    }

    #[test]
    fn invoking_an_action_hands_over_the_token_first() {
        let Ok(bus) = PrivateBus::session() else { return };
        let root = tempfile::tempdir().unwrap();
        let mut helper = Helper::start(&bus, root.path(), options());
        helper.status(ServiceState::Ready);
        let client = NotifyClient::connect(bus.address());
        let send = |client: &NotifyClient, actions: &[&str], resident: bool| {
            let hints = HashMap::from([("resident".to_owned(), hint(resident))]);
            client.send("app", 0, "", "Mail", "", actions, hints, -1)
        };
        let id = send(&client, &["default", "", "reply", "Reply"], false);
        let n = helper.upserted(id);
        assert!(n.default_action);
        let reply = NotifAction {
            key: "reply".into(),
            label: "Reply".into(),
        };
        assert_eq!(n.actions, [reply]);
        let invoke = |key: &str| Req::NotifInvoke {
            id: NotifId(id),
            key: key.into(),
            token: "token-1".into(),
        };
        assert!(matches!(helper.request(1, invoke("nope")), Err(Failure::Invalid(_))));
        assert_eq!(helper.request(2, invoke("default")), Ok(Answer::Ok));
        client.wait_signal(&format!("NotificationClosed {id} "));
        let ours: Vec<String> = client
            .signals()
            .into_iter()
            .filter(|signal| signal.split(' ').nth(1) == Some(id.to_string().as_str()))
            .collect();
        assert_eq!(
            ours,
            [
                format!("ActivationToken {id} token-1"),
                format!("ActionInvoked {id} default"),
                format!("NotificationClosed {id} 2"),
            ]
        );
        helper.removed(id);
        assert_eq!(helper.request(3, invoke("default")), Err(Failure::Gone));

        // A single action with an empty label is the default; a resident notification stays.
        let resident = send(&client, &["open", ""], true);
        let n = helper.upserted(resident);
        assert!(n.default_action && n.actions.is_empty() && n.resident);
        let invoke = Req::NotifInvoke {
            id: NotifId(resident),
            key: "default".into(),
            token: String::new(),
        };
        assert_eq!(helper.request(4, invoke.clone()), Ok(Answer::Ok));
        client.wait_signal(&format!("ActionInvoked {resident} open"));
        helper.quiet();
        assert!(
            !client
                .signals()
                .iter()
                .any(|signal| signal.starts_with(&format!("NotificationClosed {resident} "))),
            "a resident notification stays"
        );

        // The sender left: its notification can no longer be acted on.
        drop(client);
        wait("the notification to be marked not alive", || {
            helper.quiet();
            !helper.last_upsert(resident).alive
        });
        assert_eq!(helper.request(5, invoke), Err(Failure::Gone));
        helper.finish();
    }

    #[test]
    fn a_flood_goes_to_the_history_without_toasts() {
        let Ok(bus) = PrivateBus::session() else { return };
        let root = tempfile::tempdir().unwrap();
        let mut helper = Helper::start(&bus, root.path(), options());
        helper.status(ServiceState::Ready);
        let client = NotifyClient::connect(bus.address());
        let started = std::time::Instant::now();
        let ids: Vec<u32> = (0..FLOOD_LIMIT + 5)
            .map(|i| client.notify("spam", &format!("#{i}"), ""))
            .collect();
        let fast = started.elapsed() < FLOOD_WINDOW;
        helper.upserted(*ids.last().unwrap());
        helper.quiet();
        let stored = helper
            .seen
            .iter()
            .filter(|msg| matches!(msg, ToSkarn::Upsert(Object::Notification(_))))
            .count();
        assert_eq!(stored, ids.len(), "every one is in the history");
        let toasts = arrived(&helper.seen).len();
        if fast {
            assert_eq!(toasts, FLOOD_LIMIT);
        } else {
            assert!(toasts < ids.len());
        }
        helper.finish();
    }

    #[test]
    fn transient_notifications_expire_and_are_never_kept() {
        let Ok(bus) = PrivateBus::session() else { return };
        let root = tempfile::tempdir().unwrap();
        let options = Options {
            app_dirs: Vec::new(),
            transient_lifetime: Duration::from_millis(300),
        };
        let mut helper = Helper::start(&bus, root.path(), options);
        helper.status(ServiceState::Ready);
        let client = NotifyClient::connect(bus.address());
        let hints = HashMap::from([("transient".to_owned(), hint(true))]);
        let id = client.send("app", 0, "", "Volume", "", &[], hints, -1);
        assert!(helper.upserted(id).transient);
        assert_eq!(arrived(&helper.seen), [(id, false)], "a transient notification toasts");
        helper.removed(id);
        assert_eq!(
            client.wait_signal(&format!("NotificationClosed {id} ")),
            format!("NotificationClosed {id} 1")
        );
        helper.finish();
        let file = history(root.path());
        assert!(file.entries.is_empty());
        assert_eq!(file.next_id, id + 1, "its id is used up all the same");
    }

    #[test]
    fn images_are_sent_kept_and_sent_again_after_a_restart() {
        let Ok(bus) = PrivateBus::session() else { return };
        let root = tempfile::tempdir().unwrap();
        let apps = root.path().join("applications");
        std::fs::create_dir_all(&apps).unwrap();
        std::fs::write(
            apps.join("fixture-app.desktop"),
            "[Desktop Entry]\nType=Application\nName=Fixture\nExec=fixture\nIcon=fixture-icon\n",
        )
        .unwrap();
        let options = || Options {
            app_dirs: vec![apps.clone()],
            transient_lifetime: TRANSIENT_LIFETIME,
        };
        let mut helper = Helper::start(&bus, root.path(), options());
        helper.status(ServiceState::Ready);
        let client = NotifyClient::connect(bus.address());
        let red: Vec<u8> = [255u8, 0, 0, 255].repeat(4);
        let data = Structure::from((2i32, 2i32, 8i32, true, 8i32, 4i32, red));
        let hints = HashMap::from([
            ("image-data".to_owned(), hint(data)),
            ("desktop-entry".to_owned(), hint("fixture-app.desktop")),
        ]);
        let id = client.send("Fixture", 0, "dialog-information", "Picture", "", &[], hints, -1);
        let n = helper.upserted(id);
        assert_eq!(n.app_icon, IconRef::Name("fixture-icon".into()));
        assert_eq!(n.desktop_entry, Some(AppId("fixture-app".into())));
        let image = n.image.expect("the image");
        let defs: Vec<ImageDef> = helper
            .seen
            .iter()
            .filter_map(|msg| match msg {
                ToSkarn::Image(def) => Some(def.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(defs.len(), 1, "the image goes before the notification");
        assert_eq!((defs[0].id, defs[0].usage), (image, ImageUse::NotifImage));
        let png = dirs(root.path()).cache.join(IMAGES).join(format!("{}.png", hex(image)));
        assert!(png.exists(), "the image is kept");

        // By app name, with no hint; an app without a desktop entry keeps its own icon.
        let by_name = client.notify("Fixture-App", "Named", "");
        assert_eq!(helper.upserted(by_name).app_icon, IconRef::Name("fixture-icon".into()));
        let own = client.send("Other", 0, "mail-unread", "Own", "", &[], HashMap::new(), -1);
        let own = helper.upserted(own);
        assert_eq!(
            (own.app_icon, own.desktop_entry),
            (IconRef::Name("mail-unread".into()), None)
        );
        helper.finish();

        let mut helper = Helper::start(&bus, root.path(), options());
        let again = helper.upserted(id).image.expect("the image, from its PNG");
        let sent_before = helper
            .seen
            .iter()
            .any(|msg| matches!(msg, ToSkarn::Image(def) if def.id == again));
        assert!(sent_before, "sent again, before the notification");
        let dismiss = Req::NotifDismiss { ids: vec![NotifId(id)] };
        assert_eq!(helper.request(1, dismiss), Ok(Answer::Ok));
        wait("the PNG of a dismissed notification to go", || !png.exists());
        helper.finish();
    }

    #[test]
    fn a_taken_name_is_claimed_again_when_freed() {
        let Ok(bus) = PrivateBus::session() else { return };
        let root = tempfile::tempdir().unwrap();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let other = runtime.block_on(async {
            zbus::connection::Builder::address(bus.address())
                .unwrap()
                .name(NAME)
                .unwrap()
                .build()
                .await
                .unwrap()
        });
        let mut helper = Helper::start(&bus, root.path(), options());
        let owner = helper.until(|msg| match msg {
            ToSkarn::Status {
                service: Service::Notifications,
                state: ServiceState::Taken { owner_pid, .. },
            } => Some(*owner_pid),
            _ => None,
        });
        assert_eq!(owner, Some(std::process::id()));
        runtime.block_on(async move { drop(other) });
        helper.status(ServiceState::Ready);
        let client = NotifyClient::connect(bus.address());
        let id = client.notify("app", "Back", "");
        helper.upserted(id);
        helper.finish();
    }

    #[test]
    fn switching_off_releases_the_name() {
        let Ok(bus) = PrivateBus::session() else { return };
        let root = tempfile::tempdir().unwrap();
        let mut helper = Helper::start_with(&bus, root.path(), options(), None);
        helper.status(ServiceState::Disabled);
        let client = NotifyClient::connect(bus.address());
        assert!(client.capabilities().is_err(), "nobody serves the name");
        helper.send(ToHelper::Config(config(root.path(), Some(settings()))));
        helper.status(ServiceState::Ready);
        let id = client.notify("app", "On", "");
        helper.upserted(id);
        helper.send(ToHelper::Config(config(root.path(), None)));
        helper.status(ServiceState::Disabled);
        wait("the name to be released", || client.capabilities().is_err());
        helper.finish();
    }

    #[test]
    fn hints_and_actions_are_read_carefully() {
        assert_eq!(app_id("org.kde.dolphin.desktop"), Some(AppId("org.kde.dolphin".into())));
        assert_eq!(app_id("../etc/passwd"), None);
        assert_eq!(app_id(".hidden"), None);
        assert_eq!(app_id(""), None);
        assert_eq!(file_path("file:///a%20b/c.png"), Some(PathBuf::from("/a b/c.png")));
        assert_eq!(file_path("file://localhost/x"), Some(PathBuf::from("/x")));
        assert_eq!(file_path("file://host/x"), None);
        assert_eq!(file_path("dialog-information"), None);
        let strings = |list: &[&str]| list.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
        let (actions, default) = parse_actions(&strings(&["a", "A", "default", "Open", "odd"]));
        assert_eq!(actions.len(), 1);
        assert_eq!(default.as_deref(), Some("default"));
        let (actions, default) = parse_actions(&strings(&["", "empty key", "a", "A", "a", "again"]));
        assert_eq!((actions.len(), default), (1, None));
        let many: Vec<String> = (0..40).flat_map(|i| [format!("k{i}"), "l".repeat(300)]).collect();
        let (actions, _) = parse_actions(&many);
        assert_eq!(actions.len(), bounds::NOTIF_ACTIONS);
        assert!(
            actions
                .iter()
                .all(|action| action.label.len() == bounds::NOTIF_ACTION_LABEL)
        );
        assert_eq!(as_u32(&hint(2u8)), Some(2));
        assert_eq!(as_u32(&hint(1i32)), Some(1));
        assert_eq!(as_u32(&hint(Value::new(2u8))), Some(2));
        assert_eq!(as_bool(&hint("yes")), None);
    }

    #[test]
    fn kept_pngs_decode_to_the_same_picture() {
        let pixels = Pixels::from_premultiplied_bgra(2, 1, vec![0, 0, 255, 255, 0, 64, 0, 128]).unwrap();
        let bytes = png(&pixels).unwrap();
        let again = images::decode(Input::Encoded(&bytes), Fit::square(2), &Limits::ICON).unwrap();
        assert_eq!(again.bytes(), pixels.bytes());
    }
}
