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
//! sources; "All monitors", the workspace, only the manager can make
//! (`create_workspace_source`). Skarn without the `workspace_source` capability hands out inert
//! ones, whose capture stops at once, so the portal asks for one only with the capability.
//!
//! Dialogs, shortcut grabs and dialog clients, the rest of the manager, come with the features
//! that need them.

use std::collections::{HashMap, VecDeque};
use std::fmt;

use skarn_protocols::portal::v1::client::skarn_portal_manager_v1::{self, Capability, SkarnPortalManagerV1};
use skarn_protocols::portal::v1::client::skarn_screencast_picker_v1::{
    self, CancelReason, SkarnScreencastPickerV1, SourceType,
};
use tokio::sync::oneshot;
use wayland_client::protocol::wl_registry::WlRegistry;
use wayland_client::{Connection, Dispatch, QueueHandle, WEnum};
use wayland_protocols::ext::image_capture_source::v1::client::ext_image_capture_source_v1::ExtImageCaptureSourceV1;

use super::MediaState;
use super::api::{
    Capabilities, MediaEvent, OpId, PersistMode, PickOutcome, PickRequest, PickerCancel, PickerTypes, SourceRef,
};
use super::model::{Model, OutputIdentity};

/// The manager's version: every interface of the protocol is version 1 and stays so.
const VERSION: u32 = 1;

/// The longest string Skarn accepts in a request (`invalid_string` beyond it, which ends the
/// connection). It leaves room in one message for the request and for the event that echoes the
/// string back (`toplevel_info`).
pub const MAX_STRING: usize = 4000;

/// The most bytes one request may take on the wire. wayland-server reads each request into a
/// buffer of this size, and a request that does not fit ends the connection before Skarn ever
/// sees it: several strings of [`MAX_STRING`] bytes in one request are too many.
const MAX_MESSAGE: usize = 4096;

/// Skarn honours this many preselects of a picker and ignores the rest.
const MAX_PRESELECTS: usize = 16;

/// The development switch that shares an output without asking.
pub const AUTOPICK_ENV: &str = "SKARN_PORTAL_AUTOPICK";

/// The bytes a request whose arguments are `strings` takes on the wire: an 8-byte header, then
/// per string its length (4 bytes) and its bytes with a closing NUL, padded to 4 bytes.
pub fn request_len(strings: &[&str]) -> usize {
    let strings: usize = strings
        .iter()
        .map(|string| 4 + (string.len() + 1).next_multiple_of(4))
        .sum();
    8 + strings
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
    /// `SKARN_PORTAL_AUTOPICK`.
    autopick: Option<AutoPick>,
}

impl fmt::Debug for SkarnPortal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut pickers: Vec<&OpId> = self.pickers.keys().collect();
        pickers.sort_unstable();
        f.debug_struct("SkarnPortal")
            .field("manager", &self.manager)
            .field("capabilities", &self.capabilities)
            .field("batch", &self.batch)
            .field("batches", &self.batches)
            .field("ready", &self.ready)
            .field("queries", &self.queries.len())
            .field("pickers", &pickers)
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
        capabilities.workspace_source = flags.contains(Capability::WorkspaceSource);
        capabilities.shortcuts = flags.contains(Capability::Shortcuts);
        capabilities.dialog_clients = flags.contains(Capability::DialogClients);
        capabilities.cursor_sessions = flags.contains(Capability::CursorSessions);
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

    /// A capture source of every output as laid out (`create_workspace_source`), made on `qh`;
    /// `None` without the manager, or when Skarn's workspace sources are inert (no
    /// `workspace_source` capability).
    pub(crate) fn create_workspace_source(&self, qh: &QueueHandle<MediaState>) -> Option<ExtImageCaptureSourceV1> {
        let manager = self.manager.as_ref()?;
        if !self.capability().contains(Capability::WorkspaceSource) {
            tracing::debug!("Skarn's workspace sources are inert (no workspace_source capability)");
            return None;
        }
        Some(manager.create_workspace_source(qh, ()))
    }

    /// Shows picker `id` as `req` describes it and keeps `reply` for its answer, or hands
    /// `reply` back when no picker can be shown: without the manager, or when nothing may be
    /// chosen. Requests Skarn could not take ([`request_fits`]), which would end the connection,
    /// are left out.
    fn show_picker(
        &mut self,
        id: OpId,
        req: &PickRequest,
        qh: &QueueHandle<MediaState>,
        reply: oneshot::Sender<PickOutcome>,
    ) -> Result<(), oneshot::Sender<PickOutcome>> {
        let Some(manager) = &self.manager else {
            tracing::debug!("no skarn_portal_manager_v1: no picker to show");
            return Err(reply);
        };
        // Skarn raises invalid_source_types for a picker without any.
        let types = SourceType::from_bits_truncate(req.types.bits());
        if types.is_empty() {
            tracing::warn!("a picker without anything to choose from");
            return Err(reply);
        }
        let fits = |what: &str, strings: &[&str]| {
            let fits = request_fits(strings);
            if !fits {
                let bytes: usize = strings.iter().map(|string| string.len()).sum();
                tracing::warn!("leaving the {what} of {bytes} bytes out of the picker");
            }
            fits
        };
        let picker = manager.create_screencast_picker(qh, id);
        if fits("app id and name", &[&req.app_id, &req.app_name]) {
            picker.set_app(req.app_id.clone(), req.app_name.clone());
        }
        if !req.parent_window.is_empty() && fits("parent window", &[&req.parent_window]) {
            picker.set_parent_window(req.parent_window.clone());
        }
        picker.set_source_types(types);
        picker.set_multiple(req.multiple.into());
        picker.set_cursor_visible(req.cursor_default_visible.into());
        let persist = match req.persist_mode {
            PersistMode::None => skarn_screencast_picker_v1::PersistMode::None,
            PersistMode::Transient => skarn_screencast_picker_v1::PersistMode::Transient,
            PersistMode::Persistent => skarn_screencast_picker_v1::PersistMode::Persistent,
        };
        picker.set_persist(persist, req.remember_default.into());
        for source in req.preselect.iter().take(MAX_PRESELECTS) {
            match source {
                SourceRef::Output { name } if fits("output name", &[name]) => picker.preselect_output(name.clone()),
                SourceRef::Toplevel { identifier } if fits("window identifier", &[identifier]) => {
                    picker.preselect_toplevel(identifier.clone())
                }
                SourceRef::Workspace => picker.preselect_workspace(),
                _ => {}
            }
        }
        picker.show();
        tracing::debug!(picker = id, app_id = req.app_id, "asking Skarn for a screencast picker");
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
            tracing::debug!(picker = id, "closing the screencast picker: its request was closed");
            picker.picker.destroy();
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
        if let Err(reply) = self.portal.show_picker(id, &req, &qh, reply) {
            // The D-Bus side may have given up waiting.
            let _ = reply.send(PickOutcome::Unavailable);
        }
    }

    /// Closes picker `id` without an answer (`MediaCommand::CancelPick`).
    pub fn cancel_pick(&mut self, id: OpId) {
        self.portal.close_picker(id);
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
            Event::SelectedWorkspace => {
                pending.sources.push((SourceRef::Workspace, None));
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
}
