//! Screen capture: the protocols grim-style tools and xdg-desktop-portal-skarn capture outputs
//! and windows through (ext-foreign-toplevel-list-v1, ext-image-capture-source-v1 and
//! ext-image-copy-capture-v1), the window previews of panels (hyprland-toplevel-export-v1,
//! [`export`]), and the older protocol many tools still speak (wlr-screencopy-unstable-v1,
//! [`screencopy`]).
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
//! per main-loop turn after the space and the focus were refreshed: syncing the toplevel list,
//! keeping the constraints of every capturing session in step with its source (which stops the
//! sessions of a source that went away, a closed window's for instance), telling cursor sessions
//! where the pointer is, dropping what the renderer kept for sessions that ended, drawing the
//! frames of window, all-outputs and cursor captures, drawing the thumbnails whose source changed,
//! and telling [`Skarn::on_capture_sessions_changed`] when the set of sessions changed. Event
//! sites only mark what changed, so a burst of events costs one pass, and a pass with nothing to
//! do (a clean list, no session capturing, no thumbnail due) returns at once.
//!
//! # Windows
//!
//! A window is captured at the scale of the output the display shows it on
//! ([`geometry::toplevel_scale`]), within the longest image the renderer draws. Its sessions do
//! not follow every step of a resize: their buffer size changes once the window's has settled
//! ([`geometry::ResizeDebounce`]), and until then the window is letterboxed into the buffers
//! they have. Every window with a session keeps that state here, keyed by its identifier.
//!
//! # The all-outputs source
//!
//! The portal's "All monitors" is the all-outputs source: every output in the global layout, in
//! their bounding box, at the largest output scale (lowered so that no side exceeds 8192 pixels,
//! [`geometry::ALL_OUTPUTS_MAX_SIDE`]), with opaque black where no output is. It is composed of a
//! mirror of each output ([`views`]), so that every part of it shows exactly what one screen
//! shows. Its sessions get new constraints whenever an output is added, removed, moved,
//! rescaled or changes mode, and stop once there is no output at all.
//!
//! # Thumbnails
//!
//! The compositor's own dialogs show sources as live thumbnails: small, aspect-fitted images of
//! an output, a window or the all-outputs source, drawn at most [`views::MAX_THUMBNAIL_FPS`] times a
//! second and only when their source changed, never showing Skarn's overlays
//! ([`CaptureState::thumbnail_create`], [`views`]). They are no sessions: nothing about them is
//! visible to clients, and the sharing indicator does not count them.
//!
//! # Cursor sessions
//!
//! A client that draws the pointer itself (the portal's `Metadata` cursor mode) captures a source
//! without it and opens a cursor session on the source ([`cursor`]): it is told when the pointer
//! comes over the source and leaves it and where it is in the source's buffer coordinates, and it
//! gets the pointer's image as the frames of a capture session of its own, a new one whenever the
//! image changes. Cursor sessions do not count as sharing the screen.
//!
//! # Rendering
//!
//! Captures are drawn, never copied from what the display scanned out, and are always 8-bit
//! sRGB, upright, at the source's native resolution ([`scene`]). An output is captured in its
//! own repaint, right after its frame was queued ([`Skarn::capture_after_output_render`]), a
//! window in the capture pass when its client committed ([`Skarn::capture_windows`]), all
//! outputs in the capture pass when an output's mirror changed ([`Skarn::capture_all_outputs`]):
//! a pending frame is drawn when the source shows something the session has not delivered yet
//! ([`pipeline`]), straight into the client's dma-buf or through a staging texture read back
//! into its shm buffer, and is `ready` once the GPU is done with it ([`render`]). The renderer
//! answers frames through the API of [`session`] ([`CaptureState::pending_frame`],
//! [`CaptureState::frame_ready`], [`CaptureState::frame_failed`]).

pub mod cursor;
pub mod export;
pub mod geometry;
pub mod pipeline;
pub mod policy;
pub mod protocol;
pub mod render;
pub mod scene;
pub mod screencopy;
pub mod session;
pub mod shield;
pub mod source;
pub mod toplevels;
pub mod views;

#[cfg(test)]
mod tests;

use std::{collections::HashMap, sync::Arc, time::Instant};

use smithay::{
    backend::{allocator::format::FormatSet, drm::DrmNode},
    desktop::{utils::surface_primary_scanout_output, Window},
    output::{Output, WeakOutput},
    reexports::{
        wayland_protocols::ext::{
            image_capture_source::v1::server::ext_image_capture_source_v1::ExtImageCaptureSourceV1,
            image_copy_capture::v1::server::ext_image_copy_capture_frame_v1::FailureReason,
        },
        wayland_server::{backend::ClientId, Client, DisplayHandle},
    },
    utils::{Buffer, Logical, Rectangle, Size},
    wayland::{compositor::with_states, seat::WaylandFocus},
};
use tracing::info;

use crate::state::Skarn;
use cursor::{CursorSession, CursorView};
use geometry::{ResizeDebounce, SourceGeometry};
use policy::{client_class, may_capture, CapturePolicy, PolicyCell};
use protocol::CaptureHandler;
use session::{Constraints, CursorSessionId, DmabufConstraints, FrameId, FrameRecord, Session, SessionId, SessionKind};
use toplevels::{ToplevelId, ToplevelInfo, ToplevelTracker, ToplevelWindow};

// What `skarn_portal_manager_v1.create_all_outputs_source` calls.
pub use source::{init_source, CaptureSource};
// What the compositor's dialogs show sources with.
pub use views::{ThumbnailId, ThumbnailSpec, ThumbnailView};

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
    /// The source objects whose sessions [`CaptureState::stop_all`] stopped: a session opened on
    /// one later opens stopped ([`CaptureState::stop_holds`]). Dead ones are dropped as they are
    /// found.
    stop_holds: Vec<ExtImageCaptureSourceV1>,
    /// Where captures may be dma-bufs and in which layouts: the renderer's device and render
    /// formats. `None` offers shm only.
    render_device: Option<Arc<DmabufConstraints>>,
    /// The same for the pointer's images, which need alpha ([`DmabufConstraints::with_alpha`]).
    cursor_device: Option<Arc<DmabufConstraints>>,
    /// What the capture renderer keeps per session between frames: its damage tracking and,
    /// for shm buffers, a staging texture.
    renders: HashMap<SessionId, render::SessionRender>,
    /// The blur of the scenes of outputs that are captured (contract §5.7): one context per output,
    /// shared by the scene's sessions and its mirror, dropped with the last of them.
    blurs: HashMap<WeakOutput, render::OutputBlur>,
    /// Captures the GPU is still drawing.
    in_flight: HashMap<render::InFlightId, render::InFlight>,
    /// The windows sessions capture, by identifier.
    windows: HashMap<ToplevelId, CapturedWindow>,
    /// When the frames of window captures are drawn.
    schedule: render::WindowSchedule,
    /// The mirrors of the outputs, while a session captures the all-outputs source or a thumbnail of an
    /// output or of the all-outputs source is drawn from them.
    mirrors: views::Mirrors,
    /// When the frames of all-outputs captures are drawn.
    all_outputs: render::AllOutputsSchedule,
    /// Live thumbnails of sources, for the compositor's dialogs.
    thumbnails: views::Thumbnails,
    /// The streams of hyprland-toplevel-export-v1.
    export: export::ExportState,
}

/// What is kept for a window that sessions capture.
#[derive(Debug)]
struct CapturedWindow {
    /// The buffer size its sessions have, held back while the window is resized.
    resize: ResizeDebounce,
    /// The scale it was last captured at, which it keeps while it is on no output.
    scale: f64,
    /// When the capture last sent it frame callbacks while it was hidden.
    callbacks: render::CallbackPace,
}

/// Where a captured window is.
#[derive(Debug)]
pub(crate) struct WindowPlace {
    pub window: Window,
    /// Its geometry in the global layout: its client area, without Skarn's decorations or
    /// client-side shadows; for a minimized window, where it returns to.
    pub area: Rectangle<i32, Logical>,
    /// Minimized: on no output, suspended, and never under the pointer.
    pub minimized: bool,
    /// On a hidden workspace: parked, off screen and never under the pointer, but (unlike a
    /// minimized window) suspended only while nothing captures it, so its captures are live
    /// (01 §3.14).
    pub hidden: bool,
}

impl WindowPlace {
    /// Whether the display shows the window somewhere: only then can the pointer be over it and
    /// override-redirect companions overlap it. Frame callbacks ask about `minimized` alone: a
    /// hidden window that is captured draws at the capture's pace.
    pub fn on_screen(&self) -> bool {
        !self.minimized && !self.hidden
    }
}

impl CaptureState {
    /// Creates the capture state and its globals under `policy`.
    pub fn new(dh: &DisplayHandle, policy: CapturePolicy) -> Self {
        let policy = Arc::new(PolicyCell::new(policy));
        let toplevels = ToplevelTracker::new(dh);
        source::create_globals::<Skarn>(dh, &policy);
        protocol::create_global::<Skarn>(dh, &policy);
        export::create_global::<Skarn>(dh, &policy);
        screencopy::create_global::<Skarn>(dh, &policy);
        CaptureState {
            policy,
            toplevels,
            sessions: HashMap::new(),
            frames: HashMap::new(),
            cursor_sessions: HashMap::new(),
            last_id: 0,
            sessions_changed: false,
            stop_holds: Vec::new(),
            render_device: None,
            cursor_device: None,
            renders: HashMap::new(),
            blurs: HashMap::new(),
            in_flight: HashMap::new(),
            windows: HashMap::new(),
            schedule: render::WindowSchedule::default(),
            mirrors: views::Mirrors::default(),
            all_outputs: render::AllOutputsSchedule::default(),
            thumbnails: views::Thumbnails::default(),
            export: export::ExportState::default(),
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
    /// in those formats, and the capture sessions of cursor sessions in ARGB8888 among them (the
    /// capturing ones from the next capture pass on).
    pub fn set_render_device(&mut self, node: DrmNode, formats: &FormatSet) {
        let device = DmabufConstraints::new(node.dev_id(), formats);
        self.cursor_device = device.as_ref().and_then(DmabufConstraints::with_alpha).map(Arc::new);
        self.render_device = device.map(Arc::new);
    }

    /// `output` is about to go away: the sessions capturing it stop (their pending frames fail
    /// with `stopped`) and what the renderer kept for them goes. A frame the GPU is still
    /// drawing for one of them finishes without being delivered. Its mirror goes too; the
    /// all-outputs sessions get the constraints of the outputs that remain in the next capture
    /// pass. Its thumbnails keep their last image, and say from the next pass on that their
    /// source is gone.
    pub fn output_removed(&mut self, output: &Output) {
        for session in self.output_sessions(output) {
            self.stop_session(session);
            self.renders.remove(&session);
        }
        self.mirrors.remove(output);
        self.thumbnails.output_removed(output);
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
    /// texture of an shm session is a whole frame of video memory), image sessions and the
    /// capture sessions of cursor sessions alike.
    fn prune_renders(&mut self) {
        let sessions = &self.sessions;
        self.renders
            .retain(|session, _| sessions.get(session).is_some_and(|session| !session.stopped));
    }

    /// Gives back the blur of the outputs nothing needs it for any more: no live session captures
    /// them, no session captures all outputs and no thumbnail is drawn from their mirror (the
    /// hook builds the scene for those, and only those). The backdrops' images go with it.
    fn prune_blurs(&mut self) {
        let all_outputs = self.is_capturing(&CaptureSource::AllOutputs);
        let wanted: Vec<bool> = self
            .blurs
            .keys()
            .map(|output| {
                output.upgrade().is_some_and(|strong| {
                    all_outputs || self.thumbnails.needs_mirror(output) || !self.output_sessions(&strong).is_empty()
                })
            })
            .collect();
        let mut wanted = wanted.into_iter();
        self.blurs.retain(|_, _| wanted.next().unwrap_or(false));
    }

    /// The renderer's images may be gone (the session was paused): every output's backdrops are
    /// drawn again from scratch.
    fn invalidate_blurs(&mut self) {
        for blur in self.blurs.values_mut() {
            blur.0.invalidate();
        }
    }

    /// Forgets the windows no session captures any more: one captured again starts over at its
    /// size then.
    fn prune_windows(&mut self) {
        let sessions = &self.sessions;
        self.windows.retain(|identifier, _| {
            sessions.values().any(|session| {
                session.is_live() && matches!(&session.source, CaptureSource::Toplevel(source) if source == identifier)
            })
        });
    }

    /// A surface of `client` committed (called for every commit), or something else changed
    /// what its windows show without a commit: a popup or a surface was destroyed, an X11 menu
    /// was mapped, moved or unmapped (XWayland is the client of every X11 window). While sessions
    /// capture windows, the next capture pass looks at the pending frames of that client's
    /// windows, and the probe decides whether they show anything new; the same goes for the
    /// thumbnails of its windows.
    pub fn client_committed(&mut self, client: &ClientId) {
        self.schedule.client_committed(client);
        self.thumbnails.client_committed(client);
    }

    /// Every listed toplevel, in the order they were listed (the picker sorts for itself).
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

    /// Makes a live thumbnail of `spec.source` ([`views`]). Its first image is drawn by the
    /// next capture pass, or, for an output or the all-outputs source, by the first pass after the
    /// outputs repainted; [`Skarn::on_capture_thumbnails_updated`] says when.
    pub fn thumbnail_create(&mut self, spec: ThumbnailSpec) -> ThumbnailId {
        self.thumbnails.create(spec)
    }

    /// Drops the thumbnail `id`: it is no longer drawn, and its images go.
    pub fn thumbnail_destroy(&mut self, id: ThumbnailId) {
        self.thumbnails.destroy(id);
    }

    /// The image of thumbnail `id`; `None` until it was first drawn.
    pub fn thumbnail_view(&self, id: ThumbnailId) -> Option<ThumbnailView<'_>> {
        self.thumbnails.view(id)
    }

    /// Every thumbnail, in the order they were made.
    pub fn thumbnails(&self) -> impl Iterator<Item = ThumbnailId> + '_ {
        self.thumbnails.ids()
    }

    /// The root surface of `window` committed. Marks the list dirty only when the commit may
    /// have changed whether the window is listed (its first buffer, or a null buffer that
    /// unmapped it), so the commits of a window that draws do not cost a sync each.
    pub fn toplevel_committed(&mut self, window: &Window) {
        if self.toplevels.contains(window) != window.listing().listed() {
            self.toplevels.mark_dirty();
        }
    }

    /// The capture sessions the IPC lists (`capture-sessions`, 02 §19.5), by id: every session
    /// that still captures and counts as sharing, the capture sessions of cursor sessions
    /// included. Previews the sharing indicator leaves out (`[capture] indicator_previews =
    /// false`) are left out here too, so the list is what the indicator counts plus the pointer
    /// images of the screencasts it shows.
    pub fn session_summaries(&self) -> Vec<CaptureSessionSummary> {
        let mut summaries: Vec<CaptureSessionSummary> = self
            .sessions
            .values()
            .filter(|session| Self::listed(session))
            .map(|session| CaptureSessionSummary {
                id: session.id.0,
                cursor: !session.is_image(),
                source: session.source.clone(),
                client: session.resource.client(),
                started: session.started,
            })
            .collect();
        summaries.sort_by_key(|summary| summary.id);
        summaries
    }

    /// Stops the listed session `id` (the IPC's `stop-capture`); `false` when no listed session
    /// has that id.
    #[allow(dead_code)] // Called by `stop-capture` (S1.IPC.6).
    pub fn stop_listed_session(&mut self, id: u64) -> bool {
        let session = SessionId(id);
        if !self.sessions.get(&session).is_some_and(Self::listed) {
            return false;
        }
        self.stop_session(session);
        true
    }

    /// Whether a listed session captures the window `identifier` (the IPC's `Window.captured`).
    pub fn is_captured(&self, identifier: &str) -> bool {
        self.sessions.values().any(|session| {
            Self::listed(session)
                && session.is_image()
                && matches!(&session.source, CaptureSource::Toplevel(id) if &**id == identifier)
        })
    }

    /// Whether anything captures the window `identifier`, so that it must draw although it is on
    /// a hidden workspace (01 §3.14): a live image session of any client, silent previews
    /// included (a hyprland-toplevel-export stream stays one until it had no frame for
    /// [`export::IDLE_STREAM`]), or a thumbnail of it (the picker's).
    pub fn is_window_captured(&self, identifier: &str) -> bool {
        let of_window = |source: &CaptureSource| matches!(source, CaptureSource::Toplevel(id) if &**id == identifier);
        self.sessions
            .values()
            .any(|session| session.is_live() && of_window(&session.source))
            || self.thumbnails.sources().any(|(_, source)| of_window(source))
    }

    /// Whether the IPC lists `session`.
    fn listed(session: &Session) -> bool {
        !session.stopped && session.counts_as_sharing
    }
}

/// A capture session as the IPC describes it (02 §19.5).
#[derive(Clone, Debug)]
pub struct CaptureSessionSummary {
    /// Its id, unique for the session and never reused (the counter frames and cursor sessions
    /// share, so ids are increasing but not consecutive).
    pub id: u64,
    /// The capture session of a cursor session: it delivers the pointer's image.
    pub cursor: bool,
    pub source: CaptureSource,
    /// The client that captures; `None` once it is gone.
    pub client: Option<Client>,
    /// When it was created, on the compositor's monotonic clock.
    pub started: std::time::Duration,
}

impl Skarn {
    /// The capture pass, run once per main-loop turn after `refresh_focus` (see the module
    /// documentation). Returns at once when nothing changed and no session captures.
    pub fn capture_refresh(&mut self) {
        if self.capture.toplevels.is_dirty() {
            // Every managed window: those of hidden workspaces stay listed.
            let windows: Vec<Window> = self.managed_windows().cloned().collect();
            self.capture.toplevels.sync(&windows);
            // The panel's opened apps list what this lists: a flush the hook's ping ran before
            // this sync saw the old list.
            self.panel_desk_dirty();
        }
        if self.capture.has_live_sessions() || self.capture.has_cursor_sessions() {
            // After the list was synced, so a window that closed stops its sessions in this pass.
            protocol::refresh_constraints(self);
        }
        if self.capture.has_cursor_sessions() {
            cursor::refresh_cursors(self);
        }
        // Before the renders are pruned, so an idle stream's staging texture goes in this pass.
        export::refresh(self, Instant::now());
        if !self.capture.renders.is_empty() {
            self.capture.prune_renders();
        }
        if !self.capture.windows.is_empty() {
            self.capture.prune_windows();
        }
        if !self.capture.blurs.is_empty() {
            self.capture.prune_blurs();
            // The device is not ours while the session is inactive: its images may be gone when
            // it comes back (contract §5.4), as the display's backdrops are.
            if !self.backend.is_active() {
                self.capture.invalidate_blurs();
            }
        }
        // After the constraints: a frame is drawn at the size its session has now.
        self.capture_windows();
        self.capture_all_outputs();
        self.capture_cursors();
        self.capture_thumbnails();
        protocol::report_session_changes(self);
        // Last, once this pass started and ended captures: a window on a hidden workspace draws
        // exactly while something captures it.
        self.hidden_suspension_refresh();
    }

    /// How `source` is captured right now; `None` when it is gone (the all-outputs source is gone while
    /// there is no output). A window's geometry is the one it has now, which its sessions'
    /// buffers may not have yet ([`Skarn::window_buffer_size`]).
    pub(crate) fn capture_geometry(&self, source: &CaptureSource) -> Option<SourceGeometry> {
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
                let place = self.window_place(identifier)?;
                let last = self.capture.windows.get(identifier).map(|captured| captured.scale);
                let scale = self.window_scale(&place, last);
                Some(SourceGeometry::toplevel(place.area, scale, self.capture_max_side()))
            }
            CaptureSource::AllOutputs => SourceGeometry::all_outputs(self.space.outputs().filter_map(|output| {
                let area = self.space.output_geometry(output)?;
                Some((area, output.current_scale().fractional_scale()))
            })),
            CaptureSource::Invalid => None,
        }
    }

    /// Where the listed window `identifier` is; `None` when the list has no such window.
    pub(crate) fn window_place(&self, identifier: &str) -> Option<WindowPlace> {
        let window = self.capture.toplevel(identifier)?.window;
        if let Some(area) = self.space.element_geometry(window) {
            return Some(WindowPlace {
                window: window.clone(),
                area,
                minimized: false,
                hidden: false,
            });
        }
        if let Some(minimized) = self.minimized.iter().find(|minimized| minimized.window == *window) {
            return Some(WindowPlace {
                window: window.clone(),
                area: Rectangle::new(minimized.location, window.geometry().size),
                minimized: true,
                hidden: false,
            });
        }
        // A window of a hidden workspace: where it is parked on its workspace's output, at its
        // current size. It is off screen, but not frozen as a minimized one is: it draws while
        // something captures it (01 §3.14).
        let set = &self.workspaces.set;
        let offset = set.member(window)?.parked?;
        let origin = self.window_workspace_origin(window).unwrap_or_default();
        Some(WindowPlace {
            window: window.clone(),
            area: Rectangle::new(origin + offset, window.geometry().size),
            minimized: false,
            hidden: true,
        })
    }

    /// The scale the window at `place` is captured at ([`geometry::toplevel_scale`]); `last` is
    /// the scale it was captured at so far.
    pub(crate) fn window_scale(&self, place: &WindowPlace, last: Option<f64>) -> f64 {
        // The output the display last showed most of the window on, as long as it is still one.
        let primary = place.window.wl_surface().and_then(|surface| {
            with_states(&surface, |states| surface_primary_scanout_output(&surface, states))
        });
        let primary = primary
            .filter(|output| self.space.outputs().any(|shown| shown == output))
            .map(|output| output.current_scale().fractional_scale());
        let outputs: Vec<(Rectangle<i32, Logical>, f64)> = self
            .space
            .outputs()
            .filter_map(|output| Some((self.space.output_geometry(output)?, output.current_scale().fractional_scale())))
            .collect();
        geometry::toplevel_scale(place.area, primary, &outputs, last)
    }

    /// The longest side of a window capture: the longest image the renderer draws, or
    /// [`geometry::MAX_SIDE`] before there is one.
    pub(crate) fn capture_max_side(&self) -> i32 {
        self.backend
            .primary_device()
            .map_or(geometry::MAX_SIDE, |device| device.renderer.max_target_side())
    }

    /// The buffer size of the sessions on the window `identifier`: its own, once a change of it
    /// has settled ([`ResizeDebounce`]); until then the one they have. Arms the capture pass for
    /// when the size may settle, so the sessions get it even if nothing else happens then.
    fn window_buffer_size(&mut self, identifier: &ToplevelId) -> Option<Size<i32, Buffer>> {
        let geometry = self.capture_geometry(&CaptureSource::Toplevel(identifier.clone()))?;
        let captured = self
            .capture
            .windows
            .entry(identifier.clone())
            .or_insert_with(|| CapturedWindow {
                resize: ResizeDebounce::new(geometry.size),
                scale: geometry.scale.x,
                callbacks: render::CallbackPace::default(),
            });
        captured.scale = geometry.scale.x;
        let (size, settles) = captured.resize.update(geometry.size, Instant::now());
        if let Some(settles) = settles {
            self.capture_wake_at(settles);
        }
        Some((size.w, size.h).into())
    }
}

impl CaptureHandler for Skarn {
    fn capture_state(&mut self) -> &mut CaptureState {
        &mut self.capture
    }

    fn capture_constraints(&mut self, source: &CaptureSource, kind: &SessionKind) -> Option<Constraints> {
        if let SessionKind::Cursor(cursor) = kind {
            // The pointer's image at the source's scale, with the renderer's ARGB8888 layouts.
            let scale = self.capture_geometry(source)?.scale;
            let size = self.cursor_size(*cursor, scale);
            return Some(Constraints::cursor(size, self.capture.cursor_device.clone()));
        }
        let size = match source {
            // Held back while the window is resized.
            CaptureSource::Toplevel(identifier) => self.window_buffer_size(identifier)?,
            source => self.capture_geometry(source)?.buffer_size(),
        };
        // The primary renderer's device and formats, registered when the GPU was added.
        Some(Constraints::image(size, self.capture.render_device.clone()))
    }

    fn capture_cursor(&mut self, source: &CaptureSource) -> Option<CursorView> {
        self.cursor_view(source)
    }

    fn capture_frame_pending(&mut self, session: SessionId, urgent: bool) {
        let Some((source, kind)) = self
            .capture
            .session(session)
            .map(|session| (session.source.clone(), session.kind))
        else {
            return;
        };
        // A cursor image is drawn by the capture pass that ends this loop turn, once the pointer
        // is over the source and shows an image the session has not got yet
        // (`Skarn::capture_cursors`).
        if let SessionKind::Cursor(_) = kind {
            return;
        }
        match source {
            // Drawn in the output's next repaint; an urgent frame asks for that repaint now,
            // the others wait until something on the output changes.
            CaptureSource::Output(output) => {
                if let Some(output) = output.upgrade().filter(|_| urgent) {
                    self.schedule_repaint_output(&output);
                }
            }
            // Drawn by the capture pass that ends this loop turn when urgent, else once the
            // window's client commits.
            CaptureSource::Toplevel(_) => self.capture.schedule.frame_pending(session, urgent),
            // Drawn by the capture pass that ends this loop turn when urgent (once every output
            // has a mirror, or the wait for them is over), else once a mirror changes.
            CaptureSource::AllOutputs => self.capture.all_outputs.frame_pending(session, urgent),
            // A session on an invalid source stopped at once and never captures; nothing should
            // arrive here, but a frame that did would never end: a runtime error.
            CaptureSource::Invalid => {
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
    fn capture_sessions_are_listed_by_id() {
        use smithay::reexports::wayland_server::backend::ObjectId;

        use crate::client::{test_client, ClientState};

        let display = Display::<Skarn>::new().unwrap();
        let mut capture = CaptureState::new(&display.handle(), CapturePolicy::default());
        assert!(capture.session_summaries().is_empty());
        let (client, _stream) = test_client(&display, ClientState::default());
        let window: ToplevelId = "0123456789abcdefghijABCDEFGHIJ01".into();
        let size: Size<i32, Buffer> = (64, 64).into();
        // Export sessions need no protocol object of their own.
        let add = |capture: &mut CaptureState, source: CaptureSource, kind: SessionKind, sharing: bool| {
            let id = SessionId(capture.next_id());
            let session = Session::export(id, ObjectId::null(), client.clone(), source, kind, sharing);
            capture.add_session(session, Some(Constraints::image(size, None)));
            id.0
        };
        let image = SessionKind::Image { paint_cursors: false };
        let screencast = add(&mut capture, CaptureSource::AllOutputs, image, true);
        // A panel's hover preview that does not light the indicator is not listed.
        let preview = add(&mut capture, CaptureSource::Toplevel(window.clone()), image, false);
        let shared_window = add(&mut capture, CaptureSource::Toplevel(window.clone()), image, true);
        let pointer = add(
            &mut capture,
            CaptureSource::AllOutputs,
            SessionKind::Cursor(session::CursorSessionId(99)),
            true,
        );

        let summaries = capture.session_summaries();
        let ids: Vec<u64> = summaries.iter().map(|summary| summary.id).collect();
        assert_eq!(ids, [screencast, shared_window, pointer]);
        assert!(
            ids.windows(2).all(|pair| pair[0] < pair[1]),
            "ids increase and never repeat"
        );
        assert!(!ids.contains(&preview));
        assert_eq!(
            summaries.iter().map(|summary| summary.cursor).collect::<Vec<_>>(),
            [false, false, true]
        );
        assert!(summaries.iter().all(|summary| summary.client.as_ref() == Some(&client)));
        assert!(capture.is_captured(&window));
        assert!(!capture.is_captured("another-window"));

        // Stopping by id: a listed session stops and leaves the list; others are unknown.
        assert!(!capture.stop_listed_session(preview), "not listed");
        assert!(!capture.stop_listed_session(12345));
        assert!(capture.stop_listed_session(shared_window));
        assert!(!capture.stop_listed_session(shared_window), "already stopped");
        let ids: Vec<u64> = capture.session_summaries().iter().map(|summary| summary.id).collect();
        assert_eq!(ids, [screencast, pointer]);
        assert!(!capture.is_captured(&window), "the preview does not count");
        // Ids are never reused.
        let next = add(&mut capture, CaptureSource::AllOutputs, image, true);
        assert!(next > pointer);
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
