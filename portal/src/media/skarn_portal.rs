//! The portal's end of `skarn_portal_v1`: `skarn_portal_manager_v1`, the global Skarn shows only
//! to the portal it spawned.
//!
//! Right after the bind Skarn sends what it can do (`capabilities`, once), the identity of every
//! output (`output_identity`, paired with the outputs by name in the model) and a first batch of
//! variables to export (`export_environment` … `export_environment_done`). The startup
//! roundtrips wait for all three, so the D-Bus side knows the capabilities before it serves and
//! finds the first batch among its events before it claims its name. Later, Skarn sends the
//! identity of each new output and a new batch whenever an exported variable changes; every
//! batch goes to the D-Bus side as it is complete.
//!
//! `ready` tells Skarn that the portal serves, which releases its startup commands. The D-Bus
//! side asks for it once it has applied the first batch and owns its name; Skarn raises a
//! protocol error on a second one, so it goes out once at most, and never before a batch
//! arrived.
//!
//! A ScreenCast Start asks the user through a screencast picker
//! (`skarn_screencast_picker_v1`): the portal describes the choice (`set_*`, `preselect_*`),
//! sends `show`, and Skarn answers once, with the sources the user chose (`selected_*`, then
//! `done`) or with `cancelled`. A Skarn without the `picker` capability answers
//! `cancelled(unavailable)`, which is no error. Without the manager there is nobody to ask, and
//! the answer is unavailable at once. `SKARN_PORTAL_AUTOPICK`, a switch for development builds,
//! skips the picker and shares an output as if the user had chosen it ([`AutoPick`]).
//!
//! The picker names outputs and windows, which the standard source managers turn into capture
//! sources; "All monitors", all outputs, only the manager can make
//! (`create_all_outputs_source`). Skarn without the `all_outputs_source` capability hands out inert
//! ones, whose capture stops at once, so the portal asks for one only with the capability.
//!
//! Global shortcuts go through the manager too. A grab (`register_shortcut`, a
//! `skarn_shortcut_v1` per shortcut of an application) is answered once, `registered` with
//! Skarn's canonical trigger and its description, or `rejected`; that first answer goes back to
//! the command that asked for it. Afterwards the grab reports every press and release of its
//! trigger with the key's CLOCK_MONOTONIC time, which the D-Bus side gets in milliseconds, and
//! Skarn may take it back (`rejected`, after a configuration reload), which the D-Bus side hears
//! of as an event. Releasing a grab destroys it. The shortcuts dialog
//! (`skarn_shortcuts_dialog_v1`) is described row by row and shown like a picker, and answers
//! once: an assignment per row, then `done`, or `cancelled`. Without the manager, grabs are
//! refused and dialogs unavailable at once; a Skarn without the `shortcuts` capability answers
//! them so itself.
//!
//! Every request stays well inside a Wayland message: a request with several strings could
//! exceed the 4096 bytes libwayland accepts although each string alone is short enough, and the
//! connection would end. What would not fit is left out or cut ([`request_size`]).
//!
//! The file chooser is a process of its own, which Skarn parents to the requesting window
//! through a dialog client (`create_dialog_client`): the portal hands Skarn one end of a socket
//! pair, which Skarn takes as a new, unprivileged client whose windows are transient children of
//! the parent window, and the chooser gets the other end as its Wayland connection. Skarn
//! answers once with the parent it found (`skarn_portal_dialog_v1.parent`, whose application id
//! the chooser gets as the key of its memory), which goes back to the command that asked, and
//! later tells when the parent window went away (`parent_closed`), which the D-Bus side hears
//! of as an event. Releasing a dialog client destroys its object; the client itself stays until
//! the chooser's process exits. A Skarn without the `dialog_clients` capability takes dialog
//! clients too, without a parent; without the manager there is nobody to hand the socket to.
//!
//! Screenshots and colours go through the protocol's second global, `skarn_screenshot_manager_v1`,
//! which a Skarn that implements them offers (its presence is the capability). A picker for a
//! screenshot is a `skarn_screencast_picker_v1` it creates, described and answered like the
//! screencast picker, but for one source and never remembered, so the portal sends neither
//! `set_multiple` nor `set_persist`. The colour picker (`skarn_color_picker_v1`) answers once:
//! the output and the pixel of its captures the user clicked, which the portal then captures
//! itself, or `cancelled`. After a pick Skarn holds the seat until the picker is destroyed, so the
//! object is kept until the D-Bus side is done with its capture (`MediaCommand::CancelPickColor`);
//! a cancelled one goes at once. Without the screenshot manager both are unavailable at once.
//!
//! Notifications come through the third global, `skarn_notifier_v1`, which a Skarn that sends
//! them offers: Skarn has no D-Bus connection of its own. Each `notify` goes to the D-Bus side
//! as an event, which shows it and answers with a command that becomes exactly one `sent` or
//! `failed` for its serial ([`crate::notify`]). The actions the user invokes are the portal's
//! to carry out; Skarn hears nothing of them.
//!
//! Remote control goes through the fourth global, `skarn_remote_desktop_manager_v1`, which a
//! Skarn that lets applications control the seat offers (its presence is the capability). A
//! RemoteDesktop Start creates one `skarn_remote_session_v1`, named by its D-Bus session; Skarn
//! asks the user in a dialog of its own and answers once, `granted` with the devices or
//! `denied`. After a grant the session's input goes to Skarn request by request, positions
//! inside the output, window or all-outputs source they belong to; nothing here decides whether
//! it reaches the seat, which is Skarn's to say (not while the screen is locked, never into
//! Skarn's own dialogs). `connect_eis` asks for a libei connection, which Skarn answers in
//! order with a socket or with none. Skarn may end a session (`closed`, the user took the
//! control back), which the D-Bus side hears of as an event; stopping one destroys its object.
//! A number that is not finite, or a name too long for a request, is left out rather than sent:
//! Skarn raises protocol errors for what it cannot read, and they end the connection.

use std::collections::{HashMap, VecDeque};
use std::fmt;
use std::os::fd::{AsFd, OwnedFd};

use skarn_protocols::portal::v1::client::skarn_color_picker_v1::{self, SkarnColorPickerV1};
use skarn_protocols::portal::v1::client::skarn_notifier_v1::{self, SkarnNotifierV1};
use skarn_protocols::portal::v1::client::skarn_portal_dialog_v1::{self, SkarnPortalDialogV1};
use skarn_protocols::portal::v1::client::skarn_portal_manager_v1::{
    self, Capability, DialogFlags, SkarnPortalManagerV1,
};
use skarn_protocols::portal::v1::client::skarn_remote_desktop_manager_v1::{Device, SkarnRemoteDesktopManagerV1};
use skarn_protocols::portal::v1::client::skarn_remote_session_v1::{self, SkarnRemoteSessionV1};
use skarn_protocols::portal::v1::client::skarn_screencast_picker_v1::{
    self, CancelReason, SkarnScreencastPickerV1, SourceType,
};
use skarn_protocols::portal::v1::client::skarn_screenshot_manager_v1::SkarnScreenshotManagerV1;
use skarn_protocols::portal::v1::client::skarn_shortcut_v1::{self, SkarnShortcutV1};
use skarn_protocols::portal::v1::client::skarn_shortcuts_dialog_v1::{self, Mode, RowFlags, SkarnShortcutsDialogV1};
use tokio::sync::oneshot;
use wayland_client::protocol::wl_registry::WlRegistry;
use wayland_client::{Connection, Dispatch, QueueHandle, WEnum};
use wayland_protocols::ext::image_capture_source::v1::client::ext_image_capture_source_v1::ExtImageCaptureSourceV1;

use super::MediaState;
use super::api::{
    Assignment, Capabilities, ColorPick, DeviceTypes, DialogMode, DialogParent, MediaEvent, NotifyActions,
    NotifyRequest, NotifyUrgency, OpId, PersistMode, PickOutcome, PickRequest, PickerCancel, PickerTypes, Registration,
    RejectReason, RemoteAnswer, RemoteInput, RemoteRequest, SessionKey, ShortcutKey, ShortcutsDialogOutcome,
    ShortcutsDialogRequest, SourceRef,
};
use super::model::{Model, OutputIdentity};

/// The managers' version: every interface of the protocol is version 1 and stays so.
const VERSION: u32 = 1;

/// The longest string Skarn accepts in a request (`invalid_string` beyond it, which ends the
/// connection). It leaves room in one message for the request and for the event that echoes the
/// string back (`toplevel_info`).
pub const MAX_STRING: usize = 4000;

/// The most bytes one request may take on the wire. wayland-server reads each request into a
/// buffer of this size, and a request that does not fit ends the connection before Skarn ever
/// sees it: several strings of [`MAX_STRING`] bytes in one request are too many.
const MAX_MESSAGE: usize = 4096;

/// The most bytes a request of the shortcut grabs and dialogs takes on the wire, its header
/// included. It stays within [`MAX_MESSAGE`], and as it is no more than [`MAX_STRING`], no string
/// in such a request can be longer than Skarn accepts either.
pub const MAX_REQUEST: usize = MAX_STRING;

/// The most bytes of a notification's failure reason that go to Skarn, which only logs it: a
/// D-Bus error message can be any length.
pub const MAX_REASON: usize = 1024;

/// Skarn refuses a shortcuts dialog with more rows.
const MAX_DIALOG_ROWS: usize = 128;

/// The largest distance or position a request carries: a `wl_fixed` has 23 bits before the
/// point. Nothing a session sends comes near it; what does is cut to it.
const FIXED_MAX: f64 = 8_388_607.0;

/// `value` as a request carries it, cut to [`FIXED_MAX`]; `None` for one that is no number.
pub fn fixed(value: f64) -> Option<f64> {
    value.is_finite().then(|| value.clamp(-FIXED_MAX, FIXED_MAX))
}

/// How many bytes a request takes on the wire: the 8-byte header, `words` arguments of 32 bits
/// (integers, enums, objects, new ids) and `strings`, each its length, its bytes and a NUL,
/// padded to 32 bits; a null string is its length alone.
pub fn request_size(words: usize, strings: &[Option<&str>]) -> usize {
    let strings: usize = strings
        .iter()
        .map(|string| 4 + string.map_or(0, |string| (string.len() + 1).next_multiple_of(4)))
        .sum();
    8 + 4 * words + strings
}

/// The time of a shortcut event, CLOCK_MONOTONIC as the protocol splits it, in milliseconds.
pub fn millis(tv_sec_hi: u32, tv_sec_lo: u32, tv_nsec: u32) -> u64 {
    let seconds = (u64::from(tv_sec_hi) << 32) | u64::from(tv_sec_lo);
    seconds
        .saturating_mul(1000)
        .saturating_add(u64::from(tv_nsec) / 1_000_000)
}

/// Skarn honours this many preselects of a picker and ignores the rest.
const MAX_PRESELECTS: usize = 16;

/// The development switch that shares an output without asking.
pub const AUTOPICK_ENV: &str = "SKARN_PORTAL_AUTOPICK";

/// The bytes a request whose only arguments are `strings` takes on the wire ([`request_size`]).
pub fn request_len(strings: &[&str]) -> usize {
    let strings: Vec<Option<&str>> = strings.iter().copied().map(Some).collect();
    request_size(0, &strings)
}

/// Whether Skarn can take a request whose arguments are `strings`: none longer than
/// [`MAX_STRING`], and the whole request within [`MAX_MESSAGE`]. Either failure would end the
/// connection, and with it every screencast, so such a request is never sent.
pub fn request_fits(strings: &[&str]) -> bool {
    strings.iter().all(|string| string.len() <= MAX_STRING) && request_len(strings) <= MAX_MESSAGE
}

/// What answers a [`query_toplevel`](MediaState::query_toplevel): the window's logical size, or
/// `None` when Skarn knows no window of that identifier or cannot be asked.
pub type ToplevelSizeReply = Box<dyn FnOnce(&mut MediaState, Option<(i32, i32)>)>;

/// What `SKARN_PORTAL_AUTOPICK` shares instead of showing the picker: an output by its
/// connector name (`DP-1`), or `first`, the output Skarn listed first.
///
/// Only builds with debug assertions (the dev profile) honour it. A variable forgotten in the
/// session environment would otherwise let every application, Flatpak ones included, capture a
/// monitor without the user's consent; a release build ignores it with a warning.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AutoPick {
    First,
    Output(String),
}

impl AutoPick {
    /// The switch as `value` sets it in a build with (`honoured`) or without debug assertions.
    pub fn parse(value: Option<&str>, honoured: bool) -> Option<AutoPick> {
        let value = value.map(str::trim).filter(|value| !value.is_empty())?;
        if !honoured {
            tracing::warn!("{AUTOPICK_ENV} is ignored: only development builds share an output without asking");
            return None;
        }
        let autopick = match value {
            "first" => AutoPick::First,
            name => AutoPick::Output(name.to_owned()),
        };
        tracing::warn!("{AUTOPICK_ENV}: every Start shares {autopick} without asking (a development switch)");
        Some(autopick)
    }

    /// The switch as the environment sets it, in this build.
    pub fn from_env() -> Option<AutoPick> {
        AutoPick::parse(std::env::var(AUTOPICK_ENV).ok().as_deref(), cfg!(debug_assertions))
    }

    /// The name of the output it shares among `model`'s, if there is one.
    fn output(&self, model: &Model) -> Option<String> {
        let output = match self {
            AutoPick::First => model.outputs().next(),
            AutoPick::Output(name) => model.output(name),
        };
        output.map(|output| output.info.name.clone())
    }
}

impl fmt::Display for AutoPick {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            AutoPick::First => f.write_str("the first output"),
            AutoPick::Output(name) => write!(f, "output {name}"),
        }
    }
}

/// A picker Skarn shows, and where its answer goes.
struct Picker {
    picker: SkarnScreencastPickerV1,
    /// What the user chose so far: `selected_*` come before `done`.
    sources: Vec<(SourceRef, Option<(i32, i32)>)>,
    reply: oneshot::Sender<PickOutcome>,
}

/// A shortcuts dialog Skarn shows, and where its answer goes.
struct ShortcutsDialog {
    dialog: SkarnShortcutsDialogV1,
    /// The ids of the rows it shows: `assigned` names one of them.
    rows: Vec<String>,
    /// What the user confirmed so far: `assigned` comes before `done`.
    assignments: Vec<Assignment>,
    reply: oneshot::Sender<ShortcutsDialogOutcome>,
}

/// A shortcut grab, and where Skarn's first answer goes.
struct Grab {
    grab: SkarnShortcutV1,
    /// `None` once Skarn answered.
    reply: Option<oneshot::Sender<Registration>>,
}

/// A colour picker Skarn shows, and where its answer goes.
struct ColorPicker {
    picker: SkarnColorPickerV1,
    /// `None` once it picked: it is kept, holding Skarn's seat, until the pixel is captured.
    reply: Option<oneshot::Sender<ColorPick>>,
}

/// A dialog client handed to Skarn, and where the parent it found goes.
struct DialogClient {
    dialog: SkarnPortalDialogV1,
    /// `None` once Skarn answered.
    reply: Option<oneshot::Sender<DialogParent>>,
}

/// A session that controls the seat, or asks to.
struct Remote {
    session: SkarnRemoteSessionV1,
    /// `None` once Skarn answered.
    reply: Option<oneshot::Sender<RemoteAnswer>>,
    /// The `connect_eis` requests Skarn has not answered, in order: it answers each with one
    /// `eis` or `eis_unavailable`, in the order asked.
    eis: VecDeque<oneshot::Sender<Option<OwnedFd>>>,
}

/// Where `ready` stands.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Ready {
    /// The D-Bus side has not asked for it.
    #[default]
    NotAsked,
    /// Asked before Skarn sent a batch: it goes out after the first one.
    AfterBatch,
    Sent,
}

/// The manager and what came through it.
#[derive(Default)]
pub struct SkarnPortal {
    manager: Option<SkarnPortalManagerV1>,
    /// `None` until the `capabilities` event.
    capabilities: Option<Capability>,
    /// The batch Skarn is sending.
    batch: Vec<(String, String)>,
    /// How many batches were complete.
    batches: u64,
    ready: Ready,
    /// The `query_toplevel` requests Skarn has not answered, in order: it answers each with one
    /// `toplevel_info`, in the order asked.
    queries: VecDeque<(String, ToplevelSizeReply)>,
    /// The pickers Skarn has not answered, by the D-Bus side's number.
    pickers: HashMap<OpId, Picker>,
    /// The shortcuts dialogs Skarn has not answered, by the D-Bus side's number.
    dialogs: HashMap<OpId, ShortcutsDialog>,
    /// The shortcut grabs, one per shortcut of an application.
    grabs: HashMap<ShortcutKey, Grab>,
    /// The dialog clients not released, by the D-Bus side's number.
    dialog_clients: HashMap<OpId, DialogClient>,
    /// The screenshot manager, when Skarn implements screenshots.
    screenshots: Option<SkarnScreenshotManagerV1>,
    /// The colour pickers Skarn has not answered, and those that picked and hold Skarn's seat
    /// until the pixel is captured, by the D-Bus side's number.
    color_pickers: HashMap<OpId, ColorPicker>,
    /// The notifier, when Skarn sends notifications.
    notifier: Option<SkarnNotifierV1>,
    /// The remote desktop manager, when Skarn lets applications control the seat.
    remote: Option<SkarnRemoteDesktopManagerV1>,
    /// The sessions that control the seat or ask to, by their D-Bus session.
    remotes: HashMap<SessionKey, Remote>,
    /// `SKARN_PORTAL_AUTOPICK`.
    autopick: Option<AutoPick>,
}

impl fmt::Debug for SkarnPortal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut pickers: Vec<&OpId> = self.pickers.keys().collect();
        pickers.sort_unstable();
        let mut dialogs: Vec<&OpId> = self.dialogs.keys().collect();
        dialogs.sort_unstable();
        let mut dialog_clients: Vec<&OpId> = self.dialog_clients.keys().collect();
        dialog_clients.sort_unstable();
        let mut color_pickers: Vec<&OpId> = self.color_pickers.keys().collect();
        color_pickers.sort_unstable();
        f.debug_struct("SkarnPortal")
            .field("manager", &self.manager)
            .field("capabilities", &self.capabilities)
            .field("batch", &self.batch)
            .field("batches", &self.batches)
            .field("ready", &self.ready)
            .field("queries", &self.queries.len())
            .field("pickers", &pickers)
            .field("dialogs", &dialogs)
            .field("grabs", &self.grabs.len())
            .field("dialog_clients", &dialog_clients)
            .field("screenshots", &self.screenshots)
            .field("color_pickers", &color_pickers)
            .field("notifier", &self.notifier)
            .field("remote", &self.remote)
            .field("remotes", &self.remotes.len())
            .field("autopick", &self.autopick)
            .finish()
    }
}

impl SkarnPortal {
    /// Binds the manager global `global`. Returns whether it did: there is only ever one.
    pub(super) fn bind(
        &mut self,
        registry: &WlRegistry,
        qh: &QueueHandle<MediaState>,
        global: u32,
        version: u32,
    ) -> bool {
        if self.manager.is_some() {
            tracing::warn!("ignoring a second skarn_portal_manager_v1 global ({global})");
            return false;
        }
        self.manager =
            Some(registry.bind::<SkarnPortalManagerV1, (), MediaState>(global, version.min(VERSION), qh, ()));
        true
    }

    /// Binds the screenshot manager global `global`. Returns whether it did: there is only ever
    /// one.
    pub(super) fn bind_screenshots(
        &mut self,
        registry: &WlRegistry,
        qh: &QueueHandle<MediaState>,
        global: u32,
        version: u32,
    ) -> bool {
        if self.screenshots.is_some() {
            tracing::warn!("ignoring a second skarn_screenshot_manager_v1 global ({global})");
            return false;
        }
        let manager = registry.bind::<SkarnScreenshotManagerV1, (), MediaState>(global, version.min(VERSION), qh, ());
        self.screenshots = Some(manager);
        true
    }

    /// Binds the notifier global `global`. Returns whether it did: there is only ever one, and
    /// Skarn numbers the serials of each bound object on its own, so a second would bring serials
    /// that clash with the first's.
    pub(super) fn bind_notifier(
        &mut self,
        registry: &WlRegistry,
        qh: &QueueHandle<MediaState>,
        global: u32,
        version: u32,
    ) -> bool {
        if self.notifier.is_some() {
            tracing::warn!("ignoring a second skarn_notifier_v1 global ({global})");
            return false;
        }
        self.notifier = Some(registry.bind::<SkarnNotifierV1, (), MediaState>(global, version.min(VERSION), qh, ()));
        true
    }

    /// Whether Skarn sends notifications through the portal.
    pub fn has_notifier(&self) -> bool {
        self.notifier.is_some()
    }

    /// Binds the remote desktop manager global `global`. Returns whether it did: there is only
    /// ever one.
    pub(super) fn bind_remote(
        &mut self,
        registry: &WlRegistry,
        qh: &QueueHandle<MediaState>,
        global: u32,
        version: u32,
    ) -> bool {
        if self.remote.is_some() {
            tracing::warn!("ignoring a second skarn_remote_desktop_manager_v1 global ({global})");
            return false;
        }
        let manager =
            registry.bind::<SkarnRemoteDesktopManagerV1, (), MediaState>(global, version.min(VERSION), qh, ());
        self.remote = Some(manager);
        true
    }

    /// Whether Skarn lets applications control the seat through the portal.
    pub fn has_remote(&self) -> bool {
        self.remote.is_some()
    }

    /// Has Skarn ask the user whether the application `req` names may control the seat as
    /// session `key`, and keeps `reply` for the answer, or hands `reply` back when nobody can be
    /// asked: without the remote desktop manager, for no device at all, or for an application id
    /// too long to send. A parent window or an application name that does not fit the request is
    /// left out.
    fn start_remote(
        &mut self,
        key: SessionKey,
        req: &RemoteRequest,
        qh: &QueueHandle<MediaState>,
        reply: oneshot::Sender<RemoteAnswer>,
    ) -> Result<(), oneshot::Sender<RemoteAnswer>> {
        let Some(manager) = &self.remote else {
            tracing::debug!("no skarn_remote_desktop_manager_v1: nobody to ask about remote control");
            return Err(reply);
        };
        let devices = Device::from_bits_truncate(req.devices.bits());
        if devices.is_empty() {
            tracing::warn!(session = %key, "remote control of no device was asked for");
            return Err(reply);
        }
        // The new id and the devices beside the strings.
        let create_size = |app_name: &str, parent_window: &str| {
            request_size(2, &[Some(&req.app_id), Some(app_name), Some(parent_window)])
        };
        let mut app_name = req.app_name.as_str();
        let mut parent_window = req.parent_window.as_str();
        if create_size(app_name, parent_window) > MAX_REQUEST {
            tracing::warn!(
                "leaving the parent window of {} bytes out of the remote control dialog",
                parent_window.len()
            );
            parent_window = "";
        }
        if create_size(app_name, parent_window) > MAX_REQUEST {
            tracing::warn!(
                "leaving the application name of {} bytes out of the remote control dialog",
                app_name.len()
            );
            app_name = "";
        }
        if create_size(app_name, parent_window) > MAX_REQUEST {
            tracing::warn!(
                "an application id of {} bytes: no remote control dialog",
                req.app_id.len()
            );
            return Err(reply);
        }
        if let Some(old) = self.remotes.remove(&key) {
            tracing::warn!(session = %key, "asking for remote control of a session that has it");
            old.session.destroy();
        }
        let session = manager.create_session(
            req.app_id.clone(),
            app_name.to_owned(),
            parent_window.to_owned(),
            devices,
            qh,
            key.clone(),
        );
        tracing::debug!(session = %key, app_id = req.app_id, ?devices, "asking Skarn for remote control");
        let remote = Remote {
            session,
            reply: Some(reply),
            eis: VecDeque::new(),
        };
        self.remotes.insert(key, remote);
        Ok(())
    }

    /// Ends the remote control of session `key`: destroying its object closes a dialog that is
    /// still up, releases what the session holds, and closes its libei connections. Whoever
    /// still waits for an answer of it hears that there is none.
    fn stop_remote(&mut self, key: &str) {
        if let Some(remote) = self.remotes.remove(key) {
            match remote.reply {
                Some(_) => tracing::debug!(session = key, "closing the remote control dialog: its Start was closed"),
                None => tracing::debug!(session = key, "ending the remote control"),
            }
            remote.session.destroy();
        }
    }

    /// Sends Skarn `input` of session `key`. Input of a session Skarn knows nothing of (it
    /// ended, or was never allowed) goes nowhere, and so does a number that is none.
    fn remote_notify(&self, key: &str, input: &RemoteInput) {
        use skarn_remote_session_v1::{Axis, State, Target};
        let Some(Remote { session, .. }) = self.remotes.get(key) else {
            tracing::trace!(session = key, "input of a session without remote control");
            return;
        };
        let state = |pressed: bool| if pressed { State::Pressed } else { State::Released };
        // The target of a position as the request names it; none for a name too long to send
        // beside a slot and a position.
        let target = |target: &SourceRef| {
            let (kind, name) = match target {
                SourceRef::Output { name } => (Target::Output, name.as_str()),
                SourceRef::Toplevel { identifier } => (Target::Toplevel, identifier.as_str()),
                SourceRef::AllOutputs => (Target::AllOutputs, ""),
            };
            (request_size(4, &[Some(name)]) <= MAX_REQUEST).then(|| (kind, name.to_owned()))
        };
        // None for input that cannot be said in a request; nothing of it is sent then.
        let send = || {
            match input {
                RemoteInput::PointerMotion { dx, dy } => session.pointer_motion(fixed(*dx)?, fixed(*dy)?),
                RemoteInput::PointerMotionAbsolute { target: at, x, y } => {
                    let (x, y) = (fixed(*x)?, fixed(*y)?);
                    let (kind, name) = target(at)?;
                    session.pointer_motion_absolute(kind, name, x, y);
                }
                RemoteInput::PointerButton { button, pressed } => session.pointer_button(*button, state(*pressed)),
                RemoteInput::PointerAxis { dx, dy, finish } => {
                    session.pointer_axis(fixed(*dx)?, fixed(*dy)?, u32::from(*finish));
                }
                RemoteInput::PointerAxisDiscrete { horizontal, steps } => {
                    let axis = if *horizontal { Axis::Horizontal } else { Axis::Vertical };
                    session.pointer_axis_discrete(axis, *steps);
                }
                RemoteInput::KeyboardKeycode { keycode, pressed } => {
                    session.keyboard_keycode(*keycode, state(*pressed));
                }
                RemoteInput::KeyboardKeysym { keysym, pressed } => session.keyboard_keysym(*keysym, state(*pressed)),
                RemoteInput::TouchDown { target: at, slot, x, y } => {
                    let (x, y) = (fixed(*x)?, fixed(*y)?);
                    let (kind, name) = target(at)?;
                    session.touch_down(kind, name, *slot, x, y);
                }
                RemoteInput::TouchMotion { target: at, slot, x, y } => {
                    let (x, y) = (fixed(*x)?, fixed(*y)?);
                    let (kind, name) = target(at)?;
                    session.touch_motion(kind, name, *slot, x, y);
                }
                RemoteInput::TouchUp { slot } => session.touch_up(*slot),
            }
            Some(())
        };
        if send().is_none() {
            tracing::debug!(session = key, "leaving out input Skarn could not read: {input:?}");
        }
    }

    /// Asks Skarn for a libei connection to session `key` and keeps `reply` for its answer, or
    /// hands `reply` back for a session without remote control.
    fn remote_connect_eis(
        &mut self,
        key: &str,
        reply: oneshot::Sender<Option<OwnedFd>>,
    ) -> Result<(), oneshot::Sender<Option<OwnedFd>>> {
        let Some(remote) = self.remotes.get_mut(key) else {
            tracing::debug!(session = key, "a libei connection to a session without remote control");
            return Err(reply);
        };
        remote.session.connect_eis();
        remote.eis.push_back(reply);
        Ok(())
    }

    /// Tells Skarn how notification `serial` went: `sent`, or `failed` with `reason` cut to
    /// [`MAX_REASON`] bytes, so that the request always fits a message.
    fn notify_result(&self, serial: u32, result: Result<(), String>) {
        let Some(notifier) = &self.notifier else {
            tracing::debug!(serial, "no skarn_notifier_v1 to answer");
            return;
        };
        match result {
            Ok(()) => notifier.sent(serial),
            Err(mut reason) => {
                if reason.len() > MAX_REASON {
                    let mut end = MAX_REASON;
                    while !reason.is_char_boundary(end) {
                        end -= 1;
                    }
                    reason.truncate(end);
                }
                notifier.failed(serial, reason);
            }
        }
    }

    /// Whether Skarn shows the portal its manager: only to the portal it spawned, and to
    /// ordinary clients with `SKARN_ALLOW_UNPRIVILEGED_PORTAL=1`.
    pub fn is_bound(&self) -> bool {
        self.manager.is_some()
    }

    /// What Skarn said it implements; all off without the manager.
    pub fn capability(&self) -> Capability {
        self.capabilities.unwrap_or(Capability::empty())
    }

    /// Whether Skarn has sent the `capabilities` event yet.
    pub fn has_capabilities(&self) -> bool {
        self.capabilities.is_some()
    }

    /// How many export batches Skarn completed so far.
    pub fn batches(&self) -> u64 {
        self.batches
    }

    /// Sets the flags the manager's capabilities decide.
    pub fn apply_capabilities(&self, capabilities: &mut Capabilities) {
        let flags = self.capability();
        capabilities.picker = flags.contains(Capability::Picker);
        capabilities.all_outputs_source = flags.contains(Capability::AllOutputsSource);
        capabilities.shortcuts = flags.contains(Capability::Shortcuts);
        capabilities.dialog_clients = flags.contains(Capability::DialogClients);
        capabilities.cursor_sessions = flags.contains(Capability::CursorSessions);
        capabilities.screenshots = self.screenshots.is_some();
        capabilities.remote_desktop = self.remote.is_some();
    }

    /// Tells Skarn that the portal serves (`ready`), once: at once when Skarn has sent its first
    /// export batch, else after it. Without the manager there is nobody to tell.
    pub fn ready(&mut self) {
        let Some(manager) = &self.manager else {
            tracing::debug!("no skarn_portal_manager_v1: nobody to tell that the portal is ready");
            return;
        };
        match self.ready {
            Ready::Sent => tracing::debug!("Skarn knows already that the portal is ready"),
            Ready::NotAsked | Ready::AfterBatch if self.batches == 0 => {
                tracing::warn!("ready before Skarn sent the environment: telling Skarn once it has");
                self.ready = Ready::AfterBatch;
            }
            Ready::NotAsked | Ready::AfterBatch => {
                manager.ready();
                self.ready = Ready::Sent;
                tracing::info!("told Skarn that the portal is ready");
            }
        }
    }

    /// Asks Skarn for the size of the window `identifier`, or hands `reply` back when it cannot
    /// be asked.
    fn query_toplevel(&mut self, identifier: &str, reply: ToplevelSizeReply) -> Result<(), ToplevelSizeReply> {
        let Some(manager) = &self.manager else {
            return Err(reply);
        };
        if !request_fits(&[identifier]) {
            return Err(reply);
        }
        manager.query_toplevel(identifier.to_owned());
        self.queries.push_back((identifier.to_owned(), reply));
        Ok(())
    }

    /// A capture source of every output as laid out (`create_all_outputs_source`), made on `qh`;
    /// `None` without the manager, or when Skarn's all-outputs sources are inert (no
    /// `all_outputs_source` capability).
    pub(crate) fn create_all_outputs_source(&self, qh: &QueueHandle<MediaState>) -> Option<ExtImageCaptureSourceV1> {
        let manager = self.manager.as_ref()?;
        if !self.capability().contains(Capability::AllOutputsSource) {
            tracing::debug!("Skarn's all-outputs sources are inert (no all_outputs_source capability)");
            return None;
        }
        Some(manager.create_all_outputs_source(qh, ()))
    }

    /// Shows picker `id` as `req` describes it, for a screenshot when `screenshot`, and keeps
    /// `reply` for its answer, or hands `reply` back when no picker can be shown: without the
    /// manager that makes it, or when nothing may be chosen. Requests Skarn could not take
    /// ([`request_fits`]), which would end the connection, are left out; a screenshot picker gets
    /// none of those it ignores.
    fn show_picker(
        &mut self,
        id: OpId,
        req: &PickRequest,
        screenshot: bool,
        qh: &QueueHandle<MediaState>,
        reply: oneshot::Sender<PickOutcome>,
    ) -> Result<(), oneshot::Sender<PickOutcome>> {
        // Skarn raises invalid_source_types for a picker without any.
        let types = SourceType::from_bits_truncate(req.types.bits());
        if types.is_empty() {
            tracing::warn!("a picker without anything to choose from");
            return Err(reply);
        }
        let (made, missing) = if screenshot {
            let make = |screenshots: &SkarnScreenshotManagerV1| screenshots.create_screenshot_picker(qh, id);
            (self.screenshots.as_ref().map(make), "skarn_screenshot_manager_v1")
        } else {
            let make = |manager: &SkarnPortalManagerV1| manager.create_screencast_picker(qh, id);
            (self.manager.as_ref().map(make), "skarn_portal_manager_v1")
        };
        let Some(picker) = made else {
            tracing::debug!("no {missing}: no picker to show");
            return Err(reply);
        };
        let fits = |what: &str, strings: &[&str]| {
            let fits = request_fits(strings);
            if !fits {
                let bytes: usize = strings.iter().map(|string| string.len()).sum();
                tracing::warn!("leaving the {what} of {bytes} bytes out of the picker");
            }
            fits
        };
        if fits("app id and name", &[&req.app_id, &req.app_name]) {
            picker.set_app(req.app_id.clone(), req.app_name.clone());
        }
        if !req.parent_window.is_empty() && fits("parent window", &[&req.parent_window]) {
            picker.set_parent_window(req.parent_window.clone());
        }
        picker.set_source_types(types);
        // A screenshot picker ignores these two: one source, never remembered.
        if !screenshot {
            picker.set_multiple(req.multiple.into());
        }
        picker.set_cursor_visible(req.cursor_default_visible.into());
        if !screenshot {
            let persist = match req.persist_mode {
                PersistMode::None => skarn_screencast_picker_v1::PersistMode::None,
                PersistMode::Transient => skarn_screencast_picker_v1::PersistMode::Transient,
                PersistMode::Persistent => skarn_screencast_picker_v1::PersistMode::Persistent,
            };
            picker.set_persist(persist, req.remember_default.into());
        }
        for source in req.preselect.iter().take(MAX_PRESELECTS) {
            match source {
                SourceRef::Output { name } if fits("output name", &[name]) => picker.preselect_output(name.clone()),
                SourceRef::Toplevel { identifier } if fits("window identifier", &[identifier]) => {
                    picker.preselect_toplevel(identifier.clone())
                }
                SourceRef::AllOutputs => picker.preselect_all_outputs(),
                _ => {}
            }
        }
        picker.show();
        let purpose = if screenshot { "screenshot" } else { "screencast" };
        tracing::debug!(picker = id, app_id = req.app_id, "asking Skarn for a {purpose} picker");
        self.pickers.insert(
            id,
            Picker {
                picker,
                sources: Vec::new(),
                reply,
            },
        );
        Ok(())
    }

    /// Closes picker `id` without an answer: its request was closed.
    fn close_picker(&mut self, id: OpId) {
        if let Some(picker) = self.pickers.remove(&id) {
            tracing::debug!(picker = id, "closing the picker: its request was closed");
            picker.picker.destroy();
        }
    }

    /// Shows colour picker `id`, its card over `parent_window`, and keeps `reply` for its answer,
    /// or hands `reply` back without the screenshot manager. A parent window too long for the
    /// request is left out.
    fn show_color_picker(
        &mut self,
        id: OpId,
        parent_window: &str,
        qh: &QueueHandle<MediaState>,
        reply: oneshot::Sender<ColorPick>,
    ) -> Result<(), oneshot::Sender<ColorPick>> {
        let Some(screenshots) = &self.screenshots else {
            tracing::debug!("no skarn_screenshot_manager_v1: no colour picker to show");
            return Err(reply);
        };
        // The new id beside the string.
        let mut parent_window = parent_window;
        if request_size(1, &[Some(parent_window)]) > MAX_REQUEST {
            tracing::warn!(
                "leaving the parent window of {} bytes out of the colour picker",
                parent_window.len()
            );
            parent_window = "";
        }
        if let Some(old) = self.color_pickers.remove(&id) {
            tracing::warn!(picker = id, "asking for a colour picker under a number still in use");
            old.picker.destroy();
        }
        let picker = screenshots.create_color_picker(parent_window.to_owned(), qh, id);
        tracing::debug!(picker = id, parent_window, "asking Skarn for a colour picker");
        let reply = Some(reply);
        self.color_pickers.insert(id, ColorPicker { picker, reply });
        Ok(())
    }

    /// Closes colour picker `id`: without an answer while it is up (its request was closed), or
    /// giving Skarn back the seat it holds after a pick (the pixel was captured, or will not be).
    fn close_color_picker(&mut self, id: OpId) {
        if let Some(picker) = self.color_pickers.remove(&id) {
            match picker.reply {
                Some(_) => tracing::debug!(picker = id, "closing the colour picker: its request was closed"),
                None => tracing::debug!(picker = id, "letting the colour picker go: its pixel was captured"),
            }
            picker.picker.destroy();
        }
    }

    /// Shows shortcuts dialog `id` as `req` describes it and keeps `reply` for its answer, or
    /// hands `reply` back when no dialog can be shown: without the manager, or for an
    /// application id too long to send. What does not fit in a request is left out (the parent
    /// window, the application's name, a row's triggers) or cut (a row's description); a row
    /// that cannot be sent at all, or beyond the 128 Skarn takes, is not shown and gets no
    /// assignment.
    fn show_shortcuts_dialog(
        &mut self,
        id: OpId,
        req: &ShortcutsDialogRequest,
        qh: &QueueHandle<MediaState>,
        reply: oneshot::Sender<ShortcutsDialogOutcome>,
    ) -> Result<(), oneshot::Sender<ShortcutsDialogOutcome>> {
        let Some(manager) = &self.manager else {
            tracing::debug!("no skarn_portal_manager_v1: no shortcuts dialog to show");
            return Err(reply);
        };
        let create_size = |app_name: &str, parent_window: &str| {
            request_size(2, &[Some(&req.app_id), Some(app_name), Some(parent_window)])
        };
        let mut app_name = req.app_name.as_str();
        let mut parent_window = req.parent_window.as_str();
        if create_size(app_name, parent_window) > MAX_REQUEST {
            tracing::warn!(
                "leaving the parent window of {} bytes out of the shortcuts dialog",
                parent_window.len()
            );
            parent_window = "";
        }
        if create_size(app_name, parent_window) > MAX_REQUEST {
            tracing::warn!(
                "leaving the application name of {} bytes out of the shortcuts dialog",
                app_name.len()
            );
            app_name = "";
        }
        if create_size(app_name, parent_window) > MAX_REQUEST {
            tracing::warn!("an application id of {} bytes: no shortcuts dialog", req.app_id.len());
            return Err(reply);
        }
        let mode = match req.mode {
            DialogMode::Bind => Mode::Bind,
            DialogMode::Configure => Mode::Configure,
        };
        let dialog = manager.create_shortcuts_dialog(
            req.app_id.clone(),
            app_name.to_owned(),
            parent_window.to_owned(),
            mode,
            qh,
            id,
        );
        let mut rows = Vec::new();
        for row in &req.rows {
            if rows.len() == MAX_DIALOG_ROWS {
                tracing::warn!(
                    "{} shortcuts are more than a dialog shows; leaving the rest out",
                    req.rows.len()
                );
                break;
            }
            if rows.contains(&row.id) {
                continue;
            }
            let (mut preferred, mut current) = (row.preferred_trigger.as_deref(), row.current_trigger.as_deref());
            let size = |preferred, current| request_size(1, &[Some(&row.id), Some(""), preferred, current]);
            if size(preferred, current) > MAX_REQUEST {
                (preferred, current) = (None, None);
            }
            let fixed = size(preferred, current);
            if fixed > MAX_REQUEST {
                tracing::warn!(
                    "leaving a shortcut with an id of {} bytes out of the dialog",
                    row.id.len()
                );
                continue;
            }
            // Every byte of the description takes at most a byte on the wire, its NUL and
            // padding included in what the empty one took.
            let mut description = row.description.clone();
            let mut end = description.len().min(MAX_REQUEST - fixed);
            while !description.is_char_boundary(end) {
                end -= 1;
            }
            description.truncate(end);
            let flags = if row.new { RowFlags::New } else { RowFlags::empty() };
            dialog.add_shortcut(
                row.id.clone(),
                description,
                preferred.map(str::to_owned),
                current.map(str::to_owned),
                flags,
            );
            rows.push(row.id.clone());
        }
        dialog.show();
        tracing::debug!(
            dialog = id,
            app_id = req.app_id,
            "asking Skarn for a shortcuts dialog of {} rows",
            rows.len()
        );
        self.dialogs.insert(
            id,
            ShortcutsDialog {
                dialog,
                rows,
                assignments: Vec::new(),
                reply,
            },
        );
        Ok(())
    }

    /// Closes shortcuts dialog `id` without an answer: its request or session was closed.
    fn close_shortcuts_dialog(&mut self, id: OpId) {
        if let Some(dialog) = self.dialogs.remove(&id) {
            tracing::debug!(dialog = id, "closing the shortcuts dialog: nobody waits for it");
            dialog.dialog.destroy();
        }
    }

    /// Asks Skarn to grab `trigger` for `key` and keeps `reply` for Skarn's first answer, or
    /// hands `reply` back with the reason there is no grab: without the manager, or when the
    /// request would not fit in a message. A grab `key` still had is released first.
    fn register_shortcut(
        &mut self,
        key: ShortcutKey,
        trigger: &str,
        qh: &QueueHandle<MediaState>,
        reply: oneshot::Sender<Registration>,
    ) -> Result<(), (oneshot::Sender<Registration>, RejectReason)> {
        let Some(manager) = &self.manager else {
            tracing::debug!("no skarn_portal_manager_v1: no shortcut grabs");
            return Err((reply, RejectReason::Unavailable));
        };
        let size = request_size(1, &[Some(&key.app_id), Some(&key.shortcut_id), Some(trigger)]);
        if size > MAX_REQUEST {
            tracing::warn!(
                app_id = &*key.app_id,
                "a shortcut grab of {size} bytes is more than a request holds"
            );
            return Err((reply, RejectReason::Invalid));
        }
        if let Some(old) = self.grabs.remove(&key) {
            tracing::warn!(
                app_id = &*key.app_id,
                id = &*key.shortcut_id,
                "grabbing a shortcut still grabbed"
            );
            old.grab.destroy();
        }
        let grab = manager.register_shortcut(
            key.app_id.to_string(),
            key.shortcut_id.to_string(),
            trigger.to_owned(),
            qh,
            key.clone(),
        );
        tracing::debug!(
            app_id = &*key.app_id,
            id = &*key.shortcut_id,
            trigger,
            "asking Skarn for a grab"
        );
        self.grabs.insert(
            key,
            Grab {
                grab,
                reply: Some(reply),
            },
        );
        Ok(())
    }

    /// Releases the grab of `key`, which then gets no answer.
    fn unregister_shortcut(&mut self, key: &ShortcutKey) {
        if let Some(grab) = self.grabs.remove(key) {
            tracing::debug!(app_id = &*key.app_id, id = &*key.shortcut_id, "releasing the grab");
            grab.grab.destroy();
        }
    }

    /// Hands Skarn `socket` as dialog client `id`, parented to `parent_window` (with `modal`,
    /// the parent's keyboard focus goes to the dialog), and keeps `reply` for the parent Skarn
    /// finds, or hands `reply` back without the manager, closing the socket. A parent window too
    /// long for the request is left out: the dialog is then unparented.
    fn create_dialog_client(
        &mut self,
        id: OpId,
        socket: OwnedFd,
        parent_window: &str,
        modal: bool,
        qh: &QueueHandle<MediaState>,
        reply: oneshot::Sender<DialogParent>,
    ) -> Result<(), oneshot::Sender<DialogParent>> {
        let Some(manager) = &self.manager else {
            tracing::debug!("no skarn_portal_manager_v1: nobody to hand a dialog client to");
            return Err(reply);
        };
        // The new id and the flags; the fd travels beside the message, not in it.
        let mut parent_window = parent_window;
        if request_size(2, &[Some(parent_window)]) > MAX_REQUEST {
            tracing::warn!(
                "leaving the parent window of {} bytes out of the dialog client",
                parent_window.len()
            );
            parent_window = "";
        }
        if let Some(old) = self.dialog_clients.remove(&id) {
            tracing::warn!(dialog = id, "handing Skarn a dialog client under a number still in use");
            old.dialog.destroy();
        }
        let flags = if modal {
            DialogFlags::Modal
        } else {
            DialogFlags::empty()
        };
        // The connection sends a duplicate of the socket with the request and closes that once
        // it is sent; this one closes here, so that Skarn's end lives in Skarn alone.
        let dialog = manager.create_dialog_client(socket.as_fd(), parent_window.to_owned(), flags, qh, id);
        drop(socket);
        tracing::debug!(dialog = id, modal, parent_window, "handing Skarn a dialog client");
        self.dialog_clients.insert(
            id,
            DialogClient {
                dialog,
                reply: Some(reply),
            },
        );
        Ok(())
    }

    /// Releases dialog client `id`: its process exited. Destroying the object ends the parent
    /// relationship; Skarn drops the client itself once the process's connection closes.
    fn release_dialog_client(&mut self, id: OpId) {
        if let Some(client) = self.dialog_clients.remove(&id) {
            tracing::debug!(dialog = id, "releasing the dialog client");
            client.dialog.destroy();
        }
    }
}

impl MediaState {
    /// Sets what `SKARN_PORTAL_AUTOPICK` shares instead of asking ([`AutoPick`]); `None` asks.
    pub fn set_autopick(&mut self, autopick: Option<AutoPick>) {
        self.portal.autopick = autopick;
    }

    /// Asks the user what to share as `req` describes it (`MediaCommand::Pick`), and answers
    /// `reply` with how the picker ended: unavailable at once when there is no picker to show.
    /// With `SKARN_PORTAL_AUTOPICK` set, the output it names is shared without asking, when
    /// monitors may be shared and the output exists.
    pub fn pick(&mut self, id: OpId, req: PickRequest, reply: oneshot::Sender<PickOutcome>) {
        if let Some(outcome) = self.autopicked(&req) {
            let _ = reply.send(outcome);
            return;
        }
        let qh = self.capture().queue_handle().clone();
        if let Err(reply) = self.portal.show_picker(id, &req, false, &qh, reply) {
            // The D-Bus side may have given up waiting.
            let _ = reply.send(PickOutcome::Unavailable);
        }
    }

    /// Closes picker `id` without an answer (`MediaCommand::CancelPick`), for a screencast or a
    /// screenshot.
    pub fn cancel_pick(&mut self, id: OpId) {
        self.portal.close_picker(id);
    }

    /// Asks the user what a screenshot shows as `req` describes it
    /// (`MediaCommand::PickScreenshot`), and answers `reply` with how the picker ended:
    /// unavailable at once when there is no picker to show. `SKARN_PORTAL_AUTOPICK` never
    /// answers for a screenshot.
    pub fn pick_screenshot(&mut self, id: OpId, req: PickRequest, reply: oneshot::Sender<PickOutcome>) {
        let qh = self.capture().queue_handle().clone();
        if let Err(reply) = self.portal.show_picker(id, &req, true, &qh, reply) {
            // The D-Bus side may have given up waiting.
            let _ = reply.send(PickOutcome::Unavailable);
        }
    }

    /// Asks the user for a pixel with Skarn's colour picker (`MediaCommand::PickColor`), and
    /// answers `reply` with how it ended: unavailable at once when there is none to show.
    pub fn pick_color(&mut self, id: OpId, parent_window: &str, reply: oneshot::Sender<ColorPick>) {
        let qh = self.capture().queue_handle().clone();
        if let Err(reply) = self.portal.show_color_picker(id, parent_window, &qh, reply) {
            // The D-Bus side may have given up waiting.
            let _ = reply.send(ColorPick::Unavailable);
        }
    }

    /// Closes colour picker `id`, answered or not (`MediaCommand::CancelPickColor`).
    pub fn cancel_pick_color(&mut self, id: OpId) {
        self.portal.close_color_picker(id);
    }

    /// What `SKARN_PORTAL_AUTOPICK` chooses for `req`, as the user would with the picker's
    /// switches left as they start.
    fn autopicked(&self, req: &PickRequest) -> Option<PickOutcome> {
        let autopick = self.portal.autopick.as_ref()?;
        if !req.types.contains(PickerTypes::MONITOR) {
            tracing::warn!("{AUTOPICK_ENV}: the application does not share monitors; asking with the picker");
            return None;
        }
        let Some(name) = autopick.output(&self.model) else {
            tracing::warn!("{AUTOPICK_ENV}: there is no {autopick}; asking with the picker");
            return None;
        };
        tracing::warn!(
            app_id = req.app_id,
            "{AUTOPICK_ENV}: sharing output {name} without asking (a development switch)"
        );
        Some(PickOutcome::Selected {
            sources: vec![(SourceRef::Output { name }, None)],
            cursor_visible: req.cursor_default_visible,
            remember: req.remember_default && req.persist_mode != PersistMode::None,
        })
    }

    /// Asks Skarn for the current logical size of the window `identifier` (`query_toplevel`),
    /// which the size property of a window stream restored without the picker needs. `reply`
    /// runs when Skarn answers, or at once with `None` without the manager or for an identifier
    /// Skarn would refuse.
    pub fn query_toplevel(&mut self, identifier: &str, reply: ToplevelSizeReply) {
        if let Err(reply) = self.portal.query_toplevel(identifier, reply) {
            reply(self, None);
        }
    }

    /// Shows the shortcuts dialog `req` describes (`MediaCommand::ShortcutsDialog`) and answers
    /// `reply` with how it ended: unavailable at once when there is no dialog to show.
    pub fn shortcuts_dialog(
        &mut self,
        id: OpId,
        req: ShortcutsDialogRequest,
        reply: oneshot::Sender<ShortcutsDialogOutcome>,
    ) {
        let qh = self.capture().queue_handle().clone();
        if let Err(reply) = self.portal.show_shortcuts_dialog(id, &req, &qh, reply) {
            // The D-Bus side may have given up waiting.
            let _ = reply.send(ShortcutsDialogOutcome::Unavailable);
        }
    }

    /// Closes shortcuts dialog `id` without an answer (`MediaCommand::CancelShortcutsDialog`).
    pub fn cancel_shortcuts_dialog(&mut self, id: OpId) {
        self.portal.close_shortcuts_dialog(id);
    }

    /// Asks Skarn to grab `trigger` for `key` (`MediaCommand::RegisterShortcut`) and answers
    /// `reply` with Skarn's first answer: rejected at once when there can be no grab.
    pub fn register_shortcut(&mut self, key: ShortcutKey, trigger: String, reply: oneshot::Sender<Registration>) {
        let qh = self.capture().queue_handle().clone();
        if let Err((reply, reason)) = self.portal.register_shortcut(key, &trigger, &qh, reply) {
            // The D-Bus side may have given up waiting.
            let _ = reply.send(Registration::Rejected(reason));
        }
    }

    /// Releases the grab of `key` (`MediaCommand::UnregisterShortcut`).
    pub fn unregister_shortcut(&mut self, key: &ShortcutKey) {
        self.portal.unregister_shortcut(key);
    }

    /// Hands Skarn a dialog process's socket (`MediaCommand::CreateDialogClient`) and answers
    /// `reply` with the parent Skarn found: none at once when there is nobody to hand it to.
    pub fn create_dialog_client(
        &mut self,
        id: OpId,
        socket: OwnedFd,
        parent_window: &str,
        modal: bool,
        reply: oneshot::Sender<DialogParent>,
    ) {
        let qh = self.capture().queue_handle().clone();
        if let Err(reply) = self
            .portal
            .create_dialog_client(id, socket, parent_window, modal, &qh, reply)
        {
            // The D-Bus side may have given up waiting.
            let _ = reply.send(DialogParent::default());
        }
    }

    /// Releases dialog client `id` (`MediaCommand::ReleaseDialogClient`).
    pub fn release_dialog_client(&mut self, id: OpId) {
        self.portal.release_dialog_client(id);
    }

    /// Tells Skarn how notification `serial` went (`MediaCommand::NotifyResult`).
    pub fn notify_result(&mut self, serial: u32, result: Result<(), String>) {
        self.portal.notify_result(serial, result);
    }

    /// Has Skarn ask the user whether the application of `session` may control the seat
    /// (`MediaCommand::RemoteStart`), and answers `reply` with what they said: unavailable at
    /// once when nobody can be asked.
    pub fn remote_start(&mut self, session: SessionKey, req: RemoteRequest, reply: oneshot::Sender<RemoteAnswer>) {
        let qh = self.capture().queue_handle().clone();
        if let Err(reply) = self.portal.start_remote(session, &req, &qh, reply) {
            // The D-Bus side may have given up waiting.
            let _ = reply.send(RemoteAnswer::Unavailable);
        }
    }

    /// Ends the remote control of `session`, asked for or allowed (`MediaCommand::RemoteStop`).
    pub fn remote_stop(&mut self, session: &str) {
        self.portal.stop_remote(session);
    }

    /// Sends Skarn one input event of `session` (`MediaCommand::RemoteNotify`).
    pub fn remote_notify(&mut self, session: &str, input: &RemoteInput) {
        self.portal.remote_notify(session, input);
    }

    /// Asks Skarn for a libei connection to `session` (`MediaCommand::RemoteConnectEis`), and
    /// answers `reply` with its socket: with none at once for a session without remote control.
    pub fn remote_connect_eis(&mut self, session: &str, reply: oneshot::Sender<Option<OwnedFd>>) {
        if let Err(reply) = self.portal.remote_connect_eis(session, reply) {
            // The D-Bus side may have given up waiting.
            let _ = reply.send(None);
        }
    }
}

// Its presence is the capability: it has no events.
wayland_client::delegate_noop!(MediaState: SkarnRemoteDesktopManagerV1);

/// The user data is the D-Bus session the remote control belongs to.
impl Dispatch<SkarnRemoteSessionV1, SessionKey> for MediaState {
    fn event(
        state: &mut MediaState,
        session: &SkarnRemoteSessionV1,
        event: skarn_remote_session_v1::Event,
        key: &SessionKey,
        _conn: &Connection,
        _qh: &QueueHandle<MediaState>,
    ) {
        use skarn_remote_session_v1::{DenyReason, Event};
        let remotes = &mut state.portal.remotes;
        // A session stopped meanwhile, or replaced by a newer one of the same name, has nobody
        // to tell; a socket that came for it closes as it is dropped.
        let Some(remote) = remotes.get_mut(key).filter(|remote| remote.session == *session) else {
            return;
        };
        match event {
            Event::Granted { devices } => {
                let Some(reply) = remote.reply.take() else {
                    return;
                };
                let devices = match devices {
                    WEnum::Value(devices) => devices.bits(),
                    WEnum::Unknown(bits) => bits,
                };
                let devices = DeviceTypes::from_bits_truncate(devices);
                tracing::info!(session = %key, ?devices, "the user allowed remote control");
                if reply.send(RemoteAnswer::Granted(devices)).is_err() {
                    tracing::debug!(session = %key, "nobody waits for the answer: ending the remote control");
                    remotes.remove(key);
                    session.destroy();
                }
            }
            Event::Denied { reason } => {
                let answer = match reason {
                    WEnum::Value(DenyReason::Dismissed) => RemoteAnswer::Denied,
                    WEnum::Value(DenyReason::Unavailable) => RemoteAnswer::Unavailable,
                    // An unknown value counts as the enum's first, as the protocol has it.
                    reason => {
                        tracing::warn!(session = %key, "Skarn denied remote control for an unknown reason: {reason:?}");
                        RemoteAnswer::Denied
                    }
                };
                tracing::info!(session = %key, "no remote control: {answer:?}");
                let Some(Remote { reply, eis, .. }) = remotes.remove(key) else {
                    return;
                };
                // The object is inert after its answer.
                session.destroy();
                for waiting in eis {
                    let _ = waiting.send(None);
                }
                // The D-Bus side may have given up waiting.
                if let Some(reply) = reply {
                    let _ = reply.send(answer);
                }
            }
            Event::Closed => {
                let Some(Remote { reply, eis, .. }) = remotes.remove(key) else {
                    return;
                };
                // The object is inert from here on.
                session.destroy();
                for waiting in eis {
                    let _ = waiting.send(None);
                }
                match reply {
                    // Skarn closes only what it allowed; should it not, the Start hears that
                    // there is no remote control.
                    Some(reply) => {
                        let _ = reply.send(RemoteAnswer::Unavailable);
                    }
                    None => {
                        tracing::info!(session = %key, "Skarn ended the remote control");
                        // The D-Bus side may have ended first.
                        let _ = state.events.send(MediaEvent::RemoteClosed { session: key.clone() });
                    }
                }
            }
            Event::Eis { fd } => match remote.eis.pop_front() {
                // The D-Bus side may have given up waiting: the socket closes as it is dropped,
                // which ends the connection in Skarn too.
                Some(reply) => {
                    let _ = reply.send(Some(fd));
                }
                None => tracing::warn!(session = %key, "Skarn sent a libei connection nobody asked for"),
            },
            Event::EisUnavailable => match remote.eis.pop_front() {
                Some(reply) => {
                    tracing::debug!(session = %key, "Skarn has no libei connection for the session");
                    let _ = reply.send(None);
                }
                None => tracing::warn!(session = %key, "Skarn refused a libei connection nobody asked for"),
            },
            _ => {}
        }
    }
}

/// Skarn's notifications go to the D-Bus side, which answers each.
impl Dispatch<SkarnNotifierV1, ()> for MediaState {
    fn event(
        state: &mut MediaState,
        _notifier: &SkarnNotifierV1,
        event: skarn_notifier_v1::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<MediaState>,
    ) {
        let skarn_notifier_v1::Event::Notify {
            serial,
            app_name,
            app_icon,
            summary,
            body,
            image,
            file,
            actions,
            urgency,
            timeout,
        } = event
        else {
            return;
        };
        // Unknown bits of `actions` are ignored, as the protocol says; an unknown urgency is
        // the default one.
        let actions = match actions {
            WEnum::Value(actions) => NotifyActions::from_bits_truncate(actions.bits()),
            WEnum::Unknown(raw) => NotifyActions::from_bits_truncate(raw),
        };
        let urgency = match urgency {
            WEnum::Value(skarn_notifier_v1::Urgency::Low) => NotifyUrgency::Low,
            WEnum::Value(skarn_notifier_v1::Urgency::Critical) => NotifyUrgency::Critical,
            _ => NotifyUrgency::Normal,
        };
        tracing::debug!(serial, summary, "Skarn asks for a notification");
        let notification = NotifyRequest {
            app_name,
            app_icon,
            summary,
            body,
            image,
            file,
            actions,
            urgency,
            timeout,
        };
        if state.events.send(MediaEvent::Notify { serial, notification }).is_err() {
            // Nobody will show it: Skarn still hears of it once.
            state
                .portal
                .notify_result(serial, Err("the portal is shutting down".into()));
        }
    }
}

impl Dispatch<SkarnPortalManagerV1, ()> for MediaState {
    fn event(
        state: &mut MediaState,
        _manager: &SkarnPortalManagerV1,
        event: skarn_portal_manager_v1::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<MediaState>,
    ) {
        use skarn_portal_manager_v1::Event;
        let portal = &mut state.portal;
        match event {
            Event::Capabilities { flags } => {
                // Bits this portal does not know are features it does not use.
                let flags = match flags {
                    WEnum::Value(flags) => flags,
                    WEnum::Unknown(raw) => Capability::from_bits_truncate(raw),
                };
                if portal.capabilities.replace(flags).is_some() {
                    tracing::warn!("Skarn sent its capabilities twice; using the latest");
                }
                tracing::info!("Skarn's portal capabilities: {flags:?}");
            }
            Event::OutputIdentity {
                name,
                make,
                model,
                serial,
            } => {
                tracing::debug!(output = name, make, model, serial, "output identity");
                state.model.set_identity(name, OutputIdentity { make, model, serial });
            }
            Event::ExportEnvironment { name, value } => portal.batch.push((name, value)),
            Event::ExportEnvironmentDone => {
                let batch = std::mem::take(&mut portal.batch);
                portal.batches += 1;
                let names: Vec<&str> = batch.iter().map(|(name, _)| name.as_str()).collect();
                tracing::debug!("environment batch {}: {}", portal.batches, names.join(" "));
                // The D-Bus side may have ended first.
                let _ = state.events.send(MediaEvent::Environment(batch));
                if portal.ready == Ready::AfterBatch {
                    portal.ready();
                }
            }
            Event::ToplevelInfo {
                identifier,
                width,
                height,
            } => {
                let Some((asked, reply)) = portal.queries.pop_front() else {
                    tracing::warn!("Skarn answered a window query nobody asked ({identifier:?})");
                    return;
                };
                if asked != identifier {
                    tracing::warn!("Skarn answered the query for {asked:?} with {identifier:?}");
                }
                let size = (width > 0 && height > 0).then_some((width, height));
                reply(state, size);
            }
            _ => {}
        }
    }
}

/// The user data is the D-Bus side's number of the picker.
impl Dispatch<SkarnScreencastPickerV1, OpId> for MediaState {
    fn event(
        state: &mut MediaState,
        picker: &SkarnScreencastPickerV1,
        event: skarn_screencast_picker_v1::Event,
        id: &OpId,
        _conn: &Connection,
        _qh: &QueueHandle<MediaState>,
    ) {
        use skarn_screencast_picker_v1::Event;
        let pickers = &mut state.portal.pickers;
        // A picker closed meanwhile has nobody to answer.
        let Some(pending) = pickers.get_mut(id) else {
            return;
        };
        let outcome = match event {
            Event::SelectedOutput { name } => {
                pending.sources.push((SourceRef::Output { name }, None));
                return;
            }
            Event::SelectedToplevel {
                identifier,
                width,
                height,
            } => {
                let size = (width > 0 && height > 0).then_some((width, height));
                pending.sources.push((SourceRef::Toplevel { identifier }, size));
                return;
            }
            Event::SelectedAllOutputs => {
                pending.sources.push((SourceRef::AllOutputs, None));
                return;
            }
            Event::Done {
                cursor_visible,
                remember,
            } => {
                let sources = std::mem::take(&mut pending.sources);
                if sources.is_empty() {
                    tracing::warn!(picker = id, "Skarn's picker was done without a source");
                    PickOutcome::Unavailable
                } else {
                    tracing::info!(picker = id, "the user chose {sources:?}");
                    PickOutcome::Selected {
                        sources,
                        cursor_visible: cursor_visible != 0,
                        remember: remember != 0,
                    }
                }
            }
            Event::Cancelled { reason } => {
                let outcome = match reason {
                    WEnum::Value(CancelReason::Dismissed) => PickOutcome::Cancelled {
                        reason: PickerCancel::Dismissed,
                    },
                    WEnum::Value(CancelReason::ParentClosed) => PickOutcome::Cancelled {
                        reason: PickerCancel::ParentClosed,
                    },
                    WEnum::Value(CancelReason::Unavailable) => PickOutcome::Unavailable,
                    // An unknown value counts as the enum's first, as the protocol has it.
                    reason => {
                        tracing::warn!(
                            picker = id,
                            "Skarn cancelled the picker for an unknown reason: {reason:?}"
                        );
                        PickOutcome::Cancelled {
                            reason: PickerCancel::Dismissed,
                        }
                    }
                };
                tracing::debug!(picker = id, "the picker ended without a choice: {outcome:?}");
                outcome
            }
            _ => return,
        };
        let Some(Picker { reply, .. }) = pickers.remove(id) else {
            return;
        };
        // The object is inert after its answer.
        picker.destroy();
        // The D-Bus side may have given up waiting.
        let _ = reply.send(outcome);
    }
}

// Its presence is the capability: it has no events.
wayland_client::delegate_noop!(MediaState: SkarnScreenshotManagerV1);

/// The user data is the D-Bus side's number of the colour picker.
impl Dispatch<SkarnColorPickerV1, OpId> for MediaState {
    fn event(
        state: &mut MediaState,
        picker: &SkarnColorPickerV1,
        event: skarn_color_picker_v1::Event,
        id: &OpId,
        _conn: &Connection,
        _qh: &QueueHandle<MediaState>,
    ) {
        use skarn_color_picker_v1::{CancelReason, Event};
        let pickers = &mut state.portal.color_pickers;
        // A picker closed meanwhile, or replaced by a newer one of the same number, has nobody
        // to answer; one that answered already has nothing more to say.
        let Some(pending) = pickers.get_mut(id).filter(|pending| pending.picker == *picker) else {
            return;
        };
        let outcome = match event {
            Event::Picked { output, x, y } => {
                tracing::info!(picker = id, output, x, y, "the user picked a pixel");
                // Skarn holds the seat until the picker goes: kept until the D-Bus side has
                // captured the pixel (`CancelPickColor`), unless nobody waits for it any more.
                let Some(reply) = pending.reply.take() else {
                    return;
                };
                if reply.send(ColorPick::Picked { output, x, y }).is_err() {
                    tracing::debug!(picker = id, "nobody waits for the pixel: letting the colour picker go");
                    pickers.remove(id);
                    picker.destroy();
                }
                return;
            }
            Event::Cancelled { reason } => {
                let outcome = match reason {
                    WEnum::Value(CancelReason::Dismissed) => ColorPick::Cancelled,
                    WEnum::Value(CancelReason::Unavailable) => ColorPick::Unavailable,
                    // An unknown value counts as the enum's first, as the protocol has it.
                    reason => {
                        tracing::warn!(
                            picker = id,
                            "Skarn cancelled the colour picker for an unknown reason: {reason:?}"
                        );
                        ColorPick::Cancelled
                    }
                };
                tracing::debug!(picker = id, "the colour picker ended without a pixel: {outcome:?}");
                outcome
            }
            _ => return,
        };
        let Some(ColorPicker { reply, .. }) = pickers.remove(id) else {
            return;
        };
        // The object is inert after its answer, and holds nothing after a cancellation.
        picker.destroy();
        // The D-Bus side may have given up waiting.
        if let Some(reply) = reply {
            let _ = reply.send(outcome);
        }
    }
}

/// Why Skarn refused a grab. An unknown reason counts as the enum's first, as the protocol has
/// it.
fn reject_reason(reason: WEnum<skarn_shortcut_v1::RejectReason>) -> RejectReason {
    use skarn_shortcut_v1::RejectReason as Reason;
    match reason {
        WEnum::Value(Reason::Invalid) => RejectReason::Invalid,
        WEnum::Value(Reason::Unsafe) => RejectReason::Unsafe,
        WEnum::Value(Reason::Reserved) => RejectReason::Reserved,
        WEnum::Value(Reason::Taken) => RejectReason::Taken,
        WEnum::Value(Reason::Unavailable) => RejectReason::Unavailable,
        reason => {
            tracing::warn!("Skarn refused a grab for an unknown reason: {reason:?}");
            RejectReason::Invalid
        }
    }
}

/// The user data is the shortcut the grab is for.
impl Dispatch<SkarnShortcutV1, ShortcutKey> for MediaState {
    fn event(
        state: &mut MediaState,
        grab: &SkarnShortcutV1,
        event: skarn_shortcut_v1::Event,
        key: &ShortcutKey,
        _conn: &Connection,
        _qh: &QueueHandle<MediaState>,
    ) {
        use skarn_shortcut_v1::Event;
        let grabs = &mut state.portal.grabs;
        // A grab released meanwhile, or replaced by a newer one of the same shortcut, has
        // nobody to tell.
        let Some(current) = grabs.get_mut(key).filter(|current| current.grab == *grab) else {
            return;
        };
        let (app_id, id) = (&*key.app_id, &*key.shortcut_id);
        let event = match event {
            Event::Registered {
                trigger,
                trigger_description,
            } => {
                let Some(reply) = current.reply.take() else {
                    tracing::warn!(app_id, id, "Skarn registered a grab twice");
                    return;
                };
                tracing::debug!(app_id, id, trigger, "Skarn grabbed the shortcut");
                // The D-Bus side may have given up waiting.
                let _ = reply.send(Registration::Registered {
                    trigger,
                    trigger_description,
                });
                return;
            }
            Event::Rejected { reason } => {
                let reason = reject_reason(reason);
                let Some(Grab { grab, reply }) = grabs.remove(key) else {
                    return;
                };
                // The object is inert once rejected.
                grab.destroy();
                match reply {
                    Some(reply) => {
                        tracing::debug!(app_id, id, "Skarn refused the grab: {reason:?}");
                        let _ = reply.send(Registration::Rejected(reason));
                        return;
                    }
                    None => {
                        tracing::debug!(app_id, id, "Skarn took the grab back: {reason:?}");
                        MediaEvent::ShortcutRejected {
                            key: key.clone(),
                            reason,
                        }
                    }
                }
            }
            Event::Activated {
                tv_sec_hi,
                tv_sec_lo,
                tv_nsec,
                activation_token,
            } => MediaEvent::ShortcutActivated {
                key: key.clone(),
                time_ms: millis(tv_sec_hi, tv_sec_lo, tv_nsec),
                activation_token,
            },
            Event::Deactivated {
                tv_sec_hi,
                tv_sec_lo,
                tv_nsec,
            } => MediaEvent::ShortcutDeactivated {
                key: key.clone(),
                time_ms: millis(tv_sec_hi, tv_sec_lo, tv_nsec),
            },
            _ => return,
        };
        // The D-Bus side may have ended first.
        let _ = state.events.send(event);
    }
}

/// The user data is the D-Bus side's number of the dialog.
impl Dispatch<SkarnShortcutsDialogV1, OpId> for MediaState {
    fn event(
        state: &mut MediaState,
        dialog: &SkarnShortcutsDialogV1,
        event: skarn_shortcuts_dialog_v1::Event,
        id: &OpId,
        _conn: &Connection,
        _qh: &QueueHandle<MediaState>,
    ) {
        use skarn_shortcuts_dialog_v1::{CancelReason, Event};
        let dialogs = &mut state.portal.dialogs;
        // A dialog closed meanwhile has nobody to answer.
        let Some(pending) = dialogs.get_mut(id) else {
            return;
        };
        let outcome = match event {
            Event::Assigned {
                shortcut_id,
                trigger,
                trigger_description,
            } => {
                if !pending.rows.contains(&shortcut_id) {
                    tracing::warn!(dialog = id, "Skarn assigned a shortcut the dialog did not show");
                } else if pending.assignments.iter().any(|known| known.id == shortcut_id) {
                    tracing::warn!(dialog = id, "Skarn assigned a shortcut twice");
                } else {
                    pending.assignments.push(Assignment {
                        id: shortcut_id,
                        trigger,
                        trigger_description,
                    });
                }
                return;
            }
            Event::Done => {
                let assignments = std::mem::take(&mut pending.assignments);
                tracing::info!(dialog = id, "the user confirmed {} shortcuts", assignments.len());
                ShortcutsDialogOutcome::Done(assignments)
            }
            Event::Cancelled { reason } => {
                let outcome = match reason {
                    WEnum::Value(CancelReason::Dismissed) => ShortcutsDialogOutcome::Cancelled,
                    WEnum::Value(CancelReason::Unavailable) => ShortcutsDialogOutcome::Unavailable,
                    // An unknown value counts as the enum's first, as the protocol has it.
                    reason => {
                        tracing::warn!(
                            dialog = id,
                            "Skarn cancelled the dialog for an unknown reason: {reason:?}"
                        );
                        ShortcutsDialogOutcome::Cancelled
                    }
                };
                tracing::debug!(dialog = id, "the shortcuts dialog ended without a choice: {outcome:?}");
                outcome
            }
            _ => return,
        };
        let Some(ShortcutsDialog { reply, .. }) = dialogs.remove(id) else {
            return;
        };
        // The object is inert after its answer.
        dialog.destroy();
        // The D-Bus side may have given up waiting.
        let _ = reply.send(outcome);
    }
}

/// The user data is the D-Bus side's number of the dialog client.
impl Dispatch<SkarnPortalDialogV1, OpId> for MediaState {
    fn event(
        state: &mut MediaState,
        dialog: &SkarnPortalDialogV1,
        event: skarn_portal_dialog_v1::Event,
        id: &OpId,
        _conn: &Connection,
        _qh: &QueueHandle<MediaState>,
    ) {
        use skarn_portal_dialog_v1::Event;
        // A dialog client released meanwhile has nobody to tell.
        let clients = &mut state.portal.dialog_clients;
        let Some(client) = clients.get_mut(id).filter(|client| client.dialog == *dialog) else {
            return;
        };
        match event {
            Event::Parent { found, app_id } => {
                let Some(reply) = client.reply.take() else {
                    tracing::warn!(dialog = id, "Skarn sent a dialog client's parent twice");
                    return;
                };
                tracing::debug!(dialog = id, found, app_id, "Skarn resolved the dialog's parent");
                // The D-Bus side may have given up waiting.
                let _ = reply.send(DialogParent {
                    found: found != 0,
                    app_id,
                });
            }
            Event::ParentClosed => {
                tracing::debug!(dialog = id, "the dialog's parent window went away");
                // The D-Bus side may have ended first.
                let _ = state.events.send(MediaEvent::DialogParentClosed { id: *id });
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn autopick_is_honoured_by_development_builds_only() {
        let dp1 = Some(AutoPick::Output("DP-1".into()));
        assert_eq!(AutoPick::parse(Some("DP-1"), true), dp1);
        assert_eq!(AutoPick::parse(Some(" first "), true), Some(AutoPick::First));
        assert_eq!(AutoPick::parse(Some(" "), true), None);
        assert_eq!(AutoPick::parse(None, true), None);
        // A release build ignores it.
        assert_eq!(AutoPick::parse(Some("DP-1"), false), None);
        assert_eq!(AutoPick::parse(Some("first"), false), None);
    }

    #[test]
    fn requests_are_measured_as_the_wire_carries_them() {
        // The NUL and the padding: 12 bytes and a NUL take 16.
        assert_eq!(request_len(&["wayland:2f1e"]), 8 + 4 + 16);
        assert_eq!(request_len(&["", "abc"]), 8 + 4 + 4 + 4 + 4);
        assert_eq!(request_len(&["x".repeat(MAX_STRING).as_str()]), 8 + 4 + MAX_STRING + 4);
        assert!(request_fits(&["x".repeat(MAX_STRING).as_str()]));
        assert!(!request_fits(&["x".repeat(MAX_STRING + 1).as_str()]));
        // Two strings that Skarn would each accept, but not both in one request.
        let half = "x".repeat(2000);
        assert!(request_fits(&[&half, &half]));
        let more = "x".repeat(2100);
        assert!(!request_fits(&[&more, &more]));
    }

    #[test]
    fn autopick_finds_its_output() {
        let mut model = Model::default();
        for (global, name) in [(4, "HDMI-A-1"), (2, "DP-1")] {
            model.add_output(global);
            model.output_pending(global).unwrap().name = name.into();
            model.output_done(global);
        }
        assert_eq!(AutoPick::First.output(&model).as_deref(), Some("HDMI-A-1"));
        assert_eq!(AutoPick::Output("DP-1".into()).output(&model).as_deref(), Some("DP-1"));
        assert_eq!(AutoPick::Output("DP-9".into()).output(&model), None);
        assert_eq!(AutoPick::First.output(&Model::default()), None);
    }

    #[test]
    fn numbers_are_cut_to_what_a_request_carries() {
        assert_eq!(fixed(1.5), Some(1.5));
        assert_eq!(fixed(-0.0), Some(-0.0));
        assert_eq!(fixed(1e12), Some(8_388_607.0));
        assert_eq!(fixed(f64::MIN), Some(-8_388_607.0));
        assert_eq!(fixed(f64::NAN), None);
        assert_eq!(fixed(f64::INFINITY), None);
        assert_eq!(fixed(f64::NEG_INFINITY), None);
        // What is left fits the 32 bits of a wl_fixed.
        assert!(8_388_607.0 * 256.0 <= f64::from(i32::MAX));
    }

    #[test]
    fn shortcut_times_are_milliseconds() {
        assert_eq!(millis(0, 12, 345_678_901), 12_345);
        // The seconds do not fit in 32 bits.
        assert_eq!(millis(1, 2, 999_999_999), ((1u64 << 32) + 2) * 1000 + 999);
        assert_eq!(millis(u32::MAX, u32::MAX, 0), u64::MAX, "saturates");
    }

    #[test]
    fn request_sizes_are_counted_as_the_wire_has_them() {
        // The header alone, then an object: 8 + 4.
        assert_eq!(request_size(0, &[]), 8);
        assert_eq!(request_size(1, &[]), 12);
        // "abc" and its NUL fill a word; "abcd" needs a second one; null is the length alone.
        assert_eq!(request_size(0, &[Some("abc")]), 8 + 4 + 4);
        assert_eq!(request_size(0, &[Some("abcd")]), 8 + 4 + 8);
        assert_eq!(request_size(0, &[Some("")]), 8 + 4 + 4);
        assert_eq!(request_size(0, &[None]), 8 + 4);
    }
}
