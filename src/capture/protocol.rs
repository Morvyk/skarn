//! ext-image-copy-capture-v1: capture sessions, frames and cursor sessions.
//!
//! A client opens a session on a capture source ([`super::source`]) with `create_session`. The
//! session answers with its buffer constraints (`buffer_size`, the shm formats, the dma-buf
//! device and formats, `done`), and again whenever they change. The client then creates a frame,
//! attaches a buffer that fits, reports the damage it did to that buffer, and sends `capture`;
//! the frame ends `ready` (after `transform`, `damage` and `presentation_time`) or `failed`.
//! What happens to sessions and frames in between is [`super::session`]'s business; this module
//! speaks the protocol and checks the client's side of it, raising every error the protocol
//! defines:
//!
//! | Request                                        | When                                  | Error                   |
//! |------------------------------------------------|---------------------------------------|-------------------------|
//! | manager `create_session`                       | unknown `options` bits                | `invalid_option`        |
//! | session `create_frame`                         | the session has a frame already       | `duplicate_frame`       |
//! | frame `attach_buffer`, `damage_buffer`, `capture` | after `capture`                    | `already_captured`      |
//! | frame `damage_buffer`                          | `x` or `y` < 0, `width` or `height` ≤ 0 | `invalid_buffer_damage` |
//! | frame `capture`                                | no buffer attached                    | `no_buffer`             |
//! | cursor session `get_capture_session`           | sent twice                            | `duplicate_session`     |
//!
//! A session whose source is gone ([`CaptureSource::Invalid`], an unplugged output, a closed
//! window) or whose client may not capture sends `stopped` instead of constraints, and never
//! captures. What a source's constraints are, and whether it still exists, is the compositor's
//! to say ([`CaptureHandler::capture_constraints`]): it is asked when a session opens and in
//! every capture pass ([`refresh_constraints`]), so a mode, scale or layout change sends new
//! constraints and a source that went away stops its sessions.
//!
//! # Who sees the manager
//!
//! The manager is a capture global like the source managers ([`CaptureGlobalData`]): the portal
//! always sees it, regular clients under `[capture] clients = "unsandboxed"`, sandboxed clients,
//! dialog clients and XWayland never. Every bind by a client other than the portal is logged
//! (with the program behind it), as that is a program able to read the screen without asking.
//! The policy is also checked when a session opens and whenever it changes (sessions of clients
//! that may no longer capture are stopped, see [`CaptureState::set_policy`]), so a client that
//! bound the manager before a reload to `clients = "portal"` captures nothing afterwards.
//!
//! # Cursor sessions
//!
//! `create_pointer_cursor_session` opens a cursor session on a source ([`super::cursor`]): one
//! seat, so any `wl_pointer` names the pointer. It reports the pointer from the next capture pass
//! on ([`super::cursor::refresh_cursors`]), unless its source is invalid or its client may not
//! capture: then it never reports anything. `get_capture_session` hands out its capture session,
//! opened like an image session, with the constraints the compositor gives the pointer's image
//! ([`SessionKind::Cursor`]); sent twice it raises `duplicate_session`. Destroying the cursor
//! session stops its capture session, which has no pointer to show any more.
//!
//! # The compositor's side
//!
//! The dispatch is generic over the compositor state through [`CaptureHandler`], the way Smithay
//! writes its protocols, so the in-process harness (`src/capture/tests.rs`) drives it with a fake
//! compositor. [`crate::delegate_capture!`] delegates the capture globals (this protocol and the
//! source managers) of a state to [`CaptureState`].
//!
//! The handler hears about four things: the constraints of a source, the pointer over a source
//! (for cursor sessions), a frame that became pending (for the renderer to draw), and a change
//! in the set of image sessions (the sharing indicator shows it). Sessions change inside requests
//! (created, destroyed) and outside them (stopped by a policy change, [`CaptureState::stop_all`]
//! or a source going away); all of it is reported by [`report_session_changes`], which Skarn
//! calls in every capture pass, once per main-loop turn. Not at once inside the request: a
//! client that replaces a session (the portal restarting a capture destroys the session and
//! creates another in one flush) would otherwise be reported with none for a moment, and the
//! indicator would go and wait its delay again, for as long as a shared window is resized.

use std::sync::Arc;

use smithay::{
    reexports::{
        wayland_protocols::ext::image_copy_capture::v1::server::{
            ext_image_copy_capture_cursor_session_v1::{self, ExtImageCopyCaptureCursorSessionV1},
            ext_image_copy_capture_frame_v1::{self, ExtImageCopyCaptureFrameV1},
            ext_image_copy_capture_manager_v1::{self, ExtImageCopyCaptureManagerV1, Options},
            ext_image_copy_capture_session_v1::{self, ExtImageCopyCaptureSessionV1},
        },
        wayland_server::{
            backend::ClientId, Client, DataInit, Dispatch, DisplayHandle, GlobalDispatch, New, Resource, WEnum,
        },
    },
    utils::Rectangle,
};
use tracing::{debug, info};

use super::{
    cursor::{CursorSession, CursorView},
    policy::{client_class, CaptureGlobalData, ClientClass, PolicyCell},
    session::{
        Captured, Constraints, CursorSessionId, FrameId, FrameMisuse, FrameRecord, Session, SessionId, SessionKind,
    },
    source::{CaptureSource, CaptureSourceDispatch},
    CaptureState,
};
use crate::{client::ClientState, state::Skarn};

/// Version of `ext_image_copy_capture_manager_v1` (the only one there is).
const VERSION: u32 = 1;

/// What the capture protocols need from the compositor state.
pub trait CaptureHandler:
    CaptureSourceDispatch
    + GlobalDispatch<ExtImageCopyCaptureManagerV1, CaptureGlobalData>
    + Dispatch<ExtImageCopyCaptureManagerV1, ()>
    + Dispatch<ExtImageCopyCaptureSessionV1, SessionData>
    + Dispatch<ExtImageCopyCaptureFrameV1, FrameData>
    + Dispatch<ExtImageCopyCaptureCursorSessionV1, CursorSessionData>
    + 'static
{
    /// The capture state.
    fn capture_state(&mut self) -> &mut CaptureState;

    /// The constraints of `source` for a session of `kind` right now; `None` when the source is
    /// gone (its sessions stop). Never asked for [`CaptureSource::Invalid`]. For the capture
    /// session of a cursor session they describe the pointer's image at the source's scale.
    fn capture_constraints(&mut self, source: &CaptureSource, kind: &SessionKind) -> Option<Constraints>;

    /// The pointer over `source` right now, as its cursor sessions report it; `None` when the
    /// source is gone (its cursor sessions end). Never asked for [`CaptureSource::Invalid`].
    fn capture_cursor(&mut self, source: &CaptureSource) -> Option<CursorView>;

    /// A frame of `session` was captured and waits for the renderer
    /// ([`CaptureState::pending_frame`]). `urgent`: produce it even if the source does not change
    /// (the session's first frame, or the source changed while no frame was pending); otherwise
    /// the renderer may wait for the source to change.
    fn capture_frame_pending(&mut self, session: SessionId, urgent: bool);

    /// An image session was created, stopped or destroyed (cursor sessions and their capture
    /// sessions do not count).
    fn capture_sessions_changed(&mut self) {}
}

/// User data of an `ext_image_copy_capture_session_v1`.
#[derive(Debug)]
pub struct SessionData {
    /// The session in [`CaptureState`]; none there after a protocol error on its creation.
    pub id: SessionId,
}

/// User data of an `ext_image_copy_capture_frame_v1`.
#[derive(Debug)]
pub struct FrameData {
    /// The frame in [`CaptureState`].
    pub id: FrameId,
}

/// User data of an `ext_image_copy_capture_cursor_session_v1`.
#[derive(Debug)]
pub struct CursorSessionData {
    /// The cursor session in [`CaptureState`].
    pub id: CursorSessionId,
}

/// Creates the `ext_image_copy_capture_manager_v1` global, shown to whom `policy` allows at the
/// time of asking.
pub fn create_global<D: CaptureHandler>(dh: &DisplayHandle, policy: &Arc<PolicyCell>) {
    dh.create_global::<D, ExtImageCopyCaptureManagerV1, _>(VERSION, CaptureGlobalData { policy: policy.clone() });
}

/// Asks the compositor for the constraints of every session that still captures, image sessions
/// and the capture sessions of cursor sessions: new ones are sent, and a session whose source is
/// gone stops. Skarn runs it in every capture pass while sessions capture.
pub fn refresh_constraints<D: CaptureHandler>(state: &mut D) {
    let live: Vec<(SessionId, CaptureSource, SessionKind)> = state
        .capture_state()
        .sessions
        .values()
        .filter(|session| !session.stopped)
        .map(|session| (session.id, session.source.clone(), session.kind))
        .collect();
    for (session, source, kind) in live {
        let constraints = state.capture_constraints(&source, &kind);
        state.capture_state().update_constraints(session, constraints);
    }
}

/// Tells the handler if the set of image sessions changed since it was last told
/// ([`CaptureHandler::capture_sessions_changed`]).
pub fn report_session_changes<D: CaptureHandler>(state: &mut D) {
    if state.capture_state().take_sessions_changed() {
        state.capture_sessions_changed();
    }
}

/// Opens `session`, which `client` just created: with its constraints, or stopped at once when
/// its source is gone, the client may not capture (any more) or the user stopped sharing its
/// source object ([`CaptureState::stop_holds`]). The handler hears of it with
/// the capture pass.
fn open_session<D: CaptureHandler>(state: &mut D, client: &Client, session: Session) {
    let allowed = state.capture_state().may_capture(client);
    let held = session.origin.as_ref().is_some_and(|origin| state.capture_state().stop_holds(origin));
    let constraints = match &session.source {
        CaptureSource::Invalid => None,
        _ if !allowed || held => None,
        source => state.capture_constraints(source, &session.kind),
    };
    debug!(
        client = ?client.id(),
        session = session.id.0,
        source = %session.source,
        kind = ?session.kind,
        allowed,
        held,
        stopped = constraints.is_none(),
        "capture session created"
    );
    state.capture_state().add_session(session, constraints);
}

/*
 * ext_image_copy_capture_manager_v1
 */

impl<D: CaptureHandler> GlobalDispatch<ExtImageCopyCaptureManagerV1, CaptureGlobalData, D> for CaptureState {
    fn bind(
        _state: &mut D,
        _dh: &DisplayHandle,
        client: &Client,
        resource: New<ExtImageCopyCaptureManagerV1>,
        _global_data: &CaptureGlobalData,
        data_init: &mut DataInit<'_, D>,
    ) {
        data_init.init(resource, ());
        // Anything but the portal can read the screen without the picker asking the user: worth
        // a line in the log whenever it happens.
        let program = client.get_data::<ClientState>().and_then(|state| state.program.as_deref());
        match client_class(client) {
            ClientClass::Portal => debug!(client = ?client.id(), "screen capture manager bound by the portal"),
            class => info!(
                client = ?client.id(),
                program,
                ?class,
                "screen capture manager bound by a client other than the portal"
            ),
        }
    }

    fn can_view(client: Client, global_data: &CaptureGlobalData) -> bool {
        global_data.can_view(&client)
    }
}

impl<D: CaptureHandler> Dispatch<ExtImageCopyCaptureManagerV1, (), D> for CaptureState {
    fn request(
        state: &mut D,
        client: &Client,
        manager: &ExtImageCopyCaptureManagerV1,
        request: ext_image_copy_capture_manager_v1::Request,
        _data: &(),
        _dh: &DisplayHandle,
        data_init: &mut DataInit<'_, D>,
    ) {
        match request {
            ext_image_copy_capture_manager_v1::Request::CreateSession { session, source, options } => {
                let id = SessionId(state.capture_state().next_id());
                let resource = data_init.init(session, SessionData { id });
                let paint_cursors = match options {
                    WEnum::Value(options) => options.contains(Options::PaintCursors),
                    WEnum::Unknown(bits) => {
                        // The new object stays out of the capture state: the client is gone.
                        manager.post_error(
                            ext_image_copy_capture_manager_v1::Error::InvalidOption,
                            format!("unknown options {bits:#x}"),
                        );
                        return;
                    }
                };
                // An object that is not one of Skarn's sources is as good as an inert one.
                let origin = source;
                let source = CaptureSource::from_resource(&origin).unwrap_or(CaptureSource::Invalid);
                let session = Session::new(id, resource, source, origin, SessionKind::Image { paint_cursors });
                open_session(state, client, session);
            }
            ext_image_copy_capture_manager_v1::Request::CreatePointerCursorSession { session, source, pointer: _ } => {
                // One seat, so any wl_pointer names the pointer.
                let capture = state.capture_state();
                let id = CursorSessionId(capture.next_id());
                let resource = data_init.init(session, CursorSessionData { id });
                let origin = source;
                let source = CaptureSource::from_resource(&origin).unwrap_or(CaptureSource::Invalid);
                // Like a session on a gone source, of a client that may not capture or on a
                // source object the user stopped sharing: it never reports the pointer.
                let allowed = capture.may_capture(client);
                let held = capture.stop_holds(&origin);
                let ended = matches!(source, CaptureSource::Invalid) || !allowed || held;
                debug!(client = ?client.id(), cursor_session = id.0, %source, allowed, held, ended, "cursor session created");
                capture
                    .cursor_sessions
                    .insert(id, CursorSession::new(resource, source, origin, ended));
            }
            // The sessions it made stay.
            ext_image_copy_capture_manager_v1::Request::Destroy => {}
            _ => {}
        }
    }
}

/*
 * ext_image_copy_capture_session_v1
 */

impl<D: CaptureHandler> Dispatch<ExtImageCopyCaptureSessionV1, SessionData, D> for CaptureState {
    fn request(
        state: &mut D,
        _client: &Client,
        session: &ExtImageCopyCaptureSessionV1,
        request: ext_image_copy_capture_session_v1::Request,
        data: &SessionData,
        _dh: &DisplayHandle,
        data_init: &mut DataInit<'_, D>,
    ) {
        match request {
            ext_image_copy_capture_session_v1::Request::CreateFrame { frame } => {
                let capture = state.capture_state();
                let id = FrameId(capture.next_id());
                let resource = data_init.init(frame, FrameData { id });
                if !capture.add_frame(id, FrameRecord::new(resource, data.id)) {
                    session.post_error(
                        ext_image_copy_capture_session_v1::Error::DuplicateFrame,
                        "the session has a frame already",
                    );
                }
            }
            // Cleaned up in `destroyed`, which a disconnect reaches as well.
            ext_image_copy_capture_session_v1::Request::Destroy => {}
            _ => {}
        }
    }

    /// The handler hears of it with the capture pass, which nets it out against a session the
    /// client created in the same turn.
    fn destroyed(state: &mut D, _client: ClientId, _session: &ExtImageCopyCaptureSessionV1, data: &SessionData) {
        state.capture_state().remove_session(data.id);
    }
}

/*
 * ext_image_copy_capture_frame_v1
 */

impl<D: CaptureHandler> Dispatch<ExtImageCopyCaptureFrameV1, FrameData, D> for CaptureState {
    fn request(
        state: &mut D,
        _client: &Client,
        frame: &ExtImageCopyCaptureFrameV1,
        request: ext_image_copy_capture_frame_v1::Request,
        data: &FrameData,
        _dh: &DisplayHandle,
        _data_init: &mut DataInit<'_, D>,
    ) {
        let result = match request {
            ext_image_copy_capture_frame_v1::Request::AttachBuffer { buffer } => {
                state.capture_state().attach_buffer(data.id, buffer)
            }
            ext_image_copy_capture_frame_v1::Request::DamageBuffer { x, y, width, height } => {
                if x < 0 || y < 0 || width <= 0 || height <= 0 {
                    frame.post_error(
                        ext_image_copy_capture_frame_v1::Error::InvalidBufferDamage,
                        format!("invalid damage {x},{y} {width}x{height}"),
                    );
                    return;
                }
                let damage = Rectangle::new((x, y).into(), (width, height).into());
                state.capture_state().damage_buffer(data.id, damage)
            }
            ext_image_copy_capture_frame_v1::Request::Capture => match state.capture_state().capture_frame(data.id) {
                Ok(Captured::Pending { session, urgent }) => {
                    state.capture_frame_pending(session, urgent);
                    Ok(())
                }
                Ok(Captured::Failed) => Ok(()),
                Err(misuse) => Err(misuse),
            },
            // Cleaned up in `destroyed`, which a disconnect reaches as well.
            ext_image_copy_capture_frame_v1::Request::Destroy => Ok(()),
            _ => Ok(()),
        };
        match result {
            Ok(()) => {}
            Err(FrameMisuse::AlreadyCaptured) => frame.post_error(
                ext_image_copy_capture_frame_v1::Error::AlreadyCaptured,
                "the frame was captured already",
            ),
            Err(FrameMisuse::NoBuffer) => frame.post_error(
                ext_image_copy_capture_frame_v1::Error::NoBuffer,
                "capture without a buffer attached",
            ),
        }
    }

    fn destroyed(state: &mut D, _client: ClientId, _frame: &ExtImageCopyCaptureFrameV1, data: &FrameData) {
        state.capture_state().remove_frame(data.id);
    }
}

/*
 * ext_image_copy_capture_cursor_session_v1
 */

impl<D: CaptureHandler> Dispatch<ExtImageCopyCaptureCursorSessionV1, CursorSessionData, D> for CaptureState {
    fn request(
        state: &mut D,
        client: &Client,
        cursor_session: &ExtImageCopyCaptureCursorSessionV1,
        request: ext_image_copy_capture_cursor_session_v1::Request,
        data: &CursorSessionData,
        _dh: &DisplayHandle,
        data_init: &mut DataInit<'_, D>,
    ) {
        match request {
            ext_image_copy_capture_cursor_session_v1::Request::GetCaptureSession { session } => {
                let capture = state.capture_state();
                let id = SessionId(capture.next_id());
                let resource = data_init.init(session, SessionData { id });
                let Some(cursor) = capture.cursor_sessions.get_mut(&data.id) else {
                    return;
                };
                if cursor.capture_session.is_some() {
                    cursor_session.post_error(
                        ext_image_copy_capture_cursor_session_v1::Error::DuplicateSession,
                        "the cursor session has a capture session already",
                    );
                    return;
                }
                cursor.capture_session = Some(id);
                let ended = cursor.ended;
                let (source, origin) = (cursor.source.clone(), cursor.origin.clone());
                let session = Session::new(id, resource, source, origin, SessionKind::Cursor(data.id));
                if ended {
                    // The cursor session reports nothing any more: neither does its capture
                    // session.
                    debug!(client = ?client.id(), session = id.0, "capture session of an ended cursor session");
                    capture.add_session(session, None);
                } else {
                    open_session(state, client, session);
                }
            }
            // Cleaned up in `destroyed`, which a disconnect reaches as well.
            ext_image_copy_capture_cursor_session_v1::Request::Destroy => {}
            _ => {}
        }
    }

    fn destroyed(
        state: &mut D,
        _client: ClientId,
        _cursor_session: &ExtImageCopyCaptureCursorSessionV1,
        data: &CursorSessionData,
    ) {
        // Its capture session has no pointer to show any more: stopped (a client that
        // disconnected destroys that too).
        let capture = state.capture_state();
        let removed = capture.cursor_sessions.remove(&data.id);
        if let Some(session) = removed.and_then(|cursor| cursor.capture_session) {
            capture.stop_session(session);
        }
    }
}

/// Delegates the dispatch of every capture global of a compositor state to [`CaptureState`]:
/// ext-image-copy-capture-v1 and the capture source managers
/// ([`crate::delegate_capture_sources!`]). The state implements [`CaptureHandler`].
#[macro_export]
macro_rules! delegate_capture {
    ($ty: ty) => {
        $crate::delegate_capture_sources!($ty);
        ::smithay::reexports::wayland_server::delegate_global_dispatch!($ty: [
            ::smithay::reexports::wayland_protocols::ext::image_copy_capture::v1::server::ext_image_copy_capture_manager_v1::ExtImageCopyCaptureManagerV1: $crate::capture::policy::CaptureGlobalData
        ] => $crate::capture::CaptureState);
        ::smithay::reexports::wayland_server::delegate_dispatch!($ty: [
            ::smithay::reexports::wayland_protocols::ext::image_copy_capture::v1::server::ext_image_copy_capture_manager_v1::ExtImageCopyCaptureManagerV1: ()
        ] => $crate::capture::CaptureState);
        ::smithay::reexports::wayland_server::delegate_dispatch!($ty: [
            ::smithay::reexports::wayland_protocols::ext::image_copy_capture::v1::server::ext_image_copy_capture_session_v1::ExtImageCopyCaptureSessionV1: $crate::capture::protocol::SessionData
        ] => $crate::capture::CaptureState);
        ::smithay::reexports::wayland_server::delegate_dispatch!($ty: [
            ::smithay::reexports::wayland_protocols::ext::image_copy_capture::v1::server::ext_image_copy_capture_frame_v1::ExtImageCopyCaptureFrameV1: $crate::capture::protocol::FrameData
        ] => $crate::capture::CaptureState);
        ::smithay::reexports::wayland_server::delegate_dispatch!($ty: [
            ::smithay::reexports::wayland_protocols::ext::image_copy_capture::v1::server::ext_image_copy_capture_cursor_session_v1::ExtImageCopyCaptureCursorSessionV1: $crate::capture::protocol::CursorSessionData
        ] => $crate::capture::CaptureState);
    };
}

crate::delegate_capture!(Skarn);
