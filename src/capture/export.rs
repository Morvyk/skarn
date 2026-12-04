//! hyprland-toplevel-export-v1 (version 2): frames of a window, addressed by its
//! wlr-foreign-toplevel handle. Quickshell's `ScreencopyView { captureSource: toplevel }` shows
//! its live window previews through it (01 §7).
//!
//! The protocol has no session object: a client asks for one frame at a time, each with its own
//! buffer constraints (`buffer`, `linux_dmabuf`, `buffer_done`), copies it into a buffer and gets
//! `flags`, the damage and `ready`, or `failed`. Skarn keeps what the capture machinery needs
//! between those frames (the damage tracking, a staging texture for shm buffers) in a *stream*: an
//! export session ([`SessionResource::Export`]) per export manager, window and cursor option.
//! From `copy` on, a frame is drawn exactly like an ext-image-copy-capture window frame, by the
//! capture pass ([`Skarn::capture_windows`](crate::state::Skarn)), so a window on a hidden
//! workspace or a minimized one still gives frames.
//!
//! | Request                                     | What happens                                             |
//! |---------------------------------------------|----------------------------------------------------------|
//! | `capture_toplevel_with_wlr_toplevel_handle` | constraints, or `failed` at once (see below)             |
//! | `capture_toplevel` (v1, a Hyprland address) | `failed` at once: Skarn has no such addresses            |
//! | frame `copy`, the second time               | protocol error `already_used`                            |
//! | frame `copy` into a buffer that does not fit | protocol error `invalid_buffer` (the frame gave the size) |
//! | manager `destroy`                           | its streams go; frames outlive them                       |
//!
//! A frame fails at once when its handle is inert (`closed` was sent), its window is no longer
//! listed, its client may not capture (`[capture] clients`), or its stream was stopped (the user
//! ended all sharing while previews counted as sharing: a stopped stream never captures again,
//! as an ext session does not). Later it fails only when its window goes, when its dma-buf cannot
//! be rendered into (a modifier the renderer refuses, which the protocol gives the client no way
//! to know) or when a render fails. A resize never fails a frame: its pending frame is
//! letterboxed into the buffer it has, and the next frame gets the new size. Quickshell ends a
//! preview on `failed` and never retries, so these are the only reasons.
//!
//! # Streams
//!
//! A stream exists from its first frame until its manager goes or it had no frame for
//! [`IDLE_STREAM`] (pruned by the capture pass, which frees its staging texture). A frame asked
//! for while the stream's last one is not finished gets a throw-away session of its own, removed
//! when the frame ends: two frames drawn on one session would break its damage tracking.
//! Quickshell never does that.
//!
//! The first `copy` of a client (Quickshell's has `ignore_damage` set) is urgent: it is drawn at
//! once, and whole, even if the window has not changed since the stream's last frame. A copy that
//! wants damage waits until the window shows something new, as ext window frames do.
//!
//! # The sharing indicator
//!
//! Previews are not screen sharing: streams do not light the indicator, are not listed by the
//! IPC and go on when the user stops sharing, unless `[capture] indicator_previews = true`
//! ([`ExportHandler::export_counts_as_sharing`], applied to the running streams by the next
//! capture pass after a reload).
//!
//! # Who sees the manager
//!
//! It is a capture global ([`CaptureGlobalData`]): the portal, and regular clients under
//! `[capture] clients = "unsandboxed"`. The handles it takes come from wlr-foreign-toplevel
//! management, which only regular clients see ([`crate::toplevel_management`]).
//!
//! `SKARN_EXPORT_NO_DMABUF=1` (read once) offers shm buffers only, for drivers whose dma-bufs a
//! client cannot use.

use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, OnceLock},
    time::{Duration, Instant},
};

use skarn_protocols::hyprland::toplevel_export::v1::server::{
    hyprland_toplevel_export_frame_v1::{self, Flags, HyprlandToplevelExportFrameV1},
    hyprland_toplevel_export_manager_v1::{self, HyprlandToplevelExportManagerV1},
};
use smithay::reexports::{
    wayland_protocols_wlr::foreign_toplevel::v1::server::zwlr_foreign_toplevel_handle_v1::ZwlrForeignToplevelHandleV1,
    wayland_server::{
        backend::{ClientId, ObjectId},
        Client, DataInit, Dispatch, DisplayHandle, GlobalDispatch, New, Resource,
    },
};
use tracing::{debug, info};

use super::{
    policy::{client_class, CaptureGlobalData, ClientClass, PolicyCell},
    protocol::CaptureHandler,
    session::{
        check_buffer, Captured, Constraints, ExportFrame, FrameId, FrameRecord, FrameState, Mismatch, Session,
        SessionId, SessionKind, SessionResource,
    },
    source::CaptureSource,
    toplevels::ToplevelId,
    CaptureState,
};
use crate::{state::Skarn, toplevel_management::FtmHandleData};

/// Version of `hyprland_toplevel_export_manager_v1`: the vendored file's.
pub const VERSION: u32 = 2;

/// How long a stream is kept without a frame.
pub const IDLE_STREAM: Duration = Duration::from_secs(5);

/// What names a stream: frames of one window, for one export manager, with or without the
/// pointer. wlr-screencopy ([`super::screencopy`]) keeps its streams here as well, of outputs.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(super) struct StreamKey {
    pub manager: ObjectId,
    pub target: StreamTarget,
    pub paint_cursors: bool,
}

/// What a stream's frames show.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(super) enum StreamTarget {
    /// A window (hyprland-toplevel-export).
    Toplevel(ToplevelId),
    /// The output of this name, or the part of it at `(x, y, width, height)` of its captures
    /// (wlr-screencopy).
    Output {
        name: String,
        crop: Option<(i32, i32, i32, i32)>,
    },
}

/// The streams of every export manager.
#[derive(Debug, Default)]
pub(crate) struct ExportState {
    /// The session of each stream.
    streams: HashMap<StreamKey, SessionId>,
    /// When each export session last had a frame, for idle stream pruning.
    last_frame: HashMap<SessionId, Instant>,
    /// Sessions made for one frame asked for while its stream was busy.
    throwaway: HashSet<SessionId>,
}

/// What the protocol needs from the compositor state beyond the capture protocols.
pub trait ExportHandler:
    CaptureHandler
    + GlobalDispatch<HyprlandToplevelExportManagerV1, CaptureGlobalData>
    + Dispatch<HyprlandToplevelExportManagerV1, ()>
    + Dispatch<HyprlandToplevelExportFrameV1, ExportFrameData>
{
    /// Whether streams light the sharing indicator (`[capture] indicator_previews`).
    fn export_counts_as_sharing(&self) -> bool;
}

/// User data of a `hyprland_toplevel_export_frame_v1`.
#[derive(Debug)]
pub struct ExportFrameData {
    /// The frame in [`CaptureState`]; `None` for a frame that failed as it was made.
    id: Option<FrameId>,
}

/// Creates the `hyprland_toplevel_export_manager_v1` global, shown to whom `policy` allows at
/// the time of asking.
pub fn create_global<D: ExportHandler>(dh: &DisplayHandle, policy: &Arc<PolicyCell>) {
    dh.create_global::<D, HyprlandToplevelExportManagerV1, _>(VERSION, CaptureGlobalData { policy: policy.clone() });
}

/// Whether frames offer dma-bufs: not with `SKARN_EXPORT_NO_DMABUF=1`.
pub(super) fn dmabuf_offered() -> bool {
    static NO_DMABUF: OnceLock<bool> = OnceLock::new();
    !*NO_DMABUF.get_or_init(|| std::env::var_os("SKARN_EXPORT_NO_DMABUF").is_some_and(|value| value == "1"))
}

impl ExportFrame for HyprlandToplevelExportFrameV1 {
    fn is_alive(&self) -> bool {
        Resource::is_alive(self)
    }

    fn flags(&self, flags: u32) {
        HyprlandToplevelExportFrameV1::flags(self, Flags::from_bits_truncate(flags));
    }

    fn damage(&self, x: u32, y: u32, width: u32, height: u32) {
        HyprlandToplevelExportFrameV1::damage(self, x, y, width, height);
    }

    fn ready(&self, tv_sec_hi: u32, tv_sec_lo: u32, tv_nsec: u32) {
        HyprlandToplevelExportFrameV1::ready(self, tv_sec_hi, tv_sec_lo, tv_nsec);
    }

    fn failed(&self) {
        HyprlandToplevelExportFrameV1::failed(self);
    }
}

/// Sends `constraints` to a new frame: a `buffer` per shm format, a `linux_dmabuf` per dma-buf
/// fourcc, `buffer_done`.
fn send_constraints(frame: &HyprlandToplevelExportFrameV1, constraints: &Constraints) {
    let (width, height) = (constraints.size.w as u32, constraints.size.h as u32);
    for format in &constraints.shm {
        frame.buffer(*format, width, height, width * 4);
    }
    if let Some(dmabuf) = &constraints.dmabuf {
        for (fourcc, _) in &dmabuf.formats {
            frame.linux_dmabuf(*fourcc as u32, width, height);
        }
    }
    frame.buffer_done();
}

/// Whether a buffer that does not fit is the client's mistake (a protocol error): everything
/// the frame's events told it. A dma-buf of an offered fourcc whose modifier or plane count the
/// renderer does not take is not (the protocol names no modifiers), nor is a buffer destroyed in
/// the meantime: those frames fail instead.
pub(super) fn is_client_error(mismatch: &Mismatch, constraints: &Constraints) -> bool {
    match mismatch {
        Mismatch::Destroyed | Mismatch::Planes(_) => false,
        Mismatch::DmabufFormat(format) => !constraints
            .dmabuf
            .as_ref()
            .is_some_and(|dmabuf| dmabuf.formats.iter().any(|(fourcc, _)| *fourcc == format.code)),
        _ => true,
    }
}

impl CaptureState {
    /// Whether the frame of `session` is not finished yet.
    fn export_busy(&self, session: SessionId) -> bool {
        let frame = self.sessions.get(&session).and_then(|session| session.frame);
        frame.is_some_and(|frame| {
            self.frames
                .get(&frame)
                .is_some_and(|record| record.state != FrameState::Finished)
        })
    }

    /// Opens a session for export frames of `key`, which shows `source`, with `constraints`.
    fn add_export_session(
        &mut self,
        key: &StreamKey,
        source: &CaptureSource,
        client: &Client,
        constraints: Constraints,
        counts_as_sharing: bool,
    ) -> SessionId {
        let id = SessionId(self.next_id());
        let source = source.clone();
        let kind = SessionKind::Image {
            paint_cursors: key.paint_cursors,
        };
        let session = Session::export(id, key.manager.clone(), client.clone(), source, kind, counts_as_sharing);
        self.add_session(session, Some(constraints));
        id
    }

    /// The session a new frame of `key`, which shows `source`, is drawn on: its stream's, or a
    /// throw-away one while the stream's last frame is not finished; `None` when the stream was
    /// stopped. A stream of another source under the same key (an output that was unplugged
    /// and came back under its name) is replaced.
    pub(super) fn export_session_for(
        &mut self,
        key: StreamKey,
        source: &CaptureSource,
        client: &Client,
        constraints: &Constraints,
        counts_as_sharing: bool,
    ) -> Option<SessionId> {
        let stream = self
            .export
            .streams
            .get(&key)
            .copied()
            .filter(|id| self.sessions.contains_key(id));
        if let Some(old) = stream.filter(|id| self.sessions[id].source != *source) {
            debug!(session = old.0, "export stream of a source that is gone replaced");
            self.remove_export_session(old);
        }
        let stream = stream.filter(|id| self.sessions.contains_key(id));
        let Some(stream) = stream else {
            let id = self.add_export_session(&key, source, client, constraints.clone(), counts_as_sharing);
            debug!(session = id.0, %source, "export stream opened");
            self.export.streams.insert(key, id);
            return Some(id);
        };
        if self.sessions[&stream].stopped {
            return None;
        }
        if self.export_busy(stream) {
            let id = self.add_export_session(&key, source, client, constraints.clone(), counts_as_sharing);
            debug!(session = id.0, stream = stream.0, "export frame while the stream is busy");
            self.export.throwaway.insert(id);
            return Some(id);
        }
        // The client never destroyed the stream's last frame: it is finished, and the stream
        // takes the next one.
        if let Some(session) = self.sessions.get_mut(&stream) {
            session.frame = None;
        }
        self.update_constraints(stream, Some(constraints.clone()));
        Some(stream)
    }

    /// Removes the export session `session` and what is kept for it.
    fn remove_export_session(&mut self, session: SessionId) {
        self.remove_session(session);
        self.export.last_frame.remove(&session);
        self.export.throwaway.remove(&session);
        self.export.streams.retain(|_, stream| *stream != session);
    }

    /// The export session `session` got a frame: it is not idle.
    pub(super) fn export_frame_added(&mut self, session: SessionId) {
        self.export.last_frame.insert(session, Instant::now());
    }

    /// The client destroyed the export frame `frame` (or went). As for ext frames: one being
    /// drawn is thrown away and its damage carried over. A throw-away session goes with its
    /// frame.
    pub(super) fn export_frame_destroyed(&mut self, frame: FrameId) {
        let session = self.frames.get(&frame).map(|record| record.session);
        self.remove_frame(frame);
        if let Some(session) = session.filter(|session| self.export.throwaway.contains(session)) {
            self.remove_export_session(session);
        }
    }

    /// The manager object `manager` is gone: every stream of it goes; frames outlive their
    /// sessions.
    pub(super) fn export_manager_destroyed(&mut self, manager: &ObjectId) {
        let owned: Vec<SessionId> = self
            .sessions
            .values()
            .filter(|session| matches!(&session.resource, SessionResource::Export { manager: of, .. } if of == manager))
            .map(|session| session.id)
            .collect();
        for session in owned {
            self.remove_export_session(session);
        }
    }
}

/// Answers `capture_toplevel_with_wlr_toplevel_handle`: the frame gets its constraints and waits
/// for `copy`, or fails at once.
fn open_frame<D: ExportHandler>(
    state: &mut D,
    client: &Client,
    manager: &HyprlandToplevelExportManagerV1,
    frame: New<HyprlandToplevelExportFrameV1>,
    handle: &ZwlrForeignToplevelHandleV1,
    paint_cursors: bool,
    data_init: &mut DataInit<'_, D>,
) {
    let identifier = handle
        .data::<FtmHandleData>()
        .filter(|data| !data.is_closed())
        .map(|data| data.identifier.clone());
    let allowed = state.capture_state().may_capture(client);
    let source = identifier.clone().map(CaptureSource::Toplevel);
    let kind = SessionKind::Image { paint_cursors };
    // `None` too when the window is no longer listed.
    let constraints = source
        .filter(|_| allowed)
        .and_then(|source| state.capture_constraints(&source, &kind));
    let (Some(identifier), Some(mut constraints)) = (identifier, constraints) else {
        debug!(client = ?client.id(), allowed, "toplevel export of a window that is gone, or not allowed");
        data_init.init(frame, ExportFrameData { id: None }).failed();
        return;
    };
    if !dmabuf_offered() {
        constraints.dmabuf = None;
    }
    let counts_as_sharing = state.export_counts_as_sharing();
    let capture = state.capture_state();
    let source = CaptureSource::Toplevel(identifier.clone());
    let key = StreamKey {
        manager: manager.id(),
        target: StreamTarget::Toplevel(identifier),
        paint_cursors,
    };
    let Some(session) = capture.export_session_for(key, &source, client, &constraints, counts_as_sharing) else {
        debug!(client = ?client.id(), "toplevel export on a stopped stream");
        data_init.init(frame, ExportFrameData { id: None }).failed();
        return;
    };
    let id = FrameId(capture.next_id());
    let resource = data_init.init(frame, ExportFrameData { id: Some(id) });
    send_constraints(&resource, &constraints);
    let added = capture.add_frame(id, FrameRecord::export(Box::new(resource), session, constraints));
    debug_assert!(added, "a stream takes a frame only when it has none unfinished");
    capture.export_frame_added(session);
}

/// Answers `copy`: checks the buffer against the frame's constraints and captures the frame.
fn copy_frame<D: ExportHandler>(
    state: &mut D,
    frame: &HyprlandToplevelExportFrameV1,
    id: FrameId,
    buffer: smithay::reexports::wayland_server::protocol::wl_buffer::WlBuffer,
    ignore_damage: bool,
) {
    let capture = state.capture_state();
    let Some(record) = capture.frames.get(&id) else {
        return;
    };
    if record.state != FrameState::Building {
        frame.post_error(
            hyprland_toplevel_export_frame_v1::Error::AlreadyUsed,
            "the frame was copied already",
        );
        return;
    }
    if let Some(constraints) = &record.constraints {
        if let Err(mismatch) = check_buffer(&buffer, constraints) {
            if is_client_error(&mismatch, constraints) {
                frame.post_error(
                    hyprland_toplevel_export_frame_v1::Error::InvalidBuffer,
                    format!("a buffer the frame did not offer: {mismatch}"),
                );
                return;
            }
        }
    }
    let session = record.session;
    if let Some(record) = capture.frames.get_mut(&id) {
        record.buffer = Some(buffer);
        record.ignore_damage = ignore_damage;
    }
    // A frame that ignores damage (a client's first) is drawn whole and at once, even if the
    // stream showed the window as it is already: its damage tracking starts over.
    if ignore_damage && capture.session(session).is_some_and(|session| session.delivered > 0) {
        capture.renders.remove(&session);
    }
    match capture.capture_frame(id) {
        Ok(Captured::Pending { session, urgent }) => state.capture_frame_pending(session, urgent || ignore_damage),
        Ok(Captured::Failed) => {}
        // Checked above.
        Err(_) => {}
    }
}

/// The capture pass's part: applies `[capture] indicator_previews` to the running streams of
/// windows (the previews; a wlr-screencopy stream shows an output, which is always sharing),
/// and removes the streams without a frame for [`IDLE_STREAM`] up to `now` and the throw-away
/// sessions whose frame ended. Returns at once without export sessions.
pub fn refresh<D: ExportHandler>(state: &mut D, now: Instant) {
    let counts_as_sharing = state.export_counts_as_sharing();
    let capture = state.capture_state();
    if !capture.sessions.values().any(Session::is_export) {
        capture.export = ExportState::default();
        return;
    }
    let previews = capture
        .sessions
        .values_mut()
        .filter(|session| session.is_export() && matches!(session.source, CaptureSource::Toplevel(_)));
    for session in previews {
        if session.counts_as_sharing != counts_as_sharing {
            session.counts_as_sharing = counts_as_sharing;
            if session.is_live() {
                capture.sessions_changed = true;
            }
        }
    }
    let ended: Vec<SessionId> = capture
        .export
        .throwaway
        .iter()
        .copied()
        .filter(|session| !capture.export_busy(*session))
        .collect();
    // A stopped stream stays until its manager goes: it never captures again.
    let idle: Vec<SessionId> = capture
        .export
        .streams
        .values()
        .copied()
        .filter(|session| capture.sessions.get(session).is_some_and(|session| !session.stopped))
        .filter(|session| !capture.export_busy(*session))
        .filter(|session| {
            let last = capture.export.last_frame.get(session);
            last.map_or(true, |last| now.saturating_duration_since(*last) >= IDLE_STREAM)
        })
        .collect();
    for session in ended.into_iter().chain(idle) {
        debug!(session = session.0, "export session removed");
        capture.remove_export_session(session);
    }
}

/*
 * hyprland_toplevel_export_manager_v1
 */

impl<D: ExportHandler> GlobalDispatch<HyprlandToplevelExportManagerV1, CaptureGlobalData, D> for CaptureState {
    fn bind(
        _state: &mut D,
        _dh: &DisplayHandle,
        client: &Client,
        resource: New<HyprlandToplevelExportManagerV1>,
        _global_data: &CaptureGlobalData,
        data_init: &mut DataInit<'_, D>,
    ) {
        data_init.init(resource, ());
        let program = client
            .get_data::<crate::client::ClientState>()
            .and_then(|state| state.program.as_deref());
        match client_class(client) {
            ClientClass::Portal => debug!(client = ?client.id(), "toplevel export manager bound by the portal"),
            class => info!(client = ?client.id(), program, ?class, "toplevel export manager bound"),
        }
    }

    fn can_view(client: Client, global_data: &CaptureGlobalData) -> bool {
        global_data.can_view(&client)
    }
}

impl<D: ExportHandler> Dispatch<HyprlandToplevelExportManagerV1, (), D> for CaptureState {
    fn request(
        state: &mut D,
        client: &Client,
        manager: &HyprlandToplevelExportManagerV1,
        request: hyprland_toplevel_export_manager_v1::Request,
        _data: &(),
        _dh: &DisplayHandle,
        data_init: &mut DataInit<'_, D>,
    ) {
        use hyprland_toplevel_export_manager_v1::Request;
        match request {
            Request::CaptureToplevelWithWlrToplevelHandle {
                frame,
                overlay_cursor,
                handle,
            } => open_frame(state, client, manager, frame, &handle, overlay_cursor != 0, data_init),
            // A Hyprland window address: Skarn has none (hyprland-toplevel-mapping is not served).
            Request::CaptureToplevel { frame, .. } => {
                debug!(client = ?client.id(), "toplevel export by a Hyprland window address");
                data_init.init(frame, ExportFrameData { id: None }).failed();
            }
            // Its streams go in `destroyed`, which a disconnect reaches as well.
            Request::Destroy => {}
            _ => {}
        }
    }

    /// Every stream of the manager goes; frames outlive their sessions.
    fn destroyed(state: &mut D, _client: ClientId, manager: &HyprlandToplevelExportManagerV1, _data: &()) {
        state.capture_state().export_manager_destroyed(&manager.id());
    }
}

/*
 * hyprland_toplevel_export_frame_v1
 */

impl<D: ExportHandler> Dispatch<HyprlandToplevelExportFrameV1, ExportFrameData, D> for CaptureState {
    fn request(
        state: &mut D,
        _client: &Client,
        frame: &HyprlandToplevelExportFrameV1,
        request: hyprland_toplevel_export_frame_v1::Request,
        data: &ExportFrameData,
        _dh: &DisplayHandle,
        _data_init: &mut DataInit<'_, D>,
    ) {
        match request {
            // A frame without an id was sent `failed`: there is nothing to copy.
            hyprland_toplevel_export_frame_v1::Request::Copy { buffer, ignore_damage } => {
                if let Some(id) = data.id {
                    copy_frame(state, frame, id, buffer, ignore_damage != 0);
                }
            }
            // Cleaned up in `destroyed`, which a disconnect reaches as well.
            hyprland_toplevel_export_frame_v1::Request::Destroy => {}
            _ => {}
        }
    }

    /// As for ext frames: one being drawn is thrown away and its damage carried over. A
    /// throw-away session goes with its frame.
    fn destroyed(state: &mut D, _client: ClientId, _frame: &HyprlandToplevelExportFrameV1, data: &ExportFrameData) {
        if let Some(id) = data.id {
            state.capture_state().export_frame_destroyed(id);
        }
    }
}

/// Delegates `hyprland_toplevel_export_v1` of a compositor state to [`CaptureState`]; the state
/// implements [`ExportHandler`].
#[macro_export]
macro_rules! delegate_hyprland_export {
    ($ty: ty) => {
        ::smithay::reexports::wayland_server::delegate_global_dispatch!($ty: [
            ::skarn_protocols::hyprland::toplevel_export::v1::server::hyprland_toplevel_export_manager_v1::HyprlandToplevelExportManagerV1: $crate::capture::policy::CaptureGlobalData
        ] => $crate::capture::CaptureState);
        ::smithay::reexports::wayland_server::delegate_dispatch!($ty: [
            ::skarn_protocols::hyprland::toplevel_export::v1::server::hyprland_toplevel_export_manager_v1::HyprlandToplevelExportManagerV1: ()
        ] => $crate::capture::CaptureState);
        ::smithay::reexports::wayland_server::delegate_dispatch!($ty: [
            ::skarn_protocols::hyprland::toplevel_export::v1::server::hyprland_toplevel_export_frame_v1::HyprlandToplevelExportFrameV1: $crate::capture::export::ExportFrameData
        ] => $crate::capture::CaptureState);
    };
}

impl ExportHandler for Skarn {
    fn export_counts_as_sharing(&self) -> bool {
        self.config.capture.indicator_previews
    }
}

crate::delegate_hyprland_export!(Skarn);
