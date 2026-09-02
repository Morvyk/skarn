//! Per-CRTC state: the [`Output`], its [`DrmOutput`] (the DRM compositor), dma-buf feedback
//! and the frame scheduling loop.
//!
//! Frame loop for one output:
//!
//! 1. A repaint is requested (`schedule_repaint_*`) by a commit, a pointer move, a window
//!    change... If nothing is in flight the render runs on the next idle turn of the loop.
//! 2. [`Skarn::render_surface`] builds the element list, calls `render_frame` and, if the frame
//!    is not empty, `queue_frame` with a [`FrameUserData`] holding the presentation feedback
//!    and the render elements. The elements keep the client buffers alive: explicit-sync
//!    release points fire when the last buffer reference drops, so they must not drop before
//!    the frame reached the screen.
//! 3. The page-flip completion (`DrmEvent::VBlank`) calls [`Skarn::frame_finish`], which calls
//!    `frame_submitted`, delivers presentation feedback, drops the previous frame's elements and
//!    schedules the next render `0.6 * frame_duration` later (leaving clients most of the frame
//!    period to respond to frame callbacks with a new buffer that still makes the next vblank).
//! 4. A render that produces no damage does not queue a frame and the output goes idle until
//!    the next repaint request (animated cursors and commit-timing deadlines reschedule
//!    themselves).

use std::{
    io,
    sync::Once,
    time::Duration,
};

use smithay::{
    backend::{
        allocator::gbm::{GbmAllocator, GbmConvertError},
        drm::{
            compositor::{FrameError, FrameFlags, PrimaryPlaneElement, RenderFrameError},
            exporter::gbm::{Error as GbmExportError, GbmFramebufferExporter},
            output::{DrmOutput, DrmOutputManager},
            DrmAccessError, DrmDeviceFd, DrmError, DrmEventMetadata, DrmEventTime, DrmNode,
        },
        renderer::{
            damage::Error as OutputDamageTrackerError,
            element::{RenderElementPresentationState, RenderElementStates},
        },
    },
    desktop::{utils::OutputPresentationFeedback, Space, Window},
    input::pointer::CursorImageStatus,
    output::Output,
    reexports::{
        calloop::{
            timer::{TimeoutAction, Timer},
            RegistrationToken,
        },
        drm::control::crtc,
        wayland_protocols::wp::presentation_time::server::wp_presentation_feedback,
        wayland_server::{backend::GlobalId, protocol::wl_surface::WlSurface, DisplayHandle},
    },
    utils::{IsAlive, Logical, Monotonic, Point, Scale, Time},
    wayland::{dmabuf::DmabufFeedback, presentation::Refresh},
};
use tracing::{debug, error, info, trace, warn};

use super::{
    device::OutputId,
    render_elements::{output_elements, pointer_elements, SkarnRenderElement},
};
use crate::{
    cursor::CursorFrame,
    render::VulkanRenderer,
    state::{take_presentation_feedback, update_primary_scanout_output, DndIcon, Skarn},
};

/// The DRM output type used for every CRTC.
pub type SkarnDrmOutput =
    DrmOutput<GbmAllocator<DrmDeviceFd>, GbmFramebufferExporter<DrmDeviceFd>, FrameUserData, DrmDeviceFd>;

/// The DRM output manager type used for every device.
pub type SkarnDrmOutputManager =
    DrmOutputManager<GbmAllocator<DrmDeviceFd>, GbmFramebufferExporter<DrmDeviceFd>, FrameUserData, DrmDeviceFd>;

type SkarnFrameError = FrameError<io::Error, GbmConvertError, GbmExportError>;
type SkarnRenderFrameError = RenderFrameError<io::Error, GbmConvertError, GbmExportError, crate::render::VulkanError>;

/// Data attached to every queued frame and handed back by `frame_submitted`.
pub struct FrameUserData {
    /// Presentation feedback callbacks of the surfaces shown in the frame.
    pub presentation_feedback: Option<OutputPresentationFeedback>,
    /// The render elements of the frame; they hold the client buffers (and thus the
    /// explicit-sync release points) until the frame is on screen.
    pub elements: Vec<SkarnRenderElement>,
}

/// dma-buf feedback for surfaces on one output.
#[derive(Debug, Clone)]
pub struct SurfaceDmabufFeedback {
    /// Feedback for surfaces that are composited: render node formats only.
    pub render_feedback: DmabufFeedback,
    /// Feedback for surfaces that are (or could be) scanned out directly: a scanout tranche
    /// with the plane formats first.
    pub scanout_feedback: DmabufFeedback,
}

/// How many elements ended up on planes versus composited in the last frame; logged on change.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ScanoutStats {
    zero_copy: usize,
    rendering: usize,
    skipped: usize,
}

impl ScanoutStats {
    fn from_states(states: &RenderElementStates) -> Self {
        let mut stats = ScanoutStats {
            zero_copy: 0,
            rendering: 0,
            skipped: 0,
        };
        for state in states.states.values() {
            match state.presentation_state {
                RenderElementPresentationState::ZeroCopy => stats.zero_copy += 1,
                RenderElementPresentationState::Rendering { .. } => stats.rendering += 1,
                RenderElementPresentationState::Skipped => stats.skipped += 1,
            }
        }
        stats
    }
}

/// Everything the backend keeps per CRTC.
pub struct SurfaceData {
    /// The Wayland output driven by this CRTC.
    pub output: Output,
    display_handle: DisplayHandle,
    global: Option<GlobalId>,
    /// The DRM compositor handle for this CRTC.
    pub drm_output: SkarnDrmOutput,
    /// Per-surface dma-buf feedback (render + scanout tranches).
    pub dmabuf_feedback: Option<SurfaceDmabufFeedback>,
    /// `SKARN_DISABLE_DIRECT_SCANOUT`: never put client buffers on planes.
    pub disable_direct_scanout: bool,
    /// Extra frame flags (`ALLOW_PRIMARY_PLANE_SCANOUT_ANY` when `SKARN_PRIMARY_SCANOUT_ANY` is set).
    pub extra_frame_flags: FrameFlags,
    last_presentation_time: Option<Time<Monotonic>>,
    vblank_throttle_timer: Option<RegistrationToken>,
    repaint_timer: Option<RegistrationToken>,
    /// A frame was queued and its page flip has not completed yet.
    pending_frame: bool,
    /// A render is already scheduled (idle callback or timer).
    repaint_scheduled: bool,
    /// Something changed while a frame was in flight.
    needs_repaint: bool,
    consecutive_errors: u32,
    last_scanout_stats: Option<ScanoutStats>,
}

impl SurfaceData {
    /// Creates the per-CRTC state. `global` is the `wl_output` global, removed on drop.
    pub fn new(
        output: Output,
        display_handle: DisplayHandle,
        global: GlobalId,
        drm_output: SkarnDrmOutput,
        dmabuf_feedback: Option<SurfaceDmabufFeedback>,
        disable_direct_scanout: bool,
        extra_frame_flags: FrameFlags,
    ) -> Self {
        SurfaceData {
            output,
            display_handle,
            global: Some(global),
            drm_output,
            dmabuf_feedback,
            disable_direct_scanout,
            extra_frame_flags,
            last_presentation_time: None,
            vblank_throttle_timer: None,
            repaint_timer: None,
            pending_frame: false,
            repaint_scheduled: false,
            needs_repaint: false,
            consecutive_errors: 0,
            last_scanout_stats: None,
        }
    }

    /// Whether a render is scheduled or a frame is in flight.
    pub fn is_busy(&self) -> bool {
        self.pending_frame || self.repaint_scheduled
    }

    /// Marks the output as needing a repaint; returns `true` if a render must be scheduled now.
    pub fn request_repaint(&mut self) -> bool {
        self.needs_repaint = true;
        if self.is_busy() {
            return false;
        }
        self.repaint_scheduled = true;
        true
    }

    /// Forgets in-flight state after the session was resumed (a page flip may have been lost
    /// while another DRM master owned the device).
    pub fn reset_scheduling(&mut self) {
        self.pending_frame = false;
        self.repaint_scheduled = false;
        self.needs_repaint = true;
        self.consecutive_errors = 0;
    }

    /// The timer tokens that still reference this surface. They must be removed from the event
    /// loop before the surface is dropped, or a stale vblank/repaint callback could fire into a
    /// new surface created for the same CRTC.
    pub(crate) fn take_timers(&mut self) -> Vec<RegistrationToken> {
        self.vblank_throttle_timer
            .take()
            .into_iter()
            .chain(self.repaint_timer.take())
            .collect()
    }
}

impl Drop for SurfaceData {
    fn drop(&mut self) {
        if let Some(global) = self.global.take() {
            self.display_handle.remove_global::<Skarn>(global);
        }
    }
}

/// Why a render or page flip did not succeed.
enum RenderFailure {
    /// The session is paused; rendering resumes on activation.
    DeviceInactive,
    /// Transient (`EACCES` while another master is active, swapchain exhausted): retry later.
    Retry,
    /// The atomic test failed (connector/CRTC state changed underneath us): reset the device.
    TestFailed,
    /// Anything else: log and back off.
    Other(String),
}

fn classify_frame_error(err: &SkarnFrameError) -> RenderFailure {
    match err {
        FrameError::DrmError(DrmError::DeviceInactive) => RenderFailure::DeviceInactive,
        FrameError::DrmError(DrmError::Access(DrmAccessError { source, .. }))
            if source.kind() == io::ErrorKind::PermissionDenied =>
        {
            RenderFailure::Retry
        }
        FrameError::DrmError(DrmError::TestFailed(_)) => RenderFailure::TestFailed,
        FrameError::EmptyFrame | FrameError::NoFreeSlotsError => RenderFailure::Retry,
        other => RenderFailure::Other(other.to_string()),
    }
}

fn classify_render_error(err: &SkarnRenderFrameError) -> RenderFailure {
    match err {
        RenderFrameError::PrepareFrame(err) => classify_frame_error(err),
        RenderFrameError::RenderFrame(OutputDamageTrackerError::Rendering(err)) => {
            RenderFailure::Other(format!("renderer error: {err}"))
        }
        RenderFrameError::RenderFrame(OutputDamageTrackerError::OutputNoMode(_)) => {
            RenderFailure::Other("output has no mode".into())
        }
    }
}

/// Outcome of one render pass.
struct RenderOutcome {
    /// A frame with damage was queued for scanout.
    rendered: bool,
    /// Per-element presentation states of the frame.
    states: RenderElementStates,
}

/// The parts of the compositor state a render pass reads.
struct RenderContext<'a> {
    space: &'a Space<Window>,
    pointer_location: Point<f64, Logical>,
    cursor_status: &'a CursorImageStatus,
    dnd_icon: Option<&'a DndIcon>,
    cursor_frame: &'a CursorFrame,
}

/// Renders one frame for `surface`; the caller owns the borrows of the shared state.
fn render_frame(
    surface: &mut SurfaceData,
    renderer: &mut VulkanRenderer,
    context: RenderContext<'_>,
) -> Result<RenderOutcome, RenderFailure> {
    let output = surface.output.clone();
    let Some(output_geometry) = context.space.output_geometry(&output) else {
        return Err(RenderFailure::Other("output is not mapped".into()));
    };
    let scale = Scale::from(output.current_scale().fractional_scale());

    let mut custom: Vec<SkarnRenderElement> = Vec::new();
    let pointer_location = context.pointer_location;
    if output_geometry.to_f64().contains(pointer_location) {
        let cursor_position = pointer_location - output_geometry.loc.to_f64();
        custom.extend(pointer_elements(
            renderer,
            context.cursor_status,
            context.cursor_frame,
            cursor_position,
            scale,
        ));
        if let Some(icon) = context.dnd_icon.filter(|icon| icon.surface.alive()) {
            let icon_position = (cursor_position + icon.offset.to_f64())
                .to_physical(scale)
                .to_i32_round::<i32>();
            custom.extend(
                smithay::backend::renderer::element::surface::render_elements_from_surface_tree::<
                    VulkanRenderer,
                    SkarnRenderElement,
                >(
                    renderer,
                    &icon.surface,
                    icon_position,
                    scale,
                    1.0,
                    smithay::backend::renderer::element::Kind::Unspecified,
                ),
            );
        }
    }

    let (elements, clear_color) = output_elements(&output, context.space, custom, renderer);

    let frame_flags = if surface.disable_direct_scanout {
        FrameFlags::empty()
    } else {
        FrameFlags::DEFAULT | surface.extra_frame_flags
    };

    let (rendered, states) = {
        let result = surface
            .drm_output
            .render_frame(renderer, &elements, clear_color, frame_flags)
            .map_err(|err| classify_render_error(&err))?;
        if result.needs_sync() {
            static WARN_ONCE: Once = Once::new();
            WARN_ONCE.call_once(|| {
                warn!("the render fence cannot be exported to KMS; waiting on the CPU instead")
            });
            if let PrimaryPlaneElement::Swapchain(ref element) = result.primary_element {
                if element.sync.wait().is_err() {
                    warn!("interrupted while waiting for the render fence");
                }
            }
        }
        (!result.is_empty, result.states)
    };
    // `result` is gone: `elements` may be moved into the frame user data now.

    update_primary_scanout_output(context.space, &output, context.cursor_status, context.dnd_icon, &states);

    let stats = ScanoutStats::from_states(&states);
    if surface.last_scanout_stats != Some(stats) {
        debug!(
            output = output.name(),
            zero_copy = stats.zero_copy,
            rendering = stats.rendering,
            skipped = stats.skipped,
            "element presentation changed"
        );
        surface.last_scanout_stats = Some(stats);
    }

    if rendered {
        let presentation_feedback =
            take_presentation_feedback(context.space, &output, context.cursor_status, &states);
        surface
            .drm_output
            .queue_frame(FrameUserData {
                presentation_feedback: Some(presentation_feedback),
                elements,
            })
            .map_err(|err| classify_frame_error(&err))?;
        surface.pending_frame = true;
    }

    Ok(RenderOutcome { rendered, states })
}

impl Skarn {
    /// Requests a repaint of every output.
    pub fn schedule_repaint_all(&mut self) {
        let targets: Vec<(DrmNode, crtc::Handle)> = self
            .backend
            .devices
            .iter_mut()
            .flat_map(|(node, device)| {
                device
                    .surfaces
                    .iter_mut()
                    .filter_map(|(crtc, surface)| surface.request_repaint().then_some((*node, *crtc)))
            })
            .collect();
        for (node, crtc) in targets {
            self.schedule_render_now(node, crtc);
        }
    }

    /// Requests a repaint of `output`.
    pub fn schedule_repaint_output(&mut self, output: &Output) {
        let Some(id) = output.user_data().get::<OutputId>().copied() else {
            return;
        };
        let scheduled = self
            .backend
            .devices
            .get_mut(&id.node)
            .and_then(|device| device.surfaces.get_mut(&id.crtc))
            .map(|surface| surface.request_repaint())
            .unwrap_or(false);
        if scheduled {
            self.schedule_render_now(id.node, id.crtc);
        }
    }

    /// Requests a repaint of the outputs showing `surface` (all outputs when unknown).
    pub fn schedule_repaint_for_surface(&mut self, surface: &WlSurface) {
        let outputs = self
            .window_for_surface_tree(surface)
            .map(|window| self.space.outputs_for_element(&window))
            .filter(|outputs| !outputs.is_empty());
        match outputs {
            Some(outputs) => {
                for output in outputs {
                    self.schedule_repaint_output(&output);
                }
            }
            None => self.schedule_repaint_all(),
        }
    }

    /// Renders every output of `node` as soon as possible (after session activation).
    pub fn schedule_repaint_device(&mut self, node: DrmNode) {
        let Some(device) = self.backend.devices.get_mut(&node) else {
            return;
        };
        let mut timers = Vec::new();
        let crtcs: Vec<crtc::Handle> = device
            .surfaces
            .iter_mut()
            .map(|(crtc, surface)| {
                timers.extend(surface.take_timers());
                surface.reset_scheduling();
                surface.repaint_scheduled = true;
                *crtc
            })
            .collect();
        for token in timers {
            self.handle.remove(token);
        }
        for crtc in crtcs {
            self.schedule_render_now(node, crtc);
        }
    }

    fn schedule_render_now(&mut self, node: DrmNode, crtc: crtc::Handle) {
        self.handle.insert_idle(move |state| {
            let now = state.clock.now();
            state.render_surface(node, crtc, now);
        });
    }

    /// Schedules a render of `crtc` after `delay`, targeting `frame_target`.
    fn schedule_render_after(&mut self, node: DrmNode, crtc: crtc::Handle, delay: Duration, frame_target: Time<Monotonic>) {
        let Some(surface) = self
            .backend
            .devices
            .get_mut(&node)
            .and_then(|device| device.surfaces.get_mut(&crtc))
        else {
            return;
        };
        if let Some(previous) = surface.repaint_timer.take() {
            self.handle.remove(previous);
        }
        surface.repaint_scheduled = true;
        let timer = Timer::from_duration(delay);
        match self.handle.insert_source(timer, move |_, _, state| {
            state.render_surface(node, crtc, frame_target);
            TimeoutAction::Drop
        }) {
            Ok(token) => {
                if let Some(surface) = self
                    .backend
                    .devices
                    .get_mut(&node)
                    .and_then(|device| device.surfaces.get_mut(&crtc))
                {
                    surface.repaint_timer = Some(token);
                }
            }
            Err(err) => {
                error!("failed to schedule the repaint timer: {err}");
                if let Some(surface) = self
                    .backend
                    .devices
                    .get_mut(&node)
                    .and_then(|device| device.surfaces.get_mut(&crtc))
                {
                    surface.repaint_scheduled = false;
                }
            }
        }
    }

    /// Renders one frame for the CRTC and queues it for scanout.
    pub fn render_surface(&mut self, node: DrmNode, crtc: crtc::Handle, frame_target: Time<Monotonic>) {
        let Some(output) = self
            .backend
            .devices
            .get_mut(&node)
            .and_then(|device| device.surfaces.get_mut(&crtc))
            .map(|surface| {
                surface.repaint_scheduled = false;
                surface.repaint_timer = None;
                surface.needs_repaint = false;
                surface.output.clone()
            })
        else {
            return;
        };

        // A client cursor surface that died (client exit, surface destroyed) would otherwise
        // leave the pointer invisible until the next motion event replaces the status.
        if matches!(&self.cursor_status, smithay::input::pointer::CursorImageStatus::Surface(s) if !smithay::utils::IsAlive::alive(s))
        {
            self.cursor_status = smithay::input::pointer::CursorImageStatus::default_named();
        }
        // Likewise a drag icon whose surface died must not be walked by pre/post_repaint.
        if self
            .dnd_icon
            .as_ref()
            .is_some_and(|icon| !smithay::utils::IsAlive::alive(&icon.surface))
        {
            self.dnd_icon = None;
        }

        let next_commit_deadline = self.pre_repaint(&output, frame_target);
        let now = self.clock.now();
        let cursor_scale = output.current_scale().integer_scale().max(1) as u32;
        let cursor_frame = self.backend.cursor.frame(cursor_scale, now.into()).clone();
        let cursor_animation = self.backend.cursor.next_frame_delay(cursor_scale, now.into());

        let Some(device) = self.backend.devices.get_mut(&node) else {
            return;
        };
        let Some(surface) = device.surfaces.get_mut(&crtc) else {
            return;
        };
        if surface.pending_frame {
            // A page flip is still in flight; the vblank handler schedules the next render.
            surface.needs_repaint = true;
            return;
        }

        let started = std::time::Instant::now();
        let context = RenderContext {
            space: &self.space,
            pointer_location: self.pointer.current_location(),
            cursor_status: &self.cursor_status,
            dnd_icon: self.dnd_icon.as_ref(),
            cursor_frame: &cursor_frame,
        };
        let result = render_frame(surface, &mut device.renderer, context);
        let frame_duration = frame_duration(&output);

        match result {
            Ok(outcome) => {
                let dmabuf_feedback = surface.dmabuf_feedback.clone();
                surface.consecutive_errors = 0;
                self.post_repaint(&output, frame_target, dmabuf_feedback, &outcome.states);
                trace!(output = output.name(), elapsed = ?started.elapsed(), rendered = outcome.rendered, "rendered");

                if outcome.rendered {
                    // The vblank handler schedules the next render.
                    return;
                }

                // Nothing changed: stay idle unless something time-based needs a repaint.
                let pointer_on_output = self
                    .space
                    .output_geometry(&output)
                    .map(|geometry| geometry.to_f64().contains(self.pointer.current_location()))
                    .unwrap_or(false);
                let animation = cursor_animation.filter(|_| {
                    pointer_on_output && matches!(self.cursor_status, smithay::input::pointer::CursorImageStatus::Named(_))
                });
                let commit_deadline =
                    next_commit_deadline.map(|deadline| Time::elapsed(&now, deadline).max(Duration::from_millis(1)));
                let delay = match (animation, commit_deadline) {
                    (Some(a), Some(b)) => Some(a.min(b)),
                    (Some(a), None) | (None, Some(a)) => Some(a),
                    (None, None) => None,
                };
                if let Some(delay) = delay {
                    // Bounded by one frame: while this timer is armed the surface counts as
                    // busy, so input-driven repaints wait for it instead of rendering at once.
                    let delay = delay.clamp(frame_duration / 4, frame_duration);
                    self.schedule_render_after(node, crtc, delay, now + delay);
                }
            }
            Err(failure) => {
                let device = self.backend.devices.get_mut(&node);
                let surface = device.as_ref().and_then(|d| d.surfaces.get(&crtc));
                let errors = surface.map(|s| s.consecutive_errors).unwrap_or(0);
                match failure {
                    RenderFailure::DeviceInactive => {
                        debug!(output = output.name(), "device inactive, waiting for session activation");
                    }
                    RenderFailure::Retry => {
                        debug!(output = output.name(), "transient rendering failure, retrying");
                        self.bump_errors_and_retry(node, crtc, frame_duration, errors);
                    }
                    RenderFailure::TestFailed => {
                        warn!(output = output.name(), "atomic test failed, resetting the drm device");
                        if let Some(device) = self.backend.devices.get_mut(&node) {
                            if let Err(err) = device.drm_output_manager.device_mut().reset_state() {
                                error!("failed to reset the drm device: {err}");
                            }
                        }
                        self.bump_errors_and_retry(node, crtc, frame_duration, errors);
                        // `reset_state` disabled every connector of the device: the sibling
                        // outputs need a full frame too, not just the one that failed.
                        self.schedule_repaint_all();
                    }
                    RenderFailure::Other(message) => {
                        error!(output = output.name(), "rendering failed: {message}");
                        self.bump_errors_and_retry(node, crtc, frame_duration, errors);
                    }
                }
            }
        }
    }

    /// Retries a failed render with exponential backoff (one frame up to about a second).
    fn bump_errors_and_retry(&mut self, node: DrmNode, crtc: crtc::Handle, frame_duration: Duration, errors: u32) {
        if let Some(surface) = self
            .backend
            .devices
            .get_mut(&node)
            .and_then(|device| device.surfaces.get_mut(&crtc))
        {
            surface.consecutive_errors = errors.saturating_add(1);
        }
        let factor = 1u32 << errors.min(6);
        let delay = (frame_duration * factor).min(Duration::from_secs(1));
        let now = self.clock.now();
        self.schedule_render_after(node, crtc, delay, now + delay);
    }

    /// Handles the page-flip completion of `crtc`.
    pub fn frame_finish(&mut self, node: DrmNode, crtc: crtc::Handle, metadata: &mut Option<DrmEventMetadata>) {
        let Some(device) = self.backend.devices.get_mut(&node) else {
            warn!(?node, "vblank for an unknown device");
            return;
        };
        let Some(surface) = device.surfaces.get_mut(&crtc) else {
            debug!(?crtc, "vblank for a crtc without output");
            return;
        };
        if let Some(token) = surface.vblank_throttle_timer.take() {
            self.handle.remove(token);
        }
        let output = surface.output.clone();
        let frame_duration = frame_duration(&output);

        let hw_time = metadata.as_ref().and_then(|metadata| match metadata.time {
            DrmEventTime::Monotonic(time) if !time.is_zero() => Some(time),
            _ => None,
        });
        let sequence = metadata.as_ref().map(|metadata| metadata.sequence).unwrap_or(0);
        let (presented_at, flags) = match hw_time {
            Some(time) => (
                Time::<Monotonic>::from(time),
                wp_presentation_feedback::Kind::Vsync
                    | wp_presentation_feedback::Kind::HwClock
                    | wp_presentation_feedback::Kind::HwCompletion,
            ),
            None => (self.clock.now(), wp_presentation_feedback::Kind::Vsync),
        };

        // Throttle vblanks that arrive implausibly early (seen on some drivers after a modeset).
        if let Some(last) = surface.last_presentation_time {
            let remaining = frame_duration.saturating_sub(Time::elapsed(&last, presented_at));
            if remaining > frame_duration / 2 {
                static WARN_ONCE: Once = Once::new();
                WARN_ONCE.call_once(|| {
                    warn!("display running faster than expected, throttling vblanks and disabling HwClock")
                });
                let throttled_time = hw_time
                    .map(|time| time.saturating_add(remaining))
                    .unwrap_or(Duration::ZERO);
                let throttled_metadata = DrmEventMetadata {
                    sequence,
                    time: DrmEventTime::Monotonic(throttled_time),
                };
                match self
                    .handle
                    .insert_source(Timer::from_duration(remaining), move |_, _, state| {
                        state.frame_finish(node, crtc, &mut Some(throttled_metadata));
                        TimeoutAction::Drop
                    }) {
                    Ok(token) => {
                        if let Some(surface) = self
                            .backend
                            .devices
                            .get_mut(&node)
                            .and_then(|device| device.surfaces.get_mut(&crtc))
                        {
                            surface.vblank_throttle_timer = Some(token);
                        }
                        return;
                    }
                    Err(err) => error!("failed to register the vblank throttle timer: {err}"),
                }
            }
        }

        let Some(surface) = self
            .backend
            .devices
            .get_mut(&node)
            .and_then(|device| device.surfaces.get_mut(&crtc))
        else {
            return;
        };
        surface.last_presentation_time = Some(presented_at);
        surface.pending_frame = false;

        let schedule = match surface.drm_output.frame_submitted() {
            Ok(user_data) => {
                // Dropping `user_data` releases the previous frame's elements and buffers.
                if let Some(FrameUserData {
                    presentation_feedback: Some(mut feedback),
                    ..
                }) = user_data
                {
                    feedback.presented(presented_at, Refresh::fixed(frame_duration), sequence as u64, flags);
                }
                true
            }
            Err(err) => match classify_frame_error(&err) {
                RenderFailure::DeviceInactive => {
                    debug!(output = output.name(), "page flip finished on an inactive device");
                    false
                }
                RenderFailure::Retry | RenderFailure::TestFailed => {
                    warn!(output = output.name(), "frame submission error: {err}");
                    true
                }
                RenderFailure::Other(message) => {
                    error!(output = output.name(), "frame submission error: {message}");
                    true
                }
            },
        };

        if !schedule {
            return;
        }

        // Render the next frame a bit before the next vblank so clients that react to the
        // frame callback / presentation feedback we just sent can still make it.
        let next_frame_target = presented_at + frame_duration;
        let repaint_delay = Duration::from_secs_f64(frame_duration.as_secs_f64() * 0.6);
        trace!(?crtc, ?repaint_delay, "scheduling repaint after vblank");
        self.schedule_render_after(node, crtc, repaint_delay, next_frame_target);
    }
}

/// Duration of one frame of `output` at its current refresh rate (60 Hz when unknown).
fn frame_duration(output: &Output) -> Duration {
    output
        .current_mode()
        .filter(|mode| mode.refresh > 0)
        .map(|mode| Duration::from_secs_f64(1_000f64 / mode.refresh as f64))
        .unwrap_or_else(|| Duration::from_micros(16_667))
}

/// Logs the swapchain format and modifiers picked for an output.
pub fn log_swapchain_format(output_name: &str, drm_output: &SkarnDrmOutput) {
    let (format, modifiers) = drm_output.with_compositor(|compositor| {
        (compositor.format(), compositor.modifiers().to_vec())
    });
    info!(output = output_name, ?format, ?modifiers, "primary plane swapchain");
}
