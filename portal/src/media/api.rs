//! The commands and events between the D-Bus side and the media thread, and the values they
//! carry.
//!
//! Commands go over a calloop channel, so that they wake the media thread's loop; events come
//! back over a tokio channel, so that the D-Bus side can await them. A command that needs an
//! answer carries a `tokio::sync::oneshot` sender, whose `send` is synchronous: the media thread
//! answers without a runtime of its own. A reply sender dropped unanswered means the media
//! thread is gone, and the D-Bus method that waited for it answers with response 2.
//!
//! Outputs and windows are named, never referenced: an output by its `wl_output` name (the
//! connector, `DP-1`), a window by its `ext_foreign_toplevel_handle_v1` identifier. That is how
//! Skarn's picker reports them too, and names stay meaningful on both threads.

use std::os::fd::OwnedFd;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use bitflags::bitflags;
use tokio::sync::{mpsc, oneshot};

/// A session, named by its D-Bus object path (`/org/freedesktop/portal/desktop/session/…`).
pub type SessionKey = Arc<str>;

/// One stream of a ScreenCast session, numbered by the media thread.
pub type CastId = u64;

/// A picker, shortcuts dialog or dialog client, numbered by the D-Bus side so that it can
/// cancel or release it later.
pub type OpId = u64;

/// The number of a new picker. Screencast and screenshot pickers are one kind of object in
/// Skarn's protocol and share one table on the media thread, so they share the numbers too.
pub fn next_picker() -> OpId {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

/// One global shortcut of one application. Skarn holds one grab per key, however many sessions
/// of the application bound it.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct ShortcutKey {
    pub app_id: Arc<str>,
    pub shortcut_id: Arc<str>,
}

bitflags! {
    /// ScreenCast source types as D-Bus spells them (`types`, `AvailableSourceTypes`).
    /// VIRTUAL (4) is never offered: it means "extend the desktop with a new virtual monitor",
    /// which Skarn cannot do.
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
    pub struct SourceTypes: u32 {
        const MONITOR = 1;
        const WINDOW = 2;
    }
}

bitflags! {
    /// ScreenCast cursor modes as D-Bus spells them (`AvailableCursorModes`).
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
    pub struct CursorModes: u32 {
        const HIDDEN = 1;
        const EMBEDDED = 2;
        const METADATA = 4;
    }
}

bitflags! {
    /// RemoteDesktop device types as D-Bus spells them (`types`, `AvailableDeviceTypes`,
    /// `devices`), which is how `skarn_remote_desktop_manager_v1.device` spells them too.
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
    pub struct DeviceTypes: u32 {
        const KEYBOARD = 1;
        const POINTER = 2;
        const TOUCHSCREEN = 4;
    }
}

bitflags! {
    /// The sources a picker offers, as `skarn_screencast_picker_v1.source_type` spells them.
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
    pub struct PickerTypes: u32 {
        const MONITOR = 1;
        const WINDOW = 2;
        const ALL_OUTPUTS = 4;
    }
}

impl PickerTypes {
    /// What the picker offers for the D-Bus source `types`. MONITOR brings "All monitors" (all
    /// outputs) along, but only when Skarn has working all-outputs sources: without them the
    /// tile would lead to an inert source and a failed Start.
    pub fn for_request(types: SourceTypes, all_outputs_source: bool) -> Self {
        let mut picker = PickerTypes::empty();
        if types.contains(SourceTypes::MONITOR) {
            picker |= PickerTypes::MONITOR;
            if all_outputs_source {
                picker |= PickerTypes::ALL_OUTPUTS;
            }
        }
        if types.contains(SourceTypes::WINDOW) {
            picker |= PickerTypes::WINDOW;
        }
        picker
    }
}

/// One ScreenCast cursor mode, as D-Bus spells it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum CursorMode {
    /// No cursor in the stream.
    #[default]
    Hidden = 1,
    /// The cursor painted into the frames.
    Embedded = 2,
    /// The cursor as stream metadata beside the frames.
    Metadata = 4,
}

/// What the compositor and the portal can do. It is fixed before the bus name is claimed: the
/// frontend copies the interface properties built from it once, when it first sees the name.
/// Without Skarn's portal protocol (`--dev` against an ordinary compositor) every flag is off.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Capabilities {
    /// ScreenCast `AvailableSourceTypes`: MONITOR with the output capture source manager and the
    /// copy-capture manager, WINDOW with the toplevel capture source manager as well.
    pub source_types: SourceTypes,
    /// ScreenCast `AvailableCursorModes`.
    pub cursor_modes: CursorModes,
    /// Skarn shows screencast pickers.
    pub picker: bool,
    /// Skarn's all-outputs sources work.
    pub all_outputs_source: bool,
    /// Skarn grabs global shortcuts and shows the shortcuts dialog.
    pub shortcuts: bool,
    /// Skarn parents dialog clients to the requesting window.
    pub dialog_clients: bool,
    /// Skarn implements pointer cursor sessions (the Metadata cursor mode).
    pub cursor_sessions: bool,
    /// Skarn shows screenshot pickers and its colour picker (`skarn_screenshot_manager_v1`).
    pub screenshots: bool,
    /// Skarn lets applications control the seat (`skarn_remote_desktop_manager_v1`).
    pub remote_desktop: bool,
}

impl Capabilities {
    /// RemoteDesktop `AvailableDeviceTypes`: Skarn has a keyboard, a pointer and a touchscreen
    /// for a session whenever it lets applications control the seat at all.
    pub fn device_types(&self) -> DeviceTypes {
        if self.remote_desktop {
            DeviceTypes::all()
        } else {
            DeviceTypes::empty()
        }
    }
}

/// A live source the user chose or a restore resolved.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum SourceRef {
    /// An output, by its `wl_output` name.
    Output { name: String },
    /// A window, by its toplevel identifier.
    Toplevel { identifier: String },
    /// All outputs as laid out ("All monitors").
    AllOutputs,
}

/// What restore data stores for one source, and what a started cast reports for the next
/// restore data: enough to find the same monitor or window again after a restart.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PersistedSource {
    /// An output: its connector and its EDID identity as Skarn reports it, and whether no other
    /// output carried that identity when the stream started. Only then does the identity find
    /// the monitor away from its connector: of twins, the one found elsewhere may be the other.
    Output {
        connector: String,
        make: String,
        model: String,
        serial: String,
        unique: bool,
    },
    /// A window: its application, its title and its identifier, which lasts while Skarn runs.
    Window {
        app_id: String,
        title: String,
        identifier: String,
    },
    /// All outputs.
    AllOutputs,
}

/// Whether and how long the application wants its choice remembered (ScreenCast
/// `persist_mode`, and the picker's `persist_mode`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum PersistMode {
    /// Not at all: the picker shows no Remember switch.
    #[default]
    None = 0,
    /// While the application runs.
    Transient = 1,
    /// Until the user revokes it.
    Persistent = 2,
}

impl PersistMode {
    /// The mode for a D-Bus `persist_mode`, larger values clamped to [`PersistMode::Persistent`].
    pub fn from_dbus(mode: u32) -> Self {
        match mode {
            0 => PersistMode::None,
            1 => PersistMode::Transient,
            _ => PersistMode::Persistent,
        }
    }
}

/// A picker to show, for a screencast or a screenshot.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PickRequest {
    /// The requesting application ("" for host applications without an id).
    pub app_id: String,
    /// Its human-readable name, or "" to have Skarn look it up from `app_id`.
    pub app_name: String,
    /// The requesting window in the xdg-desktop-portal syntax, or "".
    pub parent_window: String,
    /// What may be chosen ([`PickerTypes::for_request`]).
    pub types: PickerTypes,
    /// Whether several sources may be chosen.
    pub multiple: bool,
    /// The application's persist mode: anything but none shows the Remember switch.
    pub persist_mode: PersistMode,
    /// The Show cursor switch's initial state: on unless the application asked for Hidden.
    pub cursor_default_visible: bool,
    /// The Remember switch's initial state.
    pub remember_default: bool,
    /// Sources to select when the picker opens: what a partial restore resolved.
    pub preselect: Vec<SourceRef>,
}

/// Why a picker ended without a choice.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PickerCancel {
    /// The user cancelled it (response 1).
    Dismissed,
    /// The requesting window went away while it was up (response 2).
    ParentClosed,
}

/// How a picker ended.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PickOutcome {
    /// The user chose `sources`, in the order they chose them, each with the window's logical
    /// size for a window, and set the two switches.
    Selected {
        sources: Vec<(SourceRef, Option<(i32, i32)>)>,
        cursor_visible: bool,
        remember: bool,
    },
    /// No choice.
    Cancelled { reason: PickerCancel },
    /// Skarn cannot show a picker: no portal protocol, no picker support, no output, or too
    /// many dialogs queued (response 2).
    Unavailable,
}

/// One stream to start.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CastRequest {
    pub source: SourceRef,
    /// The stream's public id (`id` in the Start results): its position in the pick, or the id
    /// the restore data carried, so that it stays stable across restores.
    pub stream_id: String,
    /// A window's logical size as the picker reported it. Without it (a restored window) the
    /// media thread asks Skarn for it.
    pub logical_size: Option<(i32, i32)>,
}

/// A started stream, with what the Start results and the next restore data need.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StreamInfo {
    pub cast: CastId,
    /// The PipeWire node id the application connects to.
    pub node_id: u32,
    /// The node's `object.serial` (`pipewire-serial`).
    pub serial: Option<u64>,
    /// 1 for monitors and all outputs, 2 for windows.
    pub source_type: SourceTypes,
    /// The logical position of a monitor stream; none for windows.
    pub position: Option<(i32, i32)>,
    /// The logical size.
    pub size: (i32, i32),
    /// `mapping_id`: the connector, `skarn-workspace` (all outputs, under their name from before
    /// S1, which applications may have stored) or `window:<identifier>`.
    pub mapping_id: String,
    pub stream_id: String,
    pub persisted: PersistedSource,
}

/// Why streams could not be started (response 2).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CastError {
    /// PipeWire does not run, or refused the connection.
    NoPipeWire(String),
    /// A chosen source went away before its stream started.
    SourceGone,
    /// A step did not finish in time; names the step.
    Timeout(&'static str),
    /// The Wayland side failed.
    Wayland(String),
    /// The compositor lacks what the stream needs.
    Unsupported,
}

impl std::fmt::Display for CastError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CastError::NoPipeWire(err) => write!(f, "PipeWire is not available: {err}"),
            CastError::SourceGone => f.write_str("the source went away"),
            CastError::Timeout(step) => write!(f, "timed out waiting for {step}"),
            CastError::Wayland(err) => write!(f, "Wayland error: {err}"),
            CastError::Unsupported => f.write_str("the compositor cannot capture this source"),
        }
    }
}

impl std::error::Error for CastError {}

/// Why a running stream ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum EndReason {
    /// Its source went away: the output was unplugged, the window closed, or Skarn stopped the
    /// capture.
    SourceGone,
    /// Captures kept failing.
    CaptureFailed,
    /// The PipeWire stream failed or was disconnected.
    StreamFailed,
    /// The PipeWire daemon went away; every stream ends with it.
    PipeWireGone,
}

/// Why Skarn refused a shortcut grab (`skarn_shortcut_v1.reject_reason`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum RejectReason {
    /// The trigger cannot be parsed, names NUM or has no key.
    Invalid,
    /// No Super, Ctrl or Alt modifier, and the key is not F1–F24 or an XF86 key.
    Unsafe,
    /// One of Skarn's own bindings or a VT switch uses the trigger.
    Reserved,
    /// Another shortcut uses the trigger.
    Taken,
    /// No shortcut support, or the grab limit is reached.
    Unavailable,
}

/// Skarn's first answer to a shortcut grab.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Registration {
    /// The grab is active: the canonical trigger and how to press it, for people.
    Registered {
        trigger: String,
        trigger_description: String,
    },
    Rejected(RejectReason),
}

/// What a shortcuts dialog is for (`skarn_shortcuts_dialog_v1.mode`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum DialogMode {
    /// An application asks for shortcuts: consent (Allow) and assignment.
    #[default]
    Bind,
    /// The user edits an application's shortcuts (Save).
    Configure,
}

/// One row of a shortcuts dialog.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ShortcutRow {
    pub id: String,
    pub description: String,
    /// What the application suggests, already in Skarn's chord syntax.
    pub preferred_trigger: Option<String>,
    /// What the user assigned before.
    pub current_trigger: Option<String>,
    /// The application asks for this shortcut for the first time.
    pub new: bool,
}

/// A shortcuts dialog to show.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ShortcutsDialogRequest {
    pub app_id: String,
    /// The application's human-readable name, or "" to have Skarn look it up.
    pub app_name: String,
    /// Chooses the output the dialog appears on.
    pub parent_window: String,
    pub mode: DialogMode,
    pub rows: Vec<ShortcutRow>,
}

/// The confirmed trigger of one dialog row.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Assignment {
    pub id: String,
    /// Canonical, or "" when the user left the row unassigned.
    pub trigger: String,
    /// "" when `trigger` is.
    pub trigger_description: String,
}

/// How a shortcuts dialog ended.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ShortcutsDialogOutcome {
    /// The user confirmed: one assignment per row.
    Done(Vec<Assignment>),
    /// The user dismissed the dialog (response 1).
    Cancelled,
    /// Skarn cannot show the dialog (response 2).
    Unavailable,
}

/// Skarn's answer to a dialog client: whether the parent window exists, and its application.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DialogParent {
    pub found: bool,
    /// The parent's application id, "" when unknown.
    pub app_id: String,
}

/// What a screenshot shows.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum ScreenshotSource {
    /// The whole screen: the only output when there is one, else every output as laid out
    /// (all outputs).
    Screen,
    /// A source the user chose.
    Source(SourceRef),
}

/// How the four bytes of a captured pixel are ordered in memory.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PixelOrder {
    /// Blue, green, red, then alpha or padding (`XRGB8888`, `ARGB8888`).
    Bgra,
    /// Red, green, blue, then alpha or padding (`XBGR8888`, `ABGR8888`).
    Rgba,
}

/// One captured frame, as Skarn wrote it: upright, sRGB, rows of four-byte pixels.
#[derive(Clone, PartialEq, Eq)]
pub struct Image {
    pub width: u32,
    pub height: u32,
    /// Bytes from one row to the next.
    pub stride: usize,
    pub order: PixelOrder,
    /// Whether the fourth byte is alpha (premultiplied, as `wl_shm` has it) rather than
    /// padding: a window's frames may be translucent, an output's never are.
    pub alpha: bool,
    pub data: Vec<u8>,
}

impl std::fmt::Debug for Image {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Image")
            .field("width", &self.width)
            .field("height", &self.height)
            .field("stride", &self.stride)
            .field("order", &self.order)
            .field("alpha", &self.alpha)
            .field("data", &format_args!("{} bytes", self.data.len()))
            .finish()
    }
}

impl Image {
    /// Red, green, blue and alpha of pixel (`x`, `y`), alpha 255 for an image without;
    /// `None` outside the image.
    pub fn pixel(&self, x: u32, y: u32) -> Option<[u8; 4]> {
        if x >= self.width || y >= self.height {
            return None;
        }
        let at = y as usize * self.stride + x as usize * 4;
        let [first, green, third, fourth] = *self.data.get(at..at + 4)?.first_chunk::<4>()?;
        let (red, blue) = match self.order {
            PixelOrder::Bgra => (third, first),
            PixelOrder::Rgba => (first, third),
        };
        Some([red, green, blue, if self.alpha { fourth } else { 255 }])
    }
}

/// How a colour picker ended.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ColorPick {
    /// The user clicked pixel (`x`, `y`) of the captures of output `output`.
    Picked { output: String, x: i32, y: i32 },
    /// The user cancelled it (response 1).
    Cancelled,
    /// Skarn cannot show a colour picker: no screenshot manager, no output, or too many dialogs
    /// queued (response 2).
    Unavailable,
}

bitflags! {
    /// What the user may do with a notification's file (`skarn_notifier_v1.action`).
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
    pub struct NotifyActions: u32 {
        /// Clicking the notification opens the file with the default application.
        const OPEN = 1;
        /// A "Show in Folder" button shows the file in the file manager.
        const SHOW_IN_FOLDER = 2;
    }
}

/// How urgent a notification is, as `org.freedesktop.Notifications` spells it (the byte of the
/// `urgency` hint).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum NotifyUrgency {
    Low = 0,
    #[default]
    Normal = 1,
    Critical = 2,
}

/// A notification Skarn asks the portal to show (`skarn_notifier_v1.notify`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct NotifyRequest {
    pub app_name: String,
    pub app_icon: String,
    pub summary: String,
    /// Plain text: the portal escapes it for a server that reads markup.
    pub body: String,
    /// The absolute path of an image to show, or "".
    pub image: String,
    /// The absolute path `actions` act on, or "", in which case there are none.
    pub file: String,
    pub actions: NotifyActions,
    pub urgency: NotifyUrgency,
    /// Milliseconds; -1 leaves it to the server, 0 never expires.
    pub timeout: i32,
}

/// An application that asks to control the seat, which Skarn asks the user about.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RemoteRequest {
    /// The requesting application ("" for host applications without an id).
    pub app_id: String,
    /// Its human-readable name, or "" to have Skarn look it up from `app_id`.
    pub app_name: String,
    /// The requesting window in the xdg-desktop-portal syntax, or "": chooses the output the
    /// dialog appears on.
    pub parent_window: String,
    /// What it asks to control: never empty.
    pub devices: DeviceTypes,
}

/// Skarn's answer to an application that asked to control the seat.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum RemoteAnswer {
    /// The user allowed it, for these devices: those asked for that Skarn has.
    Granted(DeviceTypes),
    /// The user refused (response 1).
    Denied,
    /// Skarn cannot ask: no remote desktop manager, no output, or too many dialogs queued
    /// (response 2).
    Unavailable,
}

/// One input event of a session that controls the seat. Positions are logical pixels inside
/// their target, a source the session shares; keys and buttons are Linux input event codes.
#[derive(Clone, Debug, PartialEq)]
pub enum RemoteInput {
    /// The pointer moved by a distance.
    PointerMotion { dx: f64, dy: f64 },
    /// The pointer is at a position in `target`.
    PointerMotionAbsolute { target: SourceRef, x: f64, y: f64 },
    PointerButton { button: u32, pressed: bool },
    /// A smooth scroll, as a touchpad scrolls; `finish` ends the gesture.
    PointerAxis { dx: f64, dy: f64, finish: bool },
    /// A wheel turned by whole notches, positive down or to the right.
    PointerAxisDiscrete { horizontal: bool, steps: i32 },
    KeyboardKeycode { keycode: u32, pressed: bool },
    /// The key that types `keysym` in the seat's layout.
    KeyboardKeysym { keysym: u32, pressed: bool },
    /// Finger `slot` went down at a position in `target`.
    TouchDown {
        target: SourceRef,
        slot: u32,
        x: f64,
        y: f64,
    },
    TouchMotion {
        target: SourceRef,
        slot: u32,
        x: f64,
        y: f64,
    },
    TouchUp { slot: u32 },
}

impl RemoteInput {
    /// The device that sends this.
    pub fn device(&self) -> DeviceTypes {
        match self {
            RemoteInput::PointerMotion { .. }
            | RemoteInput::PointerMotionAbsolute { .. }
            | RemoteInput::PointerButton { .. }
            | RemoteInput::PointerAxis { .. }
            | RemoteInput::PointerAxisDiscrete { .. } => DeviceTypes::POINTER,
            RemoteInput::KeyboardKeycode { .. } | RemoteInput::KeyboardKeysym { .. } => DeviceTypes::KEYBOARD,
            RemoteInput::TouchDown { .. } | RemoteInput::TouchMotion { .. } | RemoteInput::TouchUp { .. } => {
                DeviceTypes::TOUCHSCREEN
            }
        }
    }
}

/// What the D-Bus side asks of the media thread.
#[derive(Debug)]
pub enum MediaCommand {
    /// The portal serves on the bus: tell Skarn (`skarn_portal_manager_v1.ready`), which then
    /// runs its startup commands.
    Ready,
    /// Show a screencast picker and answer how it ended.
    Pick {
        id: OpId,
        req: PickRequest,
        reply: oneshot::Sender<PickOutcome>,
    },
    /// Close picker `id` without an answer (the request was closed): a screencast or a
    /// screenshot picker.
    CancelPick { id: OpId },
    /// Show a picker for a screenshot and answer how it ended, as [`MediaCommand::Pick`]
    /// answers: one source, never remembered.
    PickScreenshot {
        id: OpId,
        req: PickRequest,
        reply: oneshot::Sender<PickOutcome>,
    },
    /// Show Skarn's colour picker, its card over `parent_window`, and answer how it ended.
    PickColor {
        id: OpId,
        parent_window: String,
        reply: oneshot::Sender<ColorPick>,
    },
    /// Close colour picker `id`: without an answer while it is up, or, after it picked, once the
    /// pixel is captured (or will not be), which gives Skarn back the seat it holds meanwhile.
    CancelPickColor { id: OpId },
    /// Capture one frame of `source` into shared memory, with the pointer when
    /// `paint_cursors`, and answer with it.
    Screenshot {
        id: OpId,
        source: ScreenshotSource,
        paint_cursors: bool,
        reply: oneshot::Sender<Result<Image, CastError>>,
    },
    /// Stop screenshot `id`'s capture without an answer.
    CancelScreenshot { id: OpId },
    /// Find the live sources restore data describes, `None` for each that is gone or not
    /// allowed by `types`. No two entries resolve to the same source.
    ResolveRestore {
        sources: Vec<PersistedSource>,
        types: SourceTypes,
        reply: oneshot::Sender<Vec<Option<SourceRef>>>,
    },
    /// Start the streams of a session, all or none.
    StartCasts {
        session: SessionKey,
        casts: Vec<CastRequest>,
        cursor: CursorMode,
        reply: oneshot::Sender<Result<Vec<StreamInfo>, CastError>>,
    },
    /// Stop every stream of a session.
    StopCasts { session: SessionKey },
    /// Show a shortcuts dialog and answer how it ended.
    ShortcutsDialog {
        id: OpId,
        req: ShortcutsDialogRequest,
        reply: oneshot::Sender<ShortcutsDialogOutcome>,
    },
    /// Close shortcuts dialog `id` without an answer.
    CancelShortcutsDialog { id: OpId },
    /// Grab `trigger` for `key` and answer with Skarn's first answer. A later rejection of the
    /// active grab arrives as [`MediaEvent::ShortcutRejected`].
    RegisterShortcut {
        key: ShortcutKey,
        trigger: String,
        reply: oneshot::Sender<Registration>,
    },
    /// Release the grab of `key`.
    UnregisterShortcut { key: ShortcutKey },
    /// Hand Skarn its end of a dialog process's socket, parented to `parent_window`, and answer
    /// with the parent Skarn resolved.
    CreateDialogClient {
        id: OpId,
        socket: OwnedFd,
        parent_window: String,
        modal: bool,
        reply: oneshot::Sender<DialogParent>,
    },
    /// Forget dialog client `id`'s parent (destroys its `skarn_portal_dialog_v1`).
    ReleaseDialogClient { id: OpId },
    /// Tell Skarn how notification `serial` went: shown (`sent`), or not (`failed`, with the
    /// reason for its log).
    NotifyResult { serial: u32, result: Result<(), String> },
    /// Have Skarn ask the user whether the application of `session` may control the seat, and
    /// answer with what they said. After a grant the session's input reaches the seat until
    /// [`MediaCommand::RemoteStop`], or until Skarn ends it ([`MediaEvent::RemoteClosed`]).
    RemoteStart {
        session: SessionKey,
        req: RemoteRequest,
        reply: oneshot::Sender<RemoteAnswer>,
    },
    /// End the remote control of `session`: its dialog closes without an answer, or what it
    /// holds is released and its libei connections close.
    RemoteStop { session: SessionKey },
    /// Send the seat one input event of `session`.
    RemoteNotify { session: SessionKey, input: RemoteInput },
    /// Ask for a libei connection to `session`, and answer with its socket, or with none when
    /// there is none to have.
    RemoteConnectEis {
        session: SessionKey,
        reply: oneshot::Sender<Option<OwnedFd>>,
    },
    /// The portal is exiting: drop every stream and object and leave the loop.
    Shutdown,
}

/// What the media thread tells the D-Bus side.
#[derive(Debug)]
pub enum MediaEvent {
    /// A stream of `session` ended; the session closes when it was the last.
    CastEnded {
        session: SessionKey,
        cast: CastId,
        reason: EndReason,
    },
    /// The trigger of `key` was pressed. The time is CLOCK_MONOTONIC in milliseconds.
    ShortcutActivated {
        key: ShortcutKey,
        time_ms: u64,
        activation_token: Option<String>,
    },
    /// The trigger of `key` was released, or Skarn stopped delivering it while it was held.
    ShortcutDeactivated { key: ShortcutKey, time_ms: u64 },
    /// The active grab of `key` is gone (a configuration reload gave its trigger to Skarn).
    ShortcutRejected { key: ShortcutKey, reason: RejectReason },
    /// The parent window of dialog client `id` went away.
    DialogParentClosed { id: OpId },
    /// Skarn asks for notification `serial` to be shown. The D-Bus side answers each with one
    /// [`MediaCommand::NotifyResult`].
    Notify { serial: u32, notification: NotifyRequest },
    /// Skarn ended the remote control of `session` (the user took it back): the session closes.
    RemoteClosed { session: SessionKey },
    /// One batch of variables to export to the session (an empty value unsets).
    Environment(Vec<(String, String)>),
    /// Skarn closed the Wayland connection: the portal exits normally.
    Disconnected,
    /// The Wayland connection failed or the media thread panicked: the portal exits with an
    /// error, and Skarn restarts it.
    Fatal(String),
}

/// The media thread is gone: a command could not be sent, or its reply sender was dropped.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MediaGone;

impl std::fmt::Display for MediaGone {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the media thread is gone")
    }
}

impl std::error::Error for MediaGone {}

/// The D-Bus side's end of the command channel. Cheap to clone; the media thread's channel
/// closes once every handle is gone.
#[derive(Clone, Debug)]
pub struct MediaHandle {
    tx: calloop::channel::Sender<MediaCommand>,
}

impl MediaHandle {
    /// Sends `command`. Fails only when the media thread is gone.
    pub fn send(&self, command: MediaCommand) -> Result<(), MediaGone> {
        self.tx.send(command).map_err(|_| MediaGone)
    }

    /// Sends the command `command` builds around a reply channel and waits for the answer.
    pub async fn ask<T>(&self, command: impl FnOnce(oneshot::Sender<T>) -> MediaCommand) -> Result<T, MediaGone> {
        let (reply, answer) = oneshot::channel();
        self.send(command(reply))?;
        answer.await.map_err(|_| MediaGone)
    }
}

/// Sends `undo` to the media thread if dropped before it is disarmed: what a D-Bus method asked
/// for (a picker, casts, a still) goes when the method is dropped before the answer came, its
/// request having been closed.
pub struct Undo<'a> {
    media: &'a MediaHandle,
    undo: Option<MediaCommand>,
}

impl<'a> Undo<'a> {
    pub fn new(media: &'a MediaHandle, undo: MediaCommand) -> Self {
        Undo {
            media,
            undo: Some(undo),
        }
    }

    /// The answer came: nothing to undo.
    pub fn disarm(mut self) {
        self.undo = None;
    }

    /// Sends the undo now: what was asked for is done with.
    pub fn now(mut self) {
        if let Some(undo) = self.undo.take() {
            // The media thread is gone when it cannot be told; it took everything with it.
            let _ = self.media.send(undo);
        }
    }
}

impl Drop for Undo<'_> {
    fn drop(&mut self) {
        if let Some(undo) = self.undo.take() {
            tracing::debug!("dropped before the answer came: {undo:?}");
            // The media thread is gone when it cannot be told; it took everything with it.
            let _ = self.media.send(undo);
        }
    }
}

/// Where the media thread sends its events.
pub type EventSender = mpsc::UnboundedSender<MediaEvent>;

/// The D-Bus side's end of the event channel.
pub type MediaEvents = mpsc::UnboundedReceiver<MediaEvent>;

/// The media thread's ends of the two channels.
#[derive(Debug)]
pub struct MediaEnd {
    /// The commands, a calloop event source for the thread's loop.
    pub commands: calloop::channel::Channel<MediaCommand>,
    pub events: EventSender,
}

/// Creates the two channels: the D-Bus side keeps the handle and the events, the media thread
/// gets the [`MediaEnd`].
pub fn channels() -> (MediaHandle, MediaEvents, MediaEnd) {
    let (tx, commands) = calloop::channel::channel();
    let (events, receiver) = mpsc::unbounded_channel();
    (MediaHandle { tx }, receiver, MediaEnd { commands, events })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn picker_types_follow_d21() {
        let both = SourceTypes::MONITOR | SourceTypes::WINDOW;
        assert_eq!(
            PickerTypes::for_request(both, true),
            PickerTypes::MONITOR | PickerTypes::ALL_OUTPUTS | PickerTypes::WINDOW
        );
        // Without working all-outputs sources the "All monitors" tile is not offered.
        assert_eq!(
            PickerTypes::for_request(both, false),
            PickerTypes::MONITOR | PickerTypes::WINDOW
        );
        assert_eq!(PickerTypes::for_request(SourceTypes::WINDOW, true), PickerTypes::WINDOW);
        assert_eq!(
            PickerTypes::for_request(SourceTypes::empty(), true),
            PickerTypes::empty()
        );
    }

    #[test]
    fn values_match_the_wire() {
        assert_eq!(
            [CursorMode::Hidden, CursorMode::Embedded, CursorMode::Metadata].map(|mode| mode as u32),
            [1, 2, 4]
        );
        assert_eq!(
            (CursorModes::HIDDEN | CursorModes::EMBEDDED).bits(),
            3,
            "AvailableCursorModes without Metadata"
        );
        assert_eq!((SourceTypes::MONITOR | SourceTypes::WINDOW).bits(), 3);
        assert_eq!(
            [DeviceTypes::KEYBOARD, DeviceTypes::POINTER, DeviceTypes::TOUCHSCREEN].map(|device| device.bits()),
            [1, 2, 4]
        );
        assert_eq!(
            [NotifyActions::OPEN, NotifyActions::SHOW_IN_FOLDER].map(|actions| actions.bits()),
            [1, 2]
        );
        assert_eq!(
            [NotifyUrgency::Low, NotifyUrgency::Normal, NotifyUrgency::Critical].map(|urgency| urgency as u8),
            [0, 1, 2]
        );
        assert_eq!(
            [0, 1, 2, 3, u32::MAX].map(PersistMode::from_dbus),
            [
                PersistMode::None,
                PersistMode::Transient,
                PersistMode::Persistent,
                PersistMode::Persistent,
                PersistMode::Persistent
            ]
        );
    }

    #[test]
    fn a_dropped_reply_means_the_media_thread_is_gone() {
        let runtime = tokio::runtime::Builder::new_current_thread().build().unwrap();
        let (media, _events, end) = channels();
        let thread = std::thread::spawn(move || {
            // Answer the first command, drop the second's reply.
            match end.commands.recv().unwrap() {
                MediaCommand::ResolveRestore { reply, .. } => reply.send(vec![Some(SourceRef::AllOutputs)]).unwrap(),
                command => panic!("unexpected {command:?}"),
            }
            drop(end.commands.recv().unwrap());
        });
        let ask = |media: MediaHandle| async move {
            media
                .ask(|reply| MediaCommand::ResolveRestore {
                    sources: vec![PersistedSource::AllOutputs],
                    types: SourceTypes::MONITOR,
                    reply,
                })
                .await
        };
        assert_eq!(
            runtime.block_on(ask(media.clone())),
            Ok(vec![Some(SourceRef::AllOutputs)])
        );
        assert_eq!(runtime.block_on(ask(media.clone())), Err(MediaGone));
        thread.join().unwrap();
        // The receiving end is gone with the thread.
        assert_eq!(media.send(MediaCommand::Ready), Err(MediaGone));
    }
}
