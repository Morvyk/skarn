//! Screen capture: the protocols grim-style tools and xdg-desktop-portal-skarn capture outputs
//! and windows through (ext-foreign-toplevel-list-v1, ext-image-capture-source-v1 and
//! ext-image-copy-capture-v1).
//!
//! [`CaptureState`] owns all of it. Following the rule every subsystem keeps, it creates its
//! globals in [`CaptureState::new`] and implements their dispatch in this module, so
//! [`Skarn`] only holds the field.
//!
//! Who may see which global is [`policy`]'s business: the portal always captures, regular
//! clients as `[capture] clients` says, sandboxed clients, dialog clients and XWayland never.
//! The window list ([`toplevels`]) is shown to every client but sandboxed ones and XWayland.
//! What a capture shows is named by a capture source ([`source`]): an output, a window of that
//! list, or every output at once for the portal. Clients capture a source through
//! ext-image-copy-capture-v1 sessions ([`protocol`], [`session`]), into buffers of the size
//! [`geometry`] works out for it.
//!
//! # The capture pass
//!
//! Work that does not belong to one output's repaint runs in [`Skarn::capture_refresh`], once
//! per main-loop turn after the space and the focus were refreshed. Today that is syncing the
//! toplevel list, keeping the constraints of every capturing session in step with its source
//! (which stops the sessions of a source that went away), dropping what the renderer kept for
//! sessions that ended, and telling [`Skarn::on_capture_sessions_changed`] when the set of
//! sessions changed; window and workspace captures, cursor sessions and thumbnails join it
//! later. Event sites only mark what changed, so a burst of events costs one pass, and a pass
//! with nothing to do (a clean list, no session capturing) returns at once.
//!
//! # Rendering
//!
//! Captures are drawn, never copied from what the display scanned out, and are always 8-bit
//! sRGB, upright, at the source's native resolution ([`scene`]). An output is captured in its
//! own repaint, right after its frame was queued ([`Skarn::capture_after_output_render`]): a
//! pending frame of a session on that output is drawn when the output shows something the
//! session has not delivered yet ([`pipeline`]), straight into the client's dma-buf or through
//! a staging texture read back into its shm buffer, and is `ready` once the GPU is done with it
//! ([`render`]). The renderer answers frames through the API of [`session`]
//! ([`CaptureState::pending_frame`], [`CaptureState::frame_ready`],
//! [`CaptureState::frame_failed`]). Windows and the workspace are not captured yet: their frames
//! fail as a runtime error (`failed(unknown)`), which the client may retry.

pub mod geometry;
pub mod pipeline;
pub mod policy;
pub mod protocol;
pub mod render;
pub mod scene;
pub mod session;
pub mod source;
pub mod toplevels;

#[cfg(test)]
mod tests;

use std::{collections::HashMap, sync::Arc};

use smithay::{
    backend::{allocator::format::FormatSet, drm::DrmNode},
    desktop::Window,
    output::Output,
    reexports::{
        wayland_protocols::ext::image_copy_capture::v1::server::ext_image_copy_capture_frame_v1::FailureReason,
        wayland_server::{Client, DisplayHandle, Resource},
    },
    utils::{Logical, Rectangle},
};
use tracing::info;

use crate::state::Skarn;
use geometry::SourceGeometry;
use policy::{client_class, may_capture, CapturePolicy, PolicyCell};
use protocol::CaptureHandler;
use session::{
    Constraints, CursorSession, CursorSessionId, DmabufConstraints, FrameId, FrameRecord, Session, SessionId,
    SessionKind,
};
use toplevels::{ToplevelInfo, ToplevelTracker, ToplevelWindow};

// What `skarn_portal_manager_v1.create_workspace_source` calls; the portal protocol does not
// exist yet.
#[cfg_attr(not(test), allow(unused_imports))]
pub use source::{init_source, CaptureSource};

/// All screen capture state.
#[derive(Debug)]
pub struct CaptureState {
    /// `[capture] clients`, shared with the filters of the capture globals
    /// ([`policy::CaptureGlobalData`]).
    policy: Arc<PolicyCell>,
    /// ext-foreign-toplevel-list-v1 and the windows it lists.
    toplevels: ToplevelTracker,
    /// ext-image-copy-capture-v1 sessions: image sessions and the capture sessions of cursor
    /// sessions.
    sessions: HashMap<SessionId, Session>,
    /// Their frames. A frame outlives its session, and one the client destroyed while it was
    /// rendered stays until the renderer is done with it.
    frames: HashMap<FrameId, FrameRecord>,
    /// Cursor sessions.
    cursor_sessions: HashMap<CursorSessionId, CursorSession>,
    /// The last id given to a session, frame or cursor session.
    last_id: u64,
    /// The set of image sessions changed since the handler was last told.
    sessions_changed: bool,
    /// Where captures may be dma-bufs and in which layouts: the renderer's device and render
    /// formats. `None` offers shm only.
    render_device: Option<Arc<DmabufConstraints>>,
    /// What the capture renderer keeps per session between frames: its damage tracking and,
    /// for shm buffers, a staging texture.
    renders: HashMap<SessionId, render::SessionRender>,
    /// Captures the GPU is still drawing.
    in_flight: HashMap<render::InFlightId, render::InFlight>,
}

impl CaptureState {
    /// Creates the capture state and its globals under `policy`.
    pub fn new(dh: &DisplayHandle, policy: CapturePolicy) -> Self {
        let policy = Arc::new(PolicyCell::new(policy));
        let toplevels = ToplevelTracker::new(dh);
        source::create_globals::<Skarn>(dh, &policy);
        protocol::create_global::<Skarn>(dh, &policy);
        CaptureState {
            policy,
            toplevels,
            sessions: HashMap::new(),
            frames: HashMap::new(),
            cursor_sessions: HashMap::new(),
            last_id: 0,
            sessions_changed: false,
            render_device: None,
            renders: HashMap::new(),
            in_flight: HashMap::new(),
        }
    }

    /// The current `[capture] clients` policy.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn policy(&self) -> CapturePolicy {
        self.policy.get()
    }

    /// Applies `[capture] clients` (at startup and on every config reload). The globals ask
    /// the shared cell on every announcement and bind, so new binds follow the policy at once.
    /// The sessions of clients that may no longer capture are stopped: hiding the globals alone
    /// would leave a client that bound them before capturing.
    pub fn set_policy(&mut self, policy: CapturePolicy) {
        if self.policy.get() == policy {
            return;
        }
        self.policy.set(policy);
        info!(clients = policy.as_str(), "screen capture policy set");

        let revoked: Vec<SessionId> = self
            .sessions
            .values()
            .filter(|session| !session.stopped)
            .filter(|session| !session.resource.client().is_some_and(|client| self.may_capture(&client)))
            .map(|session| session.id)
            .collect();
        if !revoked.is_empty() {
            info!(sessions = revoked.len(), "capture sessions of clients that may no longer capture stopped");
        }
        for session in revoked {
            self.stop_session(session);
        }
    }

    /// Whether `client` may capture under the current policy.
    fn may_capture(&self, client: &Client) -> bool {
        may_capture(client_class(client), self.policy.get())
    }

    /// The renderer on `node` renders into `formats`: image sessions offer dma-bufs on that node
    /// in those formats (the capturing ones from the next capture pass on).
    pub fn set_render_device(&mut self, node: DrmNode, formats: &FormatSet) {
        self.render_device = DmabufConstraints::new(node.dev_id(), formats).map(Arc::new);
    }

    /// `output` is about to go away: the sessions capturing it stop (their pending frames fail
    /// with `stopped`) and what the renderer kept for them goes. A frame the GPU is still
    /// drawing for one of them finishes without being delivered.
    pub fn output_removed(&mut self, output: &Output) {
        for session in self.output_sessions(output) {
            self.stop_session(session);
            self.renders.remove(&session);
        }
    }

    /// The image sessions that capture `output`.
    fn output_sessions(&self, output: &Output) -> Vec<SessionId> {
        self.sessions
            .values()
            .filter(|session| session.is_live())
            .filter(|session| matches!(&session.source, CaptureSource::Output(source) if source == output))
            .map(|session| session.id)
            .collect()
    }

    /// Drops what the renderer kept for sessions that stopped or were destroyed (a staging
    /// texture of an shm session is a whole frame of video memory).
    fn prune_renders(&mut self) {
        let sessions = &self.sessions;
        self.renders
            .retain(|session, _| sessions.get(session).is_some_and(Session::is_live));
    }

    /// Every listed toplevel, in the order they were listed (the picker sorts for itself).
    // Read by the picker, which does not exist yet.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn toplevels(&self) -> impl Iterator<Item = ToplevelInfo<'_>> + '_ {
        self.toplevels.iter()
    }

    /// The listed toplevel with `identifier` (as the list sent it to clients).
    pub fn toplevel(&self, identifier: &str) -> Option<ToplevelInfo<'_>> {
        self.toplevels.get(identifier)
    }

    /// Something about the windows changed (one was mapped or closed, a title or app id
    /// changed): the toplevel list is synced in the next capture pass.
    pub fn toplevels_changed(&mut self) {
        self.toplevels.mark_dirty();
    }

    /// The root surface of `window` committed. Marks the list dirty only when the commit may
    /// have changed whether the window is listed (its first buffer, or a null buffer that
    /// unmapped it), so the commits of a window that draws do not cost a sync each.
    pub fn toplevel_committed(&mut self, window: &Window) {
        if self.toplevels.contains(window) != window.listing().listed() {
            self.toplevels.mark_dirty();
        }
    }
}

impl Skarn {
    /// The capture pass, run once per main-loop turn after `refresh_focus` (see the module
    /// documentation). Returns at once when nothing changed and no session captures.
    pub fn capture_refresh(&mut self) {
        if self.capture.toplevels.is_dirty() {
            let windows = self
                .space
                .elements()
                .chain(self.minimized.iter().map(|minimized| &minimized.window));
            self.capture.toplevels.sync(windows);
        }
        if self.capture.has_live_sessions() {
            // After the list was synced, so a window that closed stops its sessions in this pass.
            protocol::refresh_constraints(self);
        }
        if !self.capture.renders.is_empty() {
            self.capture.prune_renders();
        }
        protocol::report_session_changes(self);
    }

    /// How `source` is captured right now; `None` when it is gone, or for the workspace, which
    /// cannot be captured yet.
    fn capture_geometry(&self, source: &CaptureSource) -> Option<SourceGeometry> {
        match source {
            CaptureSource::Output(output) => {
                // A source holds its output weakly, but something else may keep an unplugged
                // output alive: what counts is whether the space still shows it.
                let output = output.upgrade()?;
                let location = self.space.output_geometry(&output)?.loc;
                let mode = output.current_mode()?;
                let scale = output.current_scale().fractional_scale();
                Some(SourceGeometry::output(location, mode.size, output.current_transform(), scale))
            }
            CaptureSource::Toplevel(identifier) => {
                let window = self.capture.toplevel(identifier)?.window;
                let geometry = self.space.element_geometry(window).or_else(|| {
                    let minimized = self.minimized.iter().find(|minimized| minimized.window == *window)?;
                    Some(Rectangle::new(minimized.location, window.geometry().size))
                })?;
                Some(SourceGeometry::toplevel(geometry, self.capture_scale(geometry)))
            }
            CaptureSource::Workspace | CaptureSource::Invalid => None,
        }
    }

    /// The scale a window with `geometry` (global, logical) is captured at: that of the output
    /// showing most of it, else the first output's (a minimized window is on none).
    fn capture_scale(&self, geometry: Rectangle<i32, Logical>) -> f64 {
        let shown = |output: &Output| {
            let area = self.space.output_geometry(output).and_then(|area| area.intersection(geometry));
            area.map_or(0, |area| i64::from(area.size.w) * i64::from(area.size.h))
        };
        let largest = self.space.outputs().filter(|output| shown(output) > 0).max_by_key(|output| shown(output));
        largest
            .or_else(|| self.space.outputs().next())
            .map_or(1.0, |output| output.current_scale().fractional_scale())
    }
}

impl CaptureHandler for Skarn {
    fn capture_state(&mut self) -> &mut CaptureState {
        &mut self.capture
    }

    fn capture_constraints(&mut self, source: &CaptureSource, kind: &SessionKind) -> Option<Constraints> {
        // Cursor capture does not exist yet; image sessions only.
        let SessionKind::Image { .. } = kind else {
            return None;
        };
        let geometry = self.capture_geometry(source)?;
        // The primary renderer's device and formats, registered when the GPU was added.
        Some(Constraints::image(geometry.buffer_size(), self.capture.render_device.clone()))
    }

    fn capture_frame_pending(&mut self, session: SessionId, urgent: bool) {
        let source = self.capture.session(session).map(|session| session.source.clone());
        match source {
            // Drawn in the output's next repaint; an urgent frame asks for that repaint now,
            // the others wait until something on the output changes.
            Some(CaptureSource::Output(output)) => {
                if let Some(output) = output.upgrade().filter(|_| urgent) {
                    self.schedule_repaint_output(&output);
                }
            }
            // Windows and the workspace are not captured yet: a runtime error the client may
            // retry.
            _ => {
                if let Some(pending) = self.capture.pending_frame(session) {
                    self.capture.frame_failed(pending.frame, FailureReason::Unknown);
                }
            }
        }
    }

    fn capture_sessions_changed(&mut self) {
        self.on_capture_sessions_changed();
    }
}

#[cfg(test)]
mod state_tests {
    use smithay::reexports::wayland_server::Display;

    use super::*;

    #[test]
    fn set_policy_updates_the_shared_cell() {
        let display = Display::<Skarn>::new().unwrap();
        let mut capture = CaptureState::new(&display.handle(), CapturePolicy::default());
        let shared = capture.policy.clone();
        assert_eq!(capture.policy(), CapturePolicy::Unsandboxed);
        capture.set_policy(CapturePolicy::Portal);
        assert_eq!(capture.policy(), CapturePolicy::Portal);
        assert_eq!(shared.get(), CapturePolicy::Portal, "the globals see the new policy");
        // Idempotent: applying the same config again changes nothing.
        capture.set_policy(CapturePolicy::Portal);
        assert_eq!(shared.get(), CapturePolicy::Portal);
    }

    #[test]
    fn toplevel_changes_wait_for_the_capture_pass() {
        let display = Display::<Skarn>::new().unwrap();
        let mut capture = CaptureState::new(&display.handle(), CapturePolicy::default());
        assert!(!capture.toplevels.is_dirty());
        capture.toplevels_changed();
        assert!(capture.toplevels.is_dirty(), "synced by the next capture pass");
        capture.toplevels.sync(std::iter::empty());
        assert!(!capture.toplevels.is_dirty());
        assert!(capture.toplevels().next().is_none());
        assert!(capture.toplevel("0123456789abcdefghijABCDEFGHIJ01").is_none());
    }

    #[test]
    fn a_new_state_captures_nothing() {
        let display = Display::<Skarn>::new().unwrap();
        let mut capture = CaptureState::new(&display.handle(), CapturePolicy::default());
        assert_eq!(capture.active_sessions(), 0);
        assert!(!capture.has_live_sessions(), "the capture pass has nothing to do");
        assert!(!capture.take_sessions_changed());
    }
}
