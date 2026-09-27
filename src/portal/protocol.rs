//! `skarn_portal_manager_v1`, `skarn_screenshot_manager_v1` and the objects they create: what
//! the portal asks of Skarn, and what Skarn tells it.
//!
//! # Who sees the managers
//!
//! Only the portal Skarn spawned ([`ClientRole::Portal`]). `SKARN_ALLOW_UNPRIVILEGED_PORTAL=1`
//! ([`super::allow_unprivileged_portal`]) shows it to regular clients as well, so the portal or
//! `portal-probe` can run from a terminal, and every such bind is logged as an error. Sandboxed
//! clients, dialog clients and XWayland never see it; binding it anyway (the name of a global is
//! the same for every client) is the usual `wl_registry` error. The screenshot manager, the
//! protocol's second global, and the notifier ([`super::notify`]), its third, are shown to
//! exactly the same clients.
//!
//! # A bind
//!
//! Every bind gets, in this order: `capabilities` ([`PortalState::capabilities`]), one
//! `output_identity` per output, and the whole session environment, built afresh for it, as one
//! export batch (`export_environment` ... `export_environment_done`). Afterwards the manager gets
//! the identity of every output that appears ([`PortalState::output_added`]) and each change of
//! the environment as a batch ([`Supervisor::set_env`](super::supervisor::Supervisor::set_env)).
//! The first `ready` of a manager releases the startup commands; a second one is the
//! `already_ready` error.
//!
//! # Screencast pickers
//!
//! A `skarn_screencast_picker_v1` collects its configuration ([`PickerSpec`]) until `show`, which
//! hands it to the compositor ([`PortalHandler::portal_show_picker`]): Skarn shows its picker
//! ([`crate::ui::picker`]) as a modal dialog, now or after the dialogs before it. The dialog's
//! answer comes back through [`answer_picker`], exactly once: the sources in the order the user
//! chose them (`selected_output`, `selected_toplevel`, `selected_all_outputs`) and `done`, or
//! `cancelled` with its reason. After that the object is inert. Destroying it earlier closes the
//! picker, or drops it from the queue, without an answer ([`PortalHandler::portal_picker_gone`]).
//!
//! # Global shortcuts
//!
//! `register_shortcut` creates a grab ([`super::shortcuts`]): Skarn answers `registered` with the
//! trigger in its own spelling and for people, and from then on the grab's chord is the
//! application's (the keyboard filter, [`crate::input`], sends `activated` and `deactivated`),
//! or `rejected` with why not ([`ShortcutGrabs::validate`]). A client holds at most
//! [`MAX_GRABS`] grabs; the ones after are `rejected(unavailable)`. A config reload can reject
//! a registered grab later. Destroying a grab lets go of its chord at once; a key holding it
//! down gets no `deactivated`, and its release still goes to no client.
//!
//! A `skarn_shortcuts_dialog_v1` collects its rows ([`ShortcutsSpec`]) until `show`, which hands
//! it to the compositor ([`PortalHandler::portal_show_shortcuts`]): Skarn shows its shortcuts
//! dialog ([`crate::ui::shortcuts`]) like the picker, now or after the dialogs before it. The
//! answer comes back through [`answer_shortcuts`], exactly once: `assigned` for every row in the
//! order the rows were added, with the trigger in Skarn's spelling and for people (both empty for
//! a row left unassigned), then `done`; or `cancelled` with its reason. The dialog registers
//! nothing: the portal registers the triggers it was given. The window a shortcuts dialog was
//! asked from only chooses its output, so there is no `parent_closed` for it: it stays up when
//! that window closes. Destroying the object earlier closes the dialog, or drops it from the
//! queue, without an answer ([`PortalHandler::portal_shortcuts_gone`]).
//!
//! # Dialog clients
//!
//! `create_dialog_client` adds the socket it hands in as a client of its own, with the role
//! [`ClientRole::PortalDialog`]: like a client of the display socket, except that it may list
//! windows but never capture or see this protocol. Skarn answers `parent` at once, with whether
//! `parent_window` named a live window and that window's application id, and from then on every
//! toplevel of the client is a transient child of that window ([`super::dialog`]): placed over
//! it, kept above it and, with the `modal` flag, taking the keyboard focus whenever the parent
//! would get it. When the parent closes for good, `parent_closed` goes out once. Destroying the
//! object ends the relationship ([`PortalHandler::portal_dialog_gone`]) but not the client.
//!
//! # Screenshots and colours
//!
//! `skarn_screenshot_manager_v1` exists because Skarn implements both (its presence is the
//! capability; it announces nothing). `create_screenshot_picker` makes a
//! `skarn_screencast_picker_v1` like `create_screencast_picker`, whose picker is for a screenshot
//! ([`PickerPurpose::Screenshot`]): it chooses one source and remembers nothing, so
//! `set_multiple` and `set_persist` are ignored and `done` says remember 0. The portal captures
//! the chosen source itself.
//!
//! `create_color_picker` shows Skarn's colour picker ([`crate::ui::color_picker`]) through
//! [`PortalHandler::portal_show_color_picker`], now or after the dialogs before it, its card over
//! the window `parent_window` names. The answer comes back through [`answer_color_picker`],
//! exactly once: `picked` with the output and the pixel of that output's captures under the
//! pointer, which the portal captures to read the colour, or `cancelled`. Destroying the object
//! earlier closes the picker, or drops it from the queue, without an answer
//! ([`PortalHandler::portal_color_picker_gone`]); destroying it after `picked` gives back the seat,
//! which the picker holds until then so that the portal's capture shows what the user picked
//! from ([`crate::ui::color_picker::HOLD`]).
//!
//! # Other requests
//!
//! `create_all_outputs_source` makes a capture source of the all-outputs source, which the capture
//! subsystem captures like any other ([`crate::capture::views`]). `query_toplevel` is answered
//! from the toplevel list.
//!
//! # Errors
//!
//! Only malformed requests are protocol errors, which end the portal's connection (the
//! supervisor restarts it): a string argument longer than [`MAX_STRING`] bytes (`invalid_string`
//! of the request's interface, the screenshot manager's for `create_color_picker`), a second
//! `ready`, a `create_dialog_client` fd that is not a connected unix stream socket, a request
//! after a picker's or shortcuts dialog's `show`, source types without a known bit, a shortcuts
//! row id used twice and more than [`MAX_ROWS`] rows.
//! Unknown bits of a bitfield argument are ignored, and an unknown `mode` or `persist_mode` counts
//! as the enum's value 0 (logged); neither is an error. Anything that depends on the
//! compositor's state is answered with an event.
//!
//! wayland-server hands strings over as UTF-8 (converted lossily), so only their length is
//! checked. It also reads each request into a buffer of 4096 bytes, and a request that does not
//! fit ends the connection before it is dispatched, so a string of more than about 4080 bytes
//! never arrives; one between [`MAX_STRING`] and that is refused with `invalid_string`. The
//! portal reads events into as many bytes: an `assigned` event whose shortcut id is so long that
//! it would not fit with its trigger says the row is unassigned instead.
//!
//! # The compositor's side
//!
//! The dispatch is generic over the compositor state through [`PortalHandler`], as the capture
//! protocols' is, so the in-process tests (`src/portal/tests.rs`) drive it with a fake
//! compositor. [`crate::delegate_portal!`] delegates the protocol's objects to [`PortalState`].

use std::{
    collections::HashSet,
    os::{fd::OwnedFd, unix::net::UnixStream},
    sync::atomic::{AtomicBool, Ordering},
};

use rustix::net::{sockopt, AddressFamily, SocketType};
use skarn_protocols::portal::v1::server::{
    skarn_color_picker_v1::{self, SkarnColorPickerV1},
    skarn_notifier_v1::SkarnNotifierV1,
    skarn_portal_dialog_v1::{self, SkarnPortalDialogV1},
    skarn_portal_manager_v1::{self, DialogFlags, SkarnPortalManagerV1},
    skarn_screencast_picker_v1::{self, PersistMode, SkarnScreencastPickerV1},
    skarn_screenshot_manager_v1::{self, SkarnScreenshotManagerV1},
    skarn_shortcut_v1::{self, RejectReason, SkarnShortcutV1},
    skarn_shortcuts_dialog_v1::{self, Mode, RowFlags, SkarnShortcutsDialogV1},
};
use smithay::{
    desktop::Window,
    output::Output,
    reexports::{
        wayland_protocols::ext::image_capture_source::v1::server::ext_image_capture_source_v1::ExtImageCaptureSourceV1,
        wayland_server::{
            backend::{ClientId, GlobalId, ObjectId},
            Client, DataInit, Dispatch, DisplayHandle, GlobalDispatch, New, Resource, WEnum,
        },
    },
    utils::{Logical, Size},
};
use tracing::{debug, error, info, warn};

use super::{
    dialog::create_dialog_client, notify::NotifierData, shortcuts::ShortcutGrabs, PortalState, ALLOW_UNPRIVILEGED_ENV,
};
use crate::{
    backend::scanner::OutputIdentity,
    capture::{init_source, source::CaptureSourceData, CaptureSource},
    client::{client_role, is_portal_client, ClientRole, ClientState, DialogId},
    config::Keybind,
    state::Skarn,
    ui::{
        picker::{PickerPurpose, PickerSpec, MAX_PRESELECTS},
        shortcuts::{RowSpec, ShortcutsSpec},
        ColorOutcome, ModalOwner, PickerOutcome, ShortcutsOutcome, SourceKey,
    },
};

/// Version of `skarn_portal_manager_v1`. Every interface of the protocol is version 1 and stays
/// so (see the `skarn-protocols` crate).
const VERSION: u32 = 1;

/// Version of `skarn_screenshot_manager_v1`, which stays 1 as well.
const SCREENSHOT_VERSION: u32 = 1;

/// The longest string argument, in bytes. wayland-server reads a request into 4096 bytes and
/// the portal reads an event into as many, so the limit leaves room for a message's header, the
/// string's length, NUL and padding, and the other arguments of `toplevel_info`, which echoes a
/// `query_toplevel` string. A request with several strings must still fit in 4096 bytes as a
/// whole; one that does not ends the connection before it is dispatched.
pub const MAX_STRING: usize = 4000;

/// The most rows a shortcuts dialog may have.
pub const MAX_ROWS: usize = 128;

/// The most bytes one event takes on the wire: the portal reads each event into a buffer of this
/// size, and one that does not fit ends its connection.
const MAX_MESSAGE: usize = 4096;

/// The most global shortcut grabs a client may hold.
pub const MAX_GRABS: usize = 1024;

/// What the portal protocol needs from the compositor state.
pub trait PortalHandler:
    GlobalDispatch<SkarnPortalManagerV1, ManagerGlobalData>
    + Dispatch<SkarnPortalManagerV1, ManagerData>
    + Dispatch<SkarnScreencastPickerV1, ()>
    + Dispatch<SkarnShortcutV1, ()>
    + Dispatch<SkarnShortcutsDialogV1, ()>
    + Dispatch<SkarnPortalDialogV1, DialogId>
    + GlobalDispatch<SkarnScreenshotManagerV1, ManagerGlobalData>
    + Dispatch<SkarnScreenshotManagerV1, ()>
    + Dispatch<SkarnColorPickerV1, ()>
    + GlobalDispatch<SkarnNotifierV1, ManagerGlobalData>
    + Dispatch<SkarnNotifierV1, NotifierData>
    + Dispatch<ExtImageCaptureSourceV1, CaptureSourceData>
    + 'static
{
    /// The portal state.
    fn portal_state(&mut self) -> &mut PortalState;

    /// The portal state, and Skarn's own key bindings, whose chords no global shortcut gets.
    fn portal_state_and_binds(&mut self) -> (&mut PortalState, &[Keybind]);

    /// The outputs there are, whose identities a new manager gets.
    fn portal_outputs(&self) -> Vec<Output>;

    /// Builds the exported environment afresh, just before a new manager gets it.
    fn portal_refresh_env(&mut self);

    /// A manager sent its first `ready`: the portal serves.
    fn portal_ready(&mut self);

    /// The size of the listed toplevel `identifier`: its client area (window geometry, without
    /// Skarn's decorations) in logical pixels. `None` when the list has no such toplevel.
    fn portal_toplevel_size(&self, identifier: &str) -> Option<Size<i32, Logical>>;

    /// The screencast picker `picker` was shown, configured as `spec`: the user is asked, and the
    /// answer goes to [`answer_picker`] exactly once, unless the picker goes first
    /// ([`PortalHandler::portal_picker_gone`]).
    fn portal_show_picker(&mut self, picker: ObjectId, spec: PickerSpec);

    /// The shown screencast picker `picker` was destroyed before it was answered: it closes, or
    /// leaves the queue, and is never answered.
    fn portal_picker_gone(&mut self, picker: ObjectId);

    /// The shortcuts dialog `dialog` was shown, described as `spec`: the user is asked, and the
    /// answer goes to [`answer_shortcuts`] exactly once, unless the dialog goes first
    /// ([`PortalHandler::portal_shortcuts_gone`]).
    fn portal_show_shortcuts(&mut self, dialog: ObjectId, spec: ShortcutsSpec);

    /// The shown shortcuts dialog `dialog` was destroyed before it was answered: it closes, or
    /// leaves the queue, and is never answered.
    fn portal_shortcuts_gone(&mut self, dialog: ObjectId);

    /// The window `parent_window` names ([`Skarn::resolve_parent_window`]), mapped or minimized:
    /// what the toplevels of a dialog client become transient children of. `None` when it names
    /// no live window.
    fn portal_parent_window(&self, parent_window: &str) -> Option<Window>;

    /// The link of dialog client `dialog` ended (its `skarn_portal_dialog_v1` was destroyed): the
    /// client's toplevels are ordinary windows from now on.
    fn portal_dialog_gone(&mut self, dialog: DialogId);

    /// The colour picker `picker` was asked for from the window `parent_window` names: the user
    /// is asked, and the answer goes to [`answer_color_picker`] exactly once, unless the picker
    /// goes first ([`PortalHandler::portal_color_picker_gone`]).
    fn portal_show_color_picker(&mut self, picker: ObjectId, parent_window: &str);

    /// The colour picker `picker` was destroyed: before it was answered it closes, or leaves the
    /// queue, and is never answered; after a pick it gives back the seat it held for the
    /// portal's capture.
    fn portal_color_picker_gone(&mut self, picker: ObjectId);
}

/// Global data of `skarn_portal_manager_v1`, `skarn_screenshot_manager_v1` and
/// `skarn_notifier_v1`, which the same clients see.
#[derive(Debug)]
pub struct ManagerGlobalData {
    /// The development switch: regular clients see the manager too.
    pub allow_unprivileged: bool,
}

impl ManagerGlobalData {
    /// Whether `client` sees the manager: the portal, and regular clients with the development
    /// switch. Never sandboxed clients, dialog clients or XWayland.
    pub fn can_view(&self, client: &Client) -> bool {
        is_portal_client(client)
            || (self.allow_unprivileged && matches!(client_role(client), Some(ClientRole::Regular)))
    }
}

/// User data of a `skarn_portal_manager_v1`.
#[derive(Debug, Default)]
pub struct ManagerData {
    /// Whether this manager sent `ready`.
    ready: AtomicBool,
}

impl ManagerData {
    /// Whether this manager sent `ready`: its portal owns the bus name and applies each batch
    /// as it comes.
    pub fn is_ready(&self) -> bool {
        self.ready.load(Ordering::Relaxed)
    }
}

/// What Skarn keeps of a screencast picker the portal created.
#[derive(Debug)]
pub struct PickerRequest {
    /// The object, which gets the answer.
    resource: SkarnScreencastPickerV1,
    /// The configuration so far.
    spec: PickerSpec,
    /// How many preselects were asked for.
    preselects: usize,
    /// `show` was sent: the configuration is over.
    shown: bool,
    /// The answer was sent: the object is inert.
    answered: bool,
}

impl PickerRequest {
    /// A picker for `purpose`, which the manager request that created it says.
    fn new(resource: SkarnScreencastPickerV1, purpose: PickerPurpose) -> PickerRequest {
        PickerRequest {
            resource,
            spec: PickerSpec {
                purpose,
                ..PickerSpec::default()
            },
            preselects: 0,
            shown: false,
            answered: false,
        }
    }

    /// Adds a preselect, unless [`MAX_PRESELECTS`] were asked for already.
    fn preselect(&mut self, key: SourceKey) {
        self.preselects += 1;
        if self.preselects <= MAX_PRESELECTS {
            self.spec.preselect.push(key);
        } else if self.preselects == MAX_PRESELECTS + 1 {
            debug!(picker = ?self.resource.id(), "more than {MAX_PRESELECTS} preselects; the rest are ignored");
        }
    }
}

/// Sends the screencast picker `picker` the answer `outcome` (see the [module docs](self)),
/// unless it is gone or was answered already. A choice of nothing is answered `unavailable`:
/// `done` must follow at least one source.
pub fn answer_picker(portal: &mut PortalState, picker: &ObjectId, outcome: PickerOutcome) {
    use skarn_screencast_picker_v1::CancelReason;
    let Some(request) = portal.pickers.get_mut(picker).filter(|request| !request.answered) else {
        debug!(?picker, "no screencast picker to answer: it is gone");
        return;
    };
    request.answered = true;
    let resource = &request.resource;
    match outcome {
        PickerOutcome::Share { sources, .. } if sources.is_empty() => {
            warn!(?picker, "a screencast picker chose nothing; answered unavailable");
            resource.cancelled(CancelReason::Unavailable);
        }
        PickerOutcome::Share {
            sources,
            cursor_visible,
            remember,
        } => {
            for (source, size) in &sources {
                match source {
                    SourceKey::Output(name) => resource.selected_output(name.clone()),
                    SourceKey::Toplevel(identifier) => {
                        let size = size.unwrap_or_default();
                        resource.selected_toplevel(identifier.clone(), size.w, size.h);
                    }
                    SourceKey::AllOutputs => resource.selected_all_outputs(),
                }
            }
            // Nothing is remembered for an application that did not ask.
            let remember = remember && request.spec.persist != PersistMode::None;
            resource.done(cursor_visible.into(), remember.into());
            debug!(
                ?picker,
                ?sources,
                cursor_visible,
                remember,
                "screencast picker answered"
            );
        }
        PickerOutcome::Cancel(reason) => {
            resource.cancelled(reason);
            debug!(?picker, ?reason, "screencast picker cancelled");
        }
    }
}

/// What Skarn keeps of a shortcuts dialog the portal created.
#[derive(Debug)]
pub struct ShortcutsDialogRequest {
    /// The object, which gets the answer.
    resource: SkarnShortcutsDialogV1,
    /// The description so far.
    spec: ShortcutsSpec,
    /// The ids of the rows added so far.
    ids: HashSet<String>,
    /// `show` was sent: no more rows.
    shown: bool,
    /// The answer was sent: the object is inert.
    answered: bool,
}

impl ShortcutsDialogRequest {
    fn new(resource: SkarnShortcutsDialogV1, spec: ShortcutsSpec) -> ShortcutsDialogRequest {
        ShortcutsDialogRequest {
            resource,
            spec,
            ids: HashSet::new(),
            shown: false,
            answered: false,
        }
    }
}

/// How many bytes an event whose arguments are `strings` takes on the wire: the 8-byte header,
/// and each string's length, bytes and NUL, padded to 32 bits.
fn message_size(strings: &[&str]) -> usize {
    8 + strings
        .iter()
        .map(|string| 4 + (string.len() + 1).next_multiple_of(4))
        .sum::<usize>()
}

/// Sends the shortcuts dialog `dialog` the answer `outcome` (see the [module docs](self)), unless
/// it is gone or was answered already.
pub fn answer_shortcuts(portal: &mut PortalState, dialog: &ObjectId, outcome: ShortcutsOutcome) {
    let Some(request) = portal
        .shortcuts_dialogs
        .get_mut(dialog)
        .filter(|request| !request.answered)
    else {
        debug!(?dialog, "no shortcuts dialog to answer: it is gone");
        return;
    };
    request.answered = true;
    let resource = &request.resource;
    match outcome {
        ShortcutsOutcome::Done(rows) => {
            let mut assigned = Vec::new();
            for (id, chord) in rows {
                let (mut trigger, mut description) = chord
                    .map(|chord| (chord.canonical(), chord.describe()))
                    .unwrap_or_default();
                // The shortcut id fits a request, where it came from, not necessarily with a
                // trigger besides: unassigned, the event always fits.
                if message_size(&[&id, &trigger, &description]) > MAX_MESSAGE {
                    warn!(
                        ?dialog,
                        bytes = id.len(),
                        trigger,
                        "a shortcut id too long to be answered with its trigger; answered unassigned"
                    );
                    (trigger, description) = (String::new(), String::new());
                }
                assigned.push(format!("{id}={trigger}"));
                resource.assigned(id, trigger, description);
            }
            resource.done();
            debug!(?dialog, assigned = assigned.join(" "), "shortcuts dialog answered");
        }
        ShortcutsOutcome::Cancel(reason) => {
            resource.cancelled(reason);
            debug!(?dialog, ?reason, "shortcuts dialog cancelled");
        }
    }
}

/// What Skarn keeps of a colour picker the portal created.
#[derive(Debug)]
pub struct ColorPickerRequest {
    /// The object, which gets the answer.
    resource: SkarnColorPickerV1,
    /// The answer was sent: the object is inert.
    answered: bool,
}

/// Sends the colour picker `picker` the answer `outcome` (see the [module docs](self)), unless
/// it is gone or was answered already.
pub fn answer_color_picker(portal: &mut PortalState, picker: &ObjectId, outcome: ColorOutcome) {
    let Some(request) = portal.color_pickers.get_mut(picker).filter(|request| !request.answered) else {
        debug!(?picker, "no colour picker to answer: it is gone");
        return;
    };
    request.answered = true;
    match outcome {
        ColorOutcome::Picked { output, x, y } => {
            debug!(?picker, output, x, y, "colour picker answered");
            request.resource.picked(output, x, y);
        }
        ColorOutcome::Cancel(reason) => {
            debug!(?picker, ?reason, "colour picker cancelled");
            request.resource.cancelled(reason);
        }
    }
}

/// Creates the `skarn_portal_manager_v1` global. `allow_unprivileged` is the development switch
/// ([`super::allow_unprivileged_portal`]).
pub fn create_global<D: PortalHandler>(dh: &DisplayHandle, allow_unprivileged: bool) -> GlobalId {
    dh.create_global::<D, SkarnPortalManagerV1, _>(VERSION, ManagerGlobalData { allow_unprivileged })
}

/// Creates the `skarn_screenshot_manager_v1` global, for the clients that see the manager.
/// `allow_unprivileged` is the development switch ([`super::allow_unprivileged_portal`]).
pub fn create_screenshot_global<D: PortalHandler>(dh: &DisplayHandle, allow_unprivileged: bool) -> GlobalId {
    dh.create_global::<D, SkarnScreenshotManagerV1, _>(SCREENSHOT_VERSION, ManagerGlobalData { allow_unprivileged })
}

/// Sends `output`'s identity to `manager`: empty strings for an output without a usable EDID.
pub fn send_identity(manager: &SkarnPortalManagerV1, output: &Output) {
    let identity = output.user_data().get::<OutputIdentity>().cloned().unwrap_or_default();
    manager.output_identity(output.name(), identity.make, identity.model, identity.serial);
}

/// The most a variable's name and value together may take in an `export_environment` event.
/// The client's buffer holds 4096 bytes per message, and an event that does not fit ends the
/// portal's connection instead of arriving.
pub const MAX_EXPORTED: usize = 4000;

/// Whether the variable `name=value` fits in one `export_environment` event.
pub(super) fn exportable(name: &str, value: &str) -> bool {
    name.len() + value.len() <= MAX_EXPORTED
}

/// Sends `vars` to `manager` as one export batch; an empty value unsets the variable.
pub fn send_env(manager: &SkarnPortalManagerV1, vars: &[(String, String)]) {
    for (name, value) in vars {
        if !exportable(name, value) {
            warn!(variable = name, bytes = value.len(), "not exported to the portal: the value is too long");
            continue;
        }
        manager.export_environment(name.clone(), value.clone());
    }
    manager.export_environment_done();
    let names: Vec<&str> = vars.iter().map(|(name, _)| name.as_str()).collect();
    debug!(manager = ?manager.id(), variables = names.join(" "), "session environment sent to the portal");
}

/// Whether every string argument of a request is at most [`MAX_STRING`] bytes long. When one is
/// not, `code` (the `invalid_string` error of the request's interface) is posted on `resource`,
/// which ends the client, and the request goes no further.
pub(super) fn strings_fit(resource: &impl Resource, code: impl Into<u32>, strings: &[(&str, &str)]) -> bool {
    match too_long(strings) {
        None => true,
        Some((name, len)) => {
            resource.post_error(code, format!("{name} is {len} bytes long, more than {MAX_STRING}"));
            false
        }
    }
}

/// The first of `strings` (named) that is longer than [`MAX_STRING`] bytes, with its length.
pub(super) fn too_long<'a>(strings: &[(&'a str, &str)]) -> Option<(&'a str, usize)> {
    strings
        .iter()
        .find(|(_, value)| value.len() > MAX_STRING)
        .map(|(name, value)| (*name, value.len()))
}

/// The known bits of a bitfield argument: unknown ones are ignored, never an error.
fn known_bits<F: bitflags::Flags<Bits = u32>>(value: WEnum<F>) -> F {
    match value {
        WEnum::Value(flags) => flags,
        WEnum::Unknown(bits) => F::from_bits_truncate(bits),
    }
}

/// `fd` as a stream, if it is a connected unix stream socket, as `create_dialog_client` requires;
/// otherwise what it is instead.
fn dialog_socket(fd: OwnedFd) -> Result<UnixStream, String> {
    let kind = sockopt::socket_type(&fd).map_err(|err| format!("the fd is not a socket ({err})"))?;
    if kind != SocketType::STREAM {
        return Err(format!("the fd is a socket of type {kind:?}, not a stream socket"));
    }
    let domain = sockopt::socket_domain(&fd).map_err(|err| format!("the socket has no domain ({err})"))?;
    if domain != AddressFamily::UNIX {
        return Err(format!("the socket is of the family {domain:?}, not a unix socket"));
    }
    rustix::net::getpeername(&fd).map_err(|err| format!("the socket is not connected ({err})"))?;
    Ok(UnixStream::from(fd))
}

/*
 * skarn_portal_manager_v1
 */

impl<D: PortalHandler> GlobalDispatch<SkarnPortalManagerV1, ManagerGlobalData, D> for PortalState {
    fn bind(
        state: &mut D,
        _dh: &DisplayHandle,
        client: &Client,
        resource: New<SkarnPortalManagerV1>,
        _global_data: &ManagerGlobalData,
        data_init: &mut DataInit<'_, D>,
    ) {
        let manager = data_init.init(resource, ManagerData::default());
        if is_portal_client(client) {
            debug!(client = ?client.id(), manager = ?manager.id(), "portal manager bound");
        } else {
            let program = client
                .get_data::<ClientState>()
                .and_then(|data| data.program.as_deref());
            error!(
                client = ?client.id(),
                program,
                "{ALLOW_UNPRIVILEGED_ENV}=1: a client other than the portal bound the portal manager"
            );
        }
        let capabilities = state.portal_state().capabilities();
        manager.capabilities(capabilities);
        for output in state.portal_outputs() {
            send_identity(&manager, &output);
        }
        state.portal_refresh_env();
        state.portal_state().supervisor.manager_bound(manager);
    }

    fn can_view(client: Client, global_data: &ManagerGlobalData) -> bool {
        global_data.can_view(&client)
    }
}

impl<D: PortalHandler> Dispatch<SkarnPortalManagerV1, ManagerData, D> for PortalState {
    fn request(
        state: &mut D,
        client: &Client,
        manager: &SkarnPortalManagerV1,
        request: skarn_portal_manager_v1::Request,
        data: &ManagerData,
        dh: &DisplayHandle,
        data_init: &mut DataInit<'_, D>,
    ) {
        use skarn_portal_manager_v1::{Error, Request};
        match request {
            Request::Ready => {
                if data.ready.swap(true, Ordering::Relaxed) {
                    manager.post_error(Error::AlreadyReady, "ready was sent twice");
                    return;
                }
                info!(client = ?client.id(), "the portal is ready");
                state.portal_state().supervisor.portal_ready();
                state.portal_ready();
            }
            Request::CreateScreencastPicker { id } => {
                let picker = data_init.init(id, ());
                state
                    .portal_state()
                    .pickers
                    .insert(picker.id(), PickerRequest::new(picker, PickerPurpose::Screencast));
            }
            Request::CreateAllOutputsSource { source } => {
                // The capture subsystem does the rest.
                init_source(data_init, source, CaptureSource::AllOutputs);
                debug!(client = ?client.id(), "all-outputs capture source created");
            }
            Request::RegisterShortcut {
                id,
                app_id,
                shortcut_id,
                trigger,
            } => {
                let grab = data_init.init(id, ());
                let strings = [
                    ("app_id", &*app_id),
                    ("shortcut_id", &*shortcut_id),
                    ("trigger", &*trigger),
                ];
                if !strings_fit(manager, Error::InvalidString, &strings) {
                    return;
                }
                let (portal, binds) = state.portal_state_and_binds();
                register_shortcut(&mut portal.grabs, binds, grab, app_id, shortcut_id, &trigger);
            }
            Request::CreateShortcutsDialog {
                id,
                app_id,
                app_name,
                parent_window,
                mode,
            } => {
                let dialog = data_init.init(id, ());
                let strings = [
                    ("app_id", &*app_id),
                    ("app_name", &*app_name),
                    ("parent_window", &*parent_window),
                ];
                if !strings_fit(manager, Error::InvalidString, &strings) {
                    return;
                }
                let mode = match mode {
                    WEnum::Value(mode) => mode,
                    WEnum::Unknown(mode) => {
                        warn!(
                            app_id,
                            mode,
                            "unknown shortcuts dialog mode, handled as {:?}",
                            Mode::Bind
                        );
                        Mode::Bind
                    }
                };
                let spec = ShortcutsSpec {
                    app_id,
                    app_name,
                    parent_window,
                    mode,
                    rows: Vec::new(),
                };
                let dialogs = &mut state.portal_state().shortcuts_dialogs;
                dialogs.insert(dialog.id(), ShortcutsDialogRequest::new(dialog, spec));
            }
            Request::CreateDialogClient {
                id,
                socket,
                parent_window,
                flags,
            } => {
                let portal = state.portal_state();
                portal.last_dialog += 1;
                let dialog_id = portal.last_dialog;
                let dialog = data_init.init(id, dialog_id);
                if !strings_fit(manager, Error::InvalidString, &[("parent_window", &parent_window)]) {
                    return;
                }
                let socket = match dialog_socket(socket) {
                    Ok(socket) => socket,
                    Err(why) => {
                        manager.post_error(Error::InvalidSocket, why);
                        return;
                    }
                };
                let modal = known_bits(flags).contains(DialogFlags::Modal);
                create_dialog_client(state, dh, client, dialog, dialog_id, socket, &parent_window, modal);
            }
            Request::QueryToplevel { identifier } => {
                if !strings_fit(manager, Error::InvalidString, &[("identifier", &identifier)]) {
                    return;
                }
                let size = state.portal_toplevel_size(&identifier).unwrap_or_default();
                manager.toplevel_info(identifier, size.w, size.h);
            }
            // The objects it created stay.
            Request::Destroy => {}
            _ => {}
        }
    }

    fn destroyed(state: &mut D, _client: ClientId, manager: &SkarnPortalManagerV1, _data: &ManagerData) {
        state.portal_state().supervisor.manager_gone(&manager.id());
    }
}

/// Answers `register_shortcut` for `grab` (see the [module docs](self)): `registered`, and the
/// grab is kept, or `rejected`. `binds` are Skarn's own key bindings.
fn register_shortcut(
    grabs: &mut ShortcutGrabs,
    binds: &[Keybind],
    grab: SkarnShortcutV1,
    app_id: String,
    shortcut_id: String,
    trigger: &str,
) {
    // A grab rejected at once was never kept; one rejected later counts until it is destroyed.
    let kept = grabs
        .iter()
        .filter(|other| other.resource.id().same_client_as(&grab.id()))
        .count();
    let validated = if kept >= MAX_GRABS {
        warn!(
            app_id,
            shortcut_id,
            limit = MAX_GRABS,
            "a client holds as many global shortcut grabs as it may"
        );
        Err(RejectReason::Unavailable)
    } else {
        grabs.validate(trigger, binds)
    };
    match validated {
        Ok(chord) => {
            grab.registered(chord.canonical(), chord.describe());
            debug!(
                app_id,
                shortcut_id,
                trigger = chord.canonical(),
                "global shortcut grabbed"
            );
            grabs.add(grab, app_id, shortcut_id, chord);
        }
        Err(reason) => {
            debug!(app_id, shortcut_id, trigger, ?reason, "global shortcut grab rejected");
            grab.rejected(reason);
        }
    }
}

/*
 * skarn_screencast_picker_v1
 */

impl<D: PortalHandler> Dispatch<SkarnScreencastPickerV1, (), D> for PortalState {
    fn request(
        state: &mut D,
        _client: &Client,
        picker: &SkarnScreencastPickerV1,
        request: skarn_screencast_picker_v1::Request,
        _data: &(),
        _dh: &DisplayHandle,
        _data_init: &mut DataInit<'_, D>,
    ) {
        use skarn_screencast_picker_v1::{Error, Request};
        let Some(configured) = state.portal_state().pickers.get_mut(&picker.id()) else {
            return;
        };
        // Cleaned up in `destroyed`, which a disconnect reaches as well.
        if matches!(request, Request::Destroy) {
            return;
        }
        if configured.shown {
            picker.post_error(Error::AlreadyShown, "the picker was shown already");
            return;
        }
        let spec = &mut configured.spec;
        match request {
            Request::SetApp { app_id, app_name } => {
                if strings_fit(
                    picker,
                    Error::InvalidString,
                    &[("app_id", &app_id), ("app_name", &app_name)],
                ) {
                    (spec.app_id, spec.app_name) = (app_id, app_name);
                }
            }
            Request::SetParentWindow { parent_window } => {
                if strings_fit(picker, Error::InvalidString, &[("parent_window", &parent_window)]) {
                    spec.parent_window = parent_window;
                }
            }
            Request::SetSourceTypes { types } => {
                let known = known_bits(types);
                if known.is_empty() {
                    let bits = match types {
                        WEnum::Value(types) => types.bits(),
                        WEnum::Unknown(bits) => bits,
                    };
                    picker.post_error(
                        Error::InvalidSourceTypes,
                        format!("source types {bits:#x} without a known type"),
                    );
                    return;
                }
                spec.types = known;
            }
            // A screenshot shows one source and is never remembered.
            Request::SetMultiple { .. } | Request::SetPersist { .. } if spec.purpose == PickerPurpose::Screenshot => {
                debug!(picker = ?picker.id(), "{request:?} ignored: the picker is for a screenshot");
            }
            Request::SetMultiple { multiple } => spec.multiple = multiple != 0,
            Request::SetCursorVisible { visible } => spec.cursor_visible = visible != 0,
            Request::SetPersist { mode, remember } => {
                spec.persist = match mode {
                    WEnum::Value(mode) => mode,
                    WEnum::Unknown(mode) => {
                        warn!(mode, "unknown persist mode, handled as {:?}", PersistMode::None);
                        PersistMode::None
                    }
                };
                spec.remember = remember != 0;
            }
            Request::PreselectOutput { name } => {
                if strings_fit(picker, Error::InvalidString, &[("name", &name)]) {
                    configured.preselect(SourceKey::Output(name));
                }
            }
            Request::PreselectToplevel { identifier } => {
                if strings_fit(picker, Error::InvalidString, &[("identifier", &identifier)]) {
                    configured.preselect(SourceKey::Toplevel(identifier));
                }
            }
            Request::PreselectAllOutputs => configured.preselect(SourceKey::AllOutputs),
            Request::Show => {
                configured.shown = true;
                let spec = configured.spec.clone();
                state.portal_show_picker(picker.id(), spec);
            }
            _ => {}
        }
    }

    fn destroyed(state: &mut D, _client: ClientId, picker: &SkarnScreencastPickerV1, _data: &()) {
        let request = state.portal_state().pickers.remove(&picker.id());
        if request.is_some_and(|request| request.shown && !request.answered) {
            debug!(picker = ?picker.id(), "screencast picker destroyed before it was answered");
            state.portal_picker_gone(picker.id());
        }
    }
}

/*
 * skarn_shortcut_v1
 */

impl<D: PortalHandler> Dispatch<SkarnShortcutV1, (), D> for PortalState {
    fn request(
        _state: &mut D,
        _client: &Client,
        _grab: &SkarnShortcutV1,
        _request: skarn_shortcut_v1::Request,
        _data: &(),
        _dh: &DisplayHandle,
        _data_init: &mut DataInit<'_, D>,
    ) {
        // `destroy` is the only request; the grab goes in `destroyed`, which a disconnect
        // reaches as well.
    }

    fn destroyed(state: &mut D, _client: ClientId, grab: &SkarnShortcutV1, _data: &()) {
        // A key holding it down gets no `deactivated`, and its release stays swallowed. A grab
        // rejected when it was registered was never kept.
        state.portal_state().grabs.remove(&grab.id());
    }
}

/*
 * skarn_shortcuts_dialog_v1
 */

impl<D: PortalHandler> Dispatch<SkarnShortcutsDialogV1, (), D> for PortalState {
    fn request(
        state: &mut D,
        _client: &Client,
        dialog: &SkarnShortcutsDialogV1,
        request: skarn_shortcuts_dialog_v1::Request,
        _data: &(),
        _dh: &DisplayHandle,
        _data_init: &mut DataInit<'_, D>,
    ) {
        use skarn_shortcuts_dialog_v1::{Error, Request};
        let Some(configured) = state.portal_state().shortcuts_dialogs.get_mut(&dialog.id()) else {
            return;
        };
        // Cleaned up in `destroyed`, which a disconnect reaches as well.
        if matches!(request, Request::Destroy) {
            return;
        }
        if configured.shown {
            dialog.post_error(Error::AlreadyShown, "the shortcuts dialog was shown already");
            return;
        }
        match request {
            Request::AddShortcut {
                shortcut_id,
                description,
                preferred_trigger,
                current_trigger,
                flags,
            } => {
                let strings = [
                    ("shortcut_id", &*shortcut_id),
                    ("description", &*description),
                    ("preferred_trigger", preferred_trigger.as_deref().unwrap_or_default()),
                    ("current_trigger", current_trigger.as_deref().unwrap_or_default()),
                ];
                if !strings_fit(dialog, Error::InvalidString, &strings) {
                    return;
                }
                if configured.ids.contains(&shortcut_id) {
                    dialog.post_error(Error::DuplicateId, format!("a second row {shortcut_id:?}"));
                    return;
                }
                if configured.ids.len() >= MAX_ROWS {
                    dialog.post_error(Error::TooMany, format!("more than {MAX_ROWS} rows"));
                    return;
                }
                configured.ids.insert(shortcut_id.clone());
                // Null and empty both say "none".
                let trigger = |trigger: Option<String>| trigger.filter(|trigger| !trigger.is_empty());
                configured.spec.rows.push(RowSpec {
                    id: shortcut_id,
                    description,
                    preferred: trigger(preferred_trigger),
                    current: trigger(current_trigger),
                    new: known_bits(flags).contains(RowFlags::New),
                });
            }
            Request::Show => {
                configured.shown = true;
                let spec = configured.spec.clone();
                state.portal_show_shortcuts(dialog.id(), spec);
            }
            _ => {}
        }
    }

    fn destroyed(state: &mut D, _client: ClientId, dialog: &SkarnShortcutsDialogV1, _data: &()) {
        let request = state.portal_state().shortcuts_dialogs.remove(&dialog.id());
        if request.is_some_and(|request| request.shown && !request.answered) {
            debug!(dialog = ?dialog.id(), "shortcuts dialog destroyed before it was answered");
            state.portal_shortcuts_gone(dialog.id());
        }
    }
}

/*
 * skarn_portal_dialog_v1
 */

impl<D: PortalHandler> Dispatch<SkarnPortalDialogV1, DialogId, D> for PortalState {
    fn request(
        _state: &mut D,
        _client: &Client,
        _dialog: &SkarnPortalDialogV1,
        _request: skarn_portal_dialog_v1::Request,
        _data: &DialogId,
        _dh: &DisplayHandle,
        _data_init: &mut DataInit<'_, D>,
    ) {
        // `destroy` is the only request; the link ends in `destroyed`, which a disconnect of the
        // portal reaches as well.
    }

    fn destroyed(state: &mut D, _client: ClientId, _dialog: &SkarnPortalDialogV1, data: &DialogId) {
        // The client stays until its process exits; its windows are ordinary windows now.
        if state.portal_state().dialog_ended(*data) {
            debug!(dialog = data, "dialog client link ended");
            state.portal_dialog_gone(*data);
        }
    }
}

/*
 * skarn_screenshot_manager_v1
 */

impl<D: PortalHandler> GlobalDispatch<SkarnScreenshotManagerV1, ManagerGlobalData, D> for PortalState {
    fn bind(
        _state: &mut D,
        _dh: &DisplayHandle,
        client: &Client,
        resource: New<SkarnScreenshotManagerV1>,
        _global_data: &ManagerGlobalData,
        data_init: &mut DataInit<'_, D>,
    ) {
        // Its presence is the capability: a bind gets no events.
        let manager = data_init.init(resource, ());
        if is_portal_client(client) {
            debug!(client = ?client.id(), manager = ?manager.id(), "screenshot manager bound");
        } else {
            let program = client
                .get_data::<ClientState>()
                .and_then(|data| data.program.as_deref());
            error!(
                client = ?client.id(),
                program,
                "{ALLOW_UNPRIVILEGED_ENV}=1: a client other than the portal bound the screenshot manager"
            );
        }
    }

    fn can_view(client: Client, global_data: &ManagerGlobalData) -> bool {
        global_data.can_view(&client)
    }
}

impl<D: PortalHandler> Dispatch<SkarnScreenshotManagerV1, (), D> for PortalState {
    fn request(
        state: &mut D,
        _client: &Client,
        manager: &SkarnScreenshotManagerV1,
        request: skarn_screenshot_manager_v1::Request,
        _data: &(),
        _dh: &DisplayHandle,
        data_init: &mut DataInit<'_, D>,
    ) {
        use skarn_screenshot_manager_v1::{Error, Request};
        match request {
            Request::CreateScreenshotPicker { id } => {
                let picker = data_init.init(id, ());
                state
                    .portal_state()
                    .pickers
                    .insert(picker.id(), PickerRequest::new(picker, PickerPurpose::Screenshot));
            }
            Request::CreateColorPicker { id, parent_window } => {
                let picker = data_init.init(id, ());
                if !strings_fit(manager, Error::InvalidString, &[("parent_window", &parent_window)]) {
                    return;
                }
                let request = ColorPickerRequest {
                    resource: picker.clone(),
                    answered: false,
                };
                state.portal_state().color_pickers.insert(picker.id(), request);
                state.portal_show_color_picker(picker.id(), &parent_window);
            }
            // The objects it created stay.
            Request::Destroy => {}
            _ => {}
        }
    }
}

/*
 * skarn_color_picker_v1
 */

impl<D: PortalHandler> Dispatch<SkarnColorPickerV1, (), D> for PortalState {
    fn request(
        _state: &mut D,
        _client: &Client,
        _picker: &SkarnColorPickerV1,
        _request: skarn_color_picker_v1::Request,
        _data: &(),
        _dh: &DisplayHandle,
        _data_init: &mut DataInit<'_, D>,
    ) {
        // `destroy` is the only request; the picker goes in `destroyed`, which a disconnect
        // reaches as well.
    }

    /// Before the answer the picker closes unanswered; after a pick, the portal has captured
    /// the pixel and the picker gives the seat back ([`crate::ui::color_picker::HOLD`]).
    fn destroyed(state: &mut D, _client: ClientId, picker: &SkarnColorPickerV1, _data: &()) {
        let Some(request) = state.portal_state().color_pickers.remove(&picker.id()) else {
            return;
        };
        if request.answered {
            debug!(picker = ?picker.id(), "colour picker destroyed after its answer");
        } else {
            debug!(picker = ?picker.id(), "colour picker destroyed before it was answered");
        }
        state.portal_color_picker_gone(picker.id());
    }
}

impl PortalHandler for Skarn {
    fn portal_state(&mut self) -> &mut PortalState {
        &mut self.portal
    }

    fn portal_state_and_binds(&mut self) -> (&mut PortalState, &[Keybind]) {
        (&mut self.portal, &self.binds)
    }

    fn portal_outputs(&self) -> Vec<Output> {
        self.space.outputs().cloned().collect()
    }

    fn portal_refresh_env(&mut self) {
        self.refresh_portal_env();
    }

    fn portal_ready(&mut self) {
        self.startup_gate_ready(super::supervisor::GateWaiter::Portal);
    }

    fn portal_toplevel_size(&self, identifier: &str) -> Option<Size<i32, Logical>> {
        // The window geometry is the client area wherever the window is, minimized included.
        self.capture
            .toplevel(identifier)
            .map(|toplevel| toplevel.window.geometry().size)
    }

    fn portal_show_picker(&mut self, picker: ObjectId, spec: PickerSpec) {
        self.show_screencast_picker(picker, spec);
    }

    fn portal_picker_gone(&mut self, picker: ObjectId) {
        self.ui.remove_owner(ModalOwner::Picker(picker));
    }

    fn portal_show_shortcuts(&mut self, dialog: ObjectId, spec: ShortcutsSpec) {
        self.show_shortcuts_dialog(dialog, spec);
    }

    fn portal_shortcuts_gone(&mut self, dialog: ObjectId) {
        self.ui.remove_owner(ModalOwner::Shortcuts(dialog));
    }

    fn portal_parent_window(&self, parent_window: &str) -> Option<Window> {
        self.resolve_parent_window(parent_window)
    }

    fn portal_dialog_gone(&mut self, dialog: DialogId) {
        self.dialog_link_ended(dialog);
    }

    fn portal_show_color_picker(&mut self, picker: ObjectId, parent_window: &str) {
        self.show_color_picker(picker, parent_window);
    }

    fn portal_color_picker_gone(&mut self, picker: ObjectId) {
        self.ui.remove_owner(ModalOwner::ColorPicker(picker));
    }
}

/// Delegates the dispatch of `skarn_portal_manager_v1`, `skarn_screenshot_manager_v1`,
/// `skarn_notifier_v1` and the objects they create to [`PortalState`]. The state implements [`PortalHandler`]; the all-outputs source
/// source is the capture subsystem's (`crate::delegate_capture!`).
#[macro_export]
macro_rules! delegate_portal {
    ($ty: ty) => {
        ::smithay::reexports::wayland_server::delegate_global_dispatch!($ty: [
            ::skarn_protocols::portal::v1::server::skarn_portal_manager_v1::SkarnPortalManagerV1: $crate::portal::protocol::ManagerGlobalData
        ] => $crate::portal::PortalState);
        ::smithay::reexports::wayland_server::delegate_dispatch!($ty: [
            ::skarn_protocols::portal::v1::server::skarn_portal_manager_v1::SkarnPortalManagerV1: $crate::portal::protocol::ManagerData
        ] => $crate::portal::PortalState);
        ::smithay::reexports::wayland_server::delegate_dispatch!($ty: [
            ::skarn_protocols::portal::v1::server::skarn_screencast_picker_v1::SkarnScreencastPickerV1: ()
        ] => $crate::portal::PortalState);
        ::smithay::reexports::wayland_server::delegate_dispatch!($ty: [
            ::skarn_protocols::portal::v1::server::skarn_shortcut_v1::SkarnShortcutV1: ()
        ] => $crate::portal::PortalState);
        ::smithay::reexports::wayland_server::delegate_dispatch!($ty: [
            ::skarn_protocols::portal::v1::server::skarn_shortcuts_dialog_v1::SkarnShortcutsDialogV1: ()
        ] => $crate::portal::PortalState);
        ::smithay::reexports::wayland_server::delegate_dispatch!($ty: [
            ::skarn_protocols::portal::v1::server::skarn_portal_dialog_v1::SkarnPortalDialogV1: $crate::client::DialogId
        ] => $crate::portal::PortalState);
        ::smithay::reexports::wayland_server::delegate_global_dispatch!($ty: [
            ::skarn_protocols::portal::v1::server::skarn_screenshot_manager_v1::SkarnScreenshotManagerV1: $crate::portal::protocol::ManagerGlobalData
        ] => $crate::portal::PortalState);
        ::smithay::reexports::wayland_server::delegate_dispatch!($ty: [
            ::skarn_protocols::portal::v1::server::skarn_screenshot_manager_v1::SkarnScreenshotManagerV1: ()
        ] => $crate::portal::PortalState);
        ::smithay::reexports::wayland_server::delegate_dispatch!($ty: [
            ::skarn_protocols::portal::v1::server::skarn_color_picker_v1::SkarnColorPickerV1: ()
        ] => $crate::portal::PortalState);
        ::smithay::reexports::wayland_server::delegate_global_dispatch!($ty: [
            ::skarn_protocols::portal::v1::server::skarn_notifier_v1::SkarnNotifierV1: $crate::portal::protocol::ManagerGlobalData
        ] => $crate::portal::PortalState);
        ::smithay::reexports::wayland_server::delegate_dispatch!($ty: [
            ::skarn_protocols::portal::v1::server::skarn_notifier_v1::SkarnNotifierV1: $crate::portal::notify::NotifierData
        ] => $crate::portal::PortalState);
    };
}

crate::delegate_portal!(Skarn);
