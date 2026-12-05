//! Per-CRTC state: the [`Output`], its [`OutputSink`] (on KMS a [`DrmOutput`], the DRM
//! compositor), dma-buf feedback and the frame scheduling loop.
//!
//! Frame loop for one output:
//!
//! 1. A repaint is requested (`schedule_repaint_*`) by a commit, a pointer move, a window
//!    change... If nothing is in flight the render runs on the next idle turn of the loop.
//! 2. [`Skarn::render_surface`] builds the element list, calls `render_frame` and, if the frame
//!    is not empty, `queue_frame` with a [`FrameUserData`] holding the presentation feedback
//!    and the render elements. The elements keep the client buffers alive: explicit-sync
//!    release points fire when the last buffer reference drops, so they must not drop before
//!    the frame reached the screen. Screen captures of the output are drawn next
//!    ([`Skarn::capture_after_output_render`]), once the frame is queued, so they never delay it.
//! 3. The page-flip completion (`DrmEvent::VBlank`; for a headless output the frame timer armed
//!    once the frame is queued, [`headless_frame_delay`]) calls [`Skarn::frame_finish`], which calls
//!    `frame_submitted`, delivers presentation feedback, drops the previous frame's elements and
//!    schedules the next render `0.6 * frame_duration` later (leaving clients most of the frame
//!    period to respond to frame callbacks with a new buffer that still makes the next vblank).
//! 4. A render that produces no damage does not queue a frame and the output goes idle until
//!    the next repaint request (animated cursors and commit-timing deadlines reschedule
//!    themselves).
//!
//! Colour: every surface carries an [`OutputColor`] (mode, capabilities, the current
//! [`OutputColorState`]). Before every `render_frame` the renderer is told the output's state,
//! the elements are wrapped with their surfaces' image descriptions (see
//! [`crate::backend::render_elements`]) and the compositor's pointer image is converted on the
//! CPU to the output's encoding ([`SurfaceData::cursor_buffer`]); a client's `wl_shm` cursor
//! surface gets the same treatment ([`SurfaceData::client_cursor_buffer`]) so it stays on the
//! cursor plane and does not block direct scanout of a fullscreen HDR window. In HDR mode the
//! FP16 swapchain never matches a client's 10-bit PQ buffers, so the frame flags allow
//! primary-plane scanout of any format ([`frame_flags`]). After a render the content summary
//! drives `hdr = "auto"` and the fullscreen metadata ([`Skarn::update_auto_hdr`]); a colour
//! state requested while a flip is in flight is applied by [`Skarn::frame_finish`] right after
//! `frame_submitted` (see [`crate::backend::hdr`]).

use std::{
    collections::HashMap,
    io,
    sync::Once,
    time::Duration,
};

use smithay::{
    backend::{
        allocator::{
            gbm::{GbmAllocator, GbmConvertError},
            Fourcc,
        },
        drm::{
            compositor::{FrameError, FrameFlags, RenderFrameError},
            exporter::gbm::{Error as GbmExportError, GbmFramebufferExporter},
            output::{DrmOutput, DrmOutputManager},
            DrmAccessError, DrmDeviceFd, DrmError, DrmEventMetadata, DrmEventTime, DrmNode,
        },
        renderer::{
            damage::Error as OutputDamageTrackerError,
            element::{
                memory::MemoryRenderBuffer, Element, Id, Kind, RenderElementPresentationState, RenderElementStates,
            },
            utils::{CommitCounter, RendererSurfaceStateUserData},
        },
    },
    desktop::{
        utils::{surface_primary_scanout_output, OutputPresentationFeedback},
        Space, Window,
    },
    input::pointer::CursorImageStatus,
    output::Output,
    reexports::{
        calloop::{
            timer::{TimeoutAction, Timer},
            RegistrationToken,
        },
        drm::control::{connector, crtc},
        wayland_protocols::wp::presentation_time::server::wp_presentation_feedback,
        wayland_server::{
            backend::{GlobalId, ObjectId},
            protocol::{wl_buffer::WlBuffer, wl_shm, wl_surface::WlSurface},
            DisplayHandle, Resource,
        },
    },
    utils::{IsAlive, Logical, Monotonic, Point, Scale, Time, Transform},
    wayland::{
        compositor::{get_children, with_states},
        dmabuf::DmabufFeedback,
        presentation::Refresh,
        shm::{with_buffer_contents, BufferData},
    },
};
use tracing::{debug, error, info, trace, warn};

use super::{
    damage::{DamageStats, ElementWatch, FrameNote, Primary, Scissored, Wake},
    pacing::{self, CursorCheck, CursorRefusal, RenderNote},
    device::OutputId,
    hdr::{ColorChangeReason, OutputColor},
    padding::Padding,
    overlay::{overlay_elements, OverlayContext},
    render_elements::{
        output_elements, padded_index, pointer_elements, surface_tree_elements, ClientCursor, OutputContent,
        SkarnRenderElement,
    },
    sink::{OutputSink, SinkFrame},
};
use crate::{
    color::{math::convert_argb8888, protocol::ColorManagementState, ImageDescription, OutputColorState},
    cursor::CursorFrame,
    effects::{
        blurred::BlurScene,
        config::BlurConfig,
        context::{BlurContext, ListSpec, RenderGpu},
    },
    render::{RenderStats, VulkanRenderer},
    power::PowerState,
    state::{take_presentation_feedback, update_primary_scanout_output, DndIcon, Skarn},
};

mod mirror;

/// The DRM output type used for every CRTC.
pub type SkarnDrmOutput =
    DrmOutput<GbmAllocator<DrmDeviceFd>, GbmFramebufferExporter<DrmDeviceFd>, FrameUserData, DrmDeviceFd>;

/// The DRM output manager type used for every device.
pub type SkarnDrmOutputManager =
    DrmOutputManager<GbmAllocator<DrmDeviceFd>, GbmFramebufferExporter<DrmDeviceFd>, FrameUserData, DrmDeviceFd>;

/// The error type of the DRM compositor's frame operations (`set_format`, `queue_frame`...).
pub(super) type SkarnFrameError = FrameError<io::Error, GbmConvertError, GbmExportError>;

/// Consecutive failed renders or page flips of an output in HDR after which it falls back to
/// SDR ([`Skarn::fall_back_to_sdr`]): a driver may accept the HDR configuration in the
/// `TEST_ONLY` commit of the switch and still reject the real commits, and the recovery loop
/// (device reset, retry) would otherwise never leave the blank screen.
pub const HDR_FALLBACK_ERRORS: u32 = 3;

/// Whether an output in HDR (`hdr`) whose render just failed for the `consecutive_errors`th
/// time in a row should fall back to SDR. Transient failures (inactive device, lost master)
/// are not counted by the caller.
pub fn hdr_fallback_due(hdr: bool, consecutive_errors: u32) -> bool {
    hdr && consecutive_errors >= HDR_FALLBACK_ERRORS
}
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

/// Converted copies of the compositor's pointer image for one output's encoding.
///
/// The cursor plane is `ARGB8888` and filled by a plain copy, so on an HDR output the image is
/// converted on the CPU (`crate::color::math::convert_argb8888`) once per cursor frame and
/// cached here; the cache is dropped whenever the cursor or the colour state changes.
#[derive(Default)]
struct CursorCache {
    generation: u64,
    state: Option<OutputColorState>,
    frames: HashMap<usize, MemoryRenderBuffer>,
}

/// The CPU-converted copy of a client's `wl_shm` cursor buffer in one output's encoding.
///
/// A single entry (a seat shows one cursor surface at a time), keyed by the surface, the
/// buffer, the buffer's commit (object ids are reused once destroyed), the colour state and the
/// output's scale; replaced as soon as any of them changes.
struct ClientCursorCache {
    surface: ObjectId,
    buffer: ObjectId,
    commit: CommitCounter,
    state: OutputColorState,
    scale: u64,
    converted: ClientCursor,
}

/// The pixels of a `wl_shm` `ARGB8888`/`XRGB8888` buffer as a tightly packed `ARGB8888`
/// image (`width * height * 4` bytes, stride removed, `XRGB` alpha forced opaque). `None`
/// for other formats or a buffer description that does not fit `bytes`.
fn tight_argb8888(bytes: &[u8], data: &BufferData) -> Option<Vec<u8>> {
    let opaque = match data.format {
        wl_shm::Format::Argb8888 => false,
        wl_shm::Format::Xrgb8888 => true,
        _ => return None,
    };
    let width = usize::try_from(data.width).ok().filter(|w| *w > 0)?;
    let height = usize::try_from(data.height).ok().filter(|h| *h > 0)?;
    let stride = usize::try_from(data.stride).ok()?;
    let offset = usize::try_from(data.offset).ok()?;
    let row_bytes = width.checked_mul(4)?;
    if stride < row_bytes {
        return None;
    }
    let last_row = offset.checked_add(stride.checked_mul(height - 1)?)?;
    if last_row.checked_add(row_bytes)? > bytes.len() {
        return None;
    }
    let mut out = Vec::with_capacity(row_bytes * height);
    for row in 0..height {
        let start = offset + row * stride;
        out.extend_from_slice(&bytes[start..start + row_bytes]);
    }
    if opaque {
        for px in out.chunks_exact_mut(4) {
            px[3] = 0xff;
        }
    }
    Some(out)
}

/// The frame flags for one render: nothing when direct scanout is disabled; otherwise the
/// defaults plus the environment override, plus `ALLOW_PRIMARY_PLANE_SCANOUT_ANY` in HDR mode
/// (the FP16 swapchain never matches a client's 10-bit PQ buffers, and the plane accepts
/// both, so a fullscreen HDR window can still be scanned out directly).
pub fn frame_flags(disable_direct_scanout: bool, extra: FrameFlags, hdr: bool) -> FrameFlags {
    if disable_direct_scanout {
        return FrameFlags::empty();
    }
    let mut flags = FrameFlags::DEFAULT | extra;
    if hdr {
        flags |= FrameFlags::ALLOW_PRIMARY_PLANE_SCANOUT_ANY;
    }
    flags
}

/// Everything the backend keeps per CRTC.
pub struct SurfaceData {
    /// The Wayland output driven by this CRTC.
    pub output: Output,
    /// The connector driven by this CRTC.
    pub connector: connector::Handle,
    display_handle: DisplayHandle,
    global: Option<GlobalId>,
    /// Where the frames go: on KMS the DRM compositor handle for this CRTC, headless an
    /// offscreen target.
    pub sink: OutputSink,
    /// Per-surface dma-buf feedback (render + scanout tranches).
    pub dmabuf_feedback: Option<SurfaceDmabufFeedback>,
    /// `SKARN_DISABLE_DIRECT_SCANOUT`: never put client buffers on planes.
    pub disable_direct_scanout: bool,
    /// Extra frame flags (`ALLOW_PRIMARY_PLANE_SCANOUT_ANY` when `SKARN_PRIMARY_SCANOUT_ANY` is set).
    pub extra_frame_flags: FrameFlags,
    /// Colour mode, capabilities and the current colour state of the output.
    pub color: OutputColor,
    brightness_scene: Option<super::brightness::Scene>,
    cursor_cache: CursorCache,
    client_cursor_cache: Option<ClientCursorCache>,
    /// What every render of this output cost and why it ran (`damage-stats`, the `skarn::damage`
    /// log target).
    pub damage: DamageStats,
    /// Which elements changed since the last frame, kept at `skarn::damage=trace` only.
    watch: ElementWatch,
    /// The backdrops of the blurred windows and layer surfaces of this output: their pictures, what
    /// keeps them current, and the images they use ([`crate::effects::context`]).
    pub blur: BlurContext,
    /// The sizes of the groups of elements the display keeps padded ([`crate::backend::padding`]),
    /// and the output size and scale they were made for.
    padding: Padding,
    padded_for: Option<(smithay::utils::Size<i32, smithay::utils::Physical>, u64)>,
    /// The pointer image size and scale a warning about the cursor plane was written for.
    cursor_size_warned: Option<(u32, u64)>,
    /// The primary plane's damage bag as of the last frame the accounting read.
    primary_commit: Option<CommitCounter>,
    last_presentation_time: Option<Time<Monotonic>>,
    /// What a render of this output recently took: when the render after a flip starts.
    cost: super::pacing::Cost,
    /// The counters of the `skarn::frames` summary.
    rates: super::pacing::FrameRates,
    vblank_throttle_timer: Option<RegistrationToken>,
    repaint_timer: Option<RegistrationToken>,
    /// A frame was queued and its page flip has not completed yet.
    pending_frame: bool,
    /// A render is already scheduled (idle callback or timer).
    repaint_scheduled: bool,
    /// Something changed while a frame was in flight.
    needs_repaint: bool,
    /// The frame in flight was rendered while something time-based (an animation, a deadline)
    /// wanted a repaint soon: its flip is followed by a render even if nothing else asks.
    followup: bool,
    consecutive_errors: u32,
    last_scanout_stats: Option<ScanoutStats>,
    /// When a slow render was last written to the log.
    last_slow_render: Option<std::time::Instant>,
    /// Why a fullscreen window was last composited and what its buffer and colour were: the
    /// `skarn::frames` line that says so is written when this changes.
    last_scanout_refusal: Option<(pacing::ScanoutRefusal, crate::backend::render_elements::ScanoutFacts)>,
    /// Variable refresh rate mode and state.
    pub vrr: crate::backend::vrr::VrrState,
    /// Tearing page flips (see [`crate::tearing`]).
    pub tearing: Tearing,
    /// Whether the output is lit (DPMS, [`crate::power`]).
    pub power: PowerState,
    /// The frame in flight showed the session lock: its generation and whether the output's
    /// lock surface was in it ([`crate::lock`]).
    lock_queued: Option<(u64, bool)>,
    /// The last locked frame on screen: its generation (0: none yet) and whether the output's
    /// lock surface was in it. What `locked` waits for ([`crate::lock::lock_ready`]).
    lock_presented: (u64, bool),
    /// The output this one shows instead of being a screen of its own ([`crate::mirror`]): it is
    /// in no layout and has no `wl_output`, and its frames are that output's picture.
    pub mirror: Option<String>,
    /// What this output shows, while another mirrors it.
    picture: Option<mirror::Picture>,
    /// The picture could not be drawn (said once).
    picture_failed: bool,
    /// What a mirror's last frame was drawn with.
    mirror_drawn: Option<mirror::Drawn>,
}

/// Tearing on one output: whether it may, and what became of the frame in flight.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Tearing {
    /// `[outputs] tearing`: the output is opted in.
    pub allowed: bool,
    /// The driver has page flips that do not wait for the vertical blank (KMS only).
    pub supported: bool,
    /// The frames are asked to tear now: a window that wants it is fullscreen on the output.
    pub wanted: bool,
    /// The frame in flight was flipped without waiting for the vertical blank.
    pub tore: bool,
}

impl SurfaceData {
    /// Creates the per-CRTC state. `global` is the `wl_output` global, removed on drop; a
    /// mirror has none.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        output: Output,
        connector: connector::Handle,
        display_handle: DisplayHandle,
        global: Option<GlobalId>,
        sink: OutputSink,
        dmabuf_feedback: Option<SurfaceDmabufFeedback>,
        disable_direct_scanout: bool,
        extra_frame_flags: FrameFlags,
        color: OutputColor,
        vrr: crate::backend::vrr::VrrState,
    ) -> Self {
        let blur = BlurContext::named(output.name());
        SurfaceData {
            output,
            connector,
            display_handle,
            global,
            sink,
            dmabuf_feedback,
            disable_direct_scanout,
            extra_frame_flags,
            color,
            brightness_scene: None,
            vrr,
            cursor_cache: CursorCache::default(),
            client_cursor_cache: None,
            damage: DamageStats::default(),
            watch: ElementWatch::default(),
            blur,
            padding: Padding::default(),
            padded_for: None,
            cursor_size_warned: None,
            primary_commit: None,
            last_presentation_time: None,
            cost: Default::default(),
            rates: Default::default(),
            vblank_throttle_timer: None,
            repaint_timer: None,
            pending_frame: false,
            repaint_scheduled: false,
            needs_repaint: false,
            followup: false,
            consecutive_errors: 0,
            last_scanout_stats: None,
            last_slow_render: None,
            last_scanout_refusal: None,
            tearing: Tearing::default(),
            power: PowerState::default(),
            lock_queued: None,
            lock_presented: (0, false),
            mirror: None,
            picture: None,
            picture_failed: false,
            mirror_drawn: None,
        }
    }

    /// Takes a finished render into the cost estimate and the `skarn::frames` counters.
    fn cost_of_render(&mut self, entered: std::time::Instant, outcome: &RenderOutcome, wake: Wake) {
        let now = std::time::Instant::now();
        let cost = now.saturating_duration_since(entered);
        if outcome.rendered {
            self.cost.record(cost);
            if cost >= pacing::SLOW_RENDER
                && self
                    .last_slow_render
                    .map_or(true, |last| now.saturating_duration_since(last) >= pacing::SLOW_RENDER_EVERY)
                && tracing::enabled!(target: "skarn::frames", tracing::Level::DEBUG)
            {
                self.last_slow_render = Some(now);
                tracing::debug!(
                    target: "skarn::frames",
                    "{}: a slow render, {:.2} ms: {}",
                    self.output.name(),
                    cost.as_secs_f64() * 1000.0,
                    outcome.stages.describe()
                );
            }
        }
        self.rates.render(
            now,
            &RenderNote {
                wake,
                rendered: outcome.rendered,
                primary: outcome.primary,
                cursor_plane: outcome.cursor_plane,
                pointer: outcome.pointer,
                refusal: outcome.refusal,
                scanout: outcome.scanout,
                cost,
                stages: outcome.stages,
            },
        );
        self.log_frames(now);
    }

    /// Writes the `skarn::frames` summary when a second of it is complete.
    fn log_frames(&mut self, now: std::time::Instant) {
        if !tracing::enabled!(target: "skarn::frames", tracing::Level::DEBUG) {
            return;
        }
        let refresh = self.output.current_mode().map(|mode| mode.refresh).unwrap_or(0);
        if let Some(line) = self.rates.take_summary(now, &self.output.name(), refresh) {
            tracing::debug!(target: "skarn::frames", "{line}");
        }
    }

    /// Whether a render is scheduled or a frame is in flight.
    pub fn is_busy(&self) -> bool {
        self.pending_frame || self.repaint_scheduled
    }

    /// Whether a queued frame is waiting for its page flip to complete.
    pub fn frame_pending(&self) -> bool {
        self.pending_frame
    }

    /// The pointer image of `frame` in this output's encoding: the frame's own buffer in SDR
    /// mode, a cached CPU-converted copy (8-bit PQ / BT.2020) in HDR mode.
    pub fn cursor_buffer(&mut self, frame: &CursorFrame) -> MemoryRenderBuffer {
        let state = self.color.state;
        if !state.is_hdr() {
            return frame.buffer.clone();
        }
        let cache = &mut self.cursor_cache;
        if cache.generation != frame.generation || cache.state != Some(state) {
            cache.frames.clear();
            cache.generation = frame.generation;
            cache.state = Some(state);
        }
        cache
            .frames
            .entry(frame.index)
            .or_insert_with(|| {
                let pixels = convert_argb8888(&frame.pixels, &state);
                MemoryRenderBuffer::from_slice(
                    &pixels,
                    Fourcc::Argb8888,
                    (frame.width as i32, frame.height as i32),
                    1,
                    Transform::Normal,
                    None,
                )
            })
            .clone()
    }

    /// A client cursor `surface` resampled on the CPU to the physical size it has at the output's
    /// scale and converted to this output's encoding, so it can go on the cursor plane like the
    /// compositor's own image (cached per buffer commit).
    ///
    /// The plane shows a buffer at exactly its own size, and a client's image almost never has
    /// that: an X11 program's 24 px at buffer scale 1, a Wayland client's 48 px at scale 2, on an
    /// output at 1.5, are drawn at 36 px, and a scaled element is composited into the primary
    /// plane, so every pointer movement over such a window redrew a part of the screen.
    ///
    /// `None` when the surface needs nothing (an sRGB image on an output that shows it as it is,
    /// at the output's scale: it is drawn as a surface tree, which the plane takes as is), when it
    /// cannot be converted here (dma-buf buffers, non-sRGB descriptions, subsurfaces, a transform:
    /// those are composited) or when the surface has no buffer.
    pub fn client_cursor_buffer(&mut self, surface: &WlSurface, output_scale: f64) -> Option<ClientCursor> {
        let state = self.color.state;
        if !surface.alive() {
            return None;
        }
        let (buffer, commit, scale, transform, passthrough) = with_states(surface, |states| {
            let source = ColorManagementState::surface_description_in(states).unwrap_or(ImageDescription::SDR_SRGB);
            if source != ImageDescription::SDR_SRGB {
                return None;
            }
            let renderer_state = states.data_map.get::<RendererSurfaceStateUserData>()?.lock().ok()?;
            let buffer: &WlBuffer = renderer_state.buffer()?;
            Some((
                buffer.clone(),
                renderer_state.current_commit(),
                renderer_state.buffer_scale(),
                renderer_state.buffer_transform(),
                state.is_passthrough(&source),
            ))
        })?;
        if transform != Transform::Normal || !get_children(surface).is_empty() {
            return None;
        }
        if passthrough && f64::from(scale) == output_scale {
            return None;
        }
        let key = (surface.id(), buffer.id());
        if let Some(cache) = self.client_cursor_cache.as_ref() {
            if cache.surface == key.0
                && cache.buffer == key.1
                && cache.commit == commit
                && cache.state == state
                && cache.scale == output_scale.to_bits()
            {
                return Some(cache.converted.clone());
            }
        }
        let (pixels, width, height) = with_buffer_contents(&buffer, |ptr, len, data| {
            // SAFETY: `with_buffer_contents` maps the pool for the duration of the closure and
            // guarantees `ptr` points to `len` readable bytes; the slice is only read and does
            // not outlive the closure.
            let bytes = unsafe { std::slice::from_raw_parts(ptr, len) };
            tight_argb8888(bytes, &data).map(|pixels| (pixels, data.width, data.height))
        })
        .ok()??;
        // An X client's cursor is in X pixels: XWayland's client scale maps it back, as its windows.
        let client_scale = surface
            .client()
            .and_then(|client| {
                client
                    .get_data::<smithay::xwayland::XWaylandClientData>()
                    .map(|data| data.compositor_state.client_scale())
            })
            .unwrap_or(1.0);
        let (logical, physical) =
            crate::cursor::client_cursor_sizes((width, height), scale, client_scale, output_scale);
        let resampled = crate::cursor::resample_argb8888(&pixels, (width, height), physical);
        let converted = ClientCursor {
            buffer: MemoryRenderBuffer::from_slice(
                &convert_argb8888(&resampled, &state),
                Fourcc::Argb8888,
                physical,
                1,
                Transform::Normal,
                None,
            ),
            px: physical.into(),
            logical: logical.into(),
        };
        self.client_cursor_cache = Some(ClientCursorCache {
            surface: key.0,
            buffer: key.1,
            commit,
            state,
            scale: output_scale.to_bits(),
            converted: converted.clone(),
        });
        Some(converted)
    }

    /// Marks the output as needing a repaint; returns `true` if a render must be scheduled now.
    /// Never for an output that is off: it renders nothing until it is switched on.
    pub fn request_repaint(&mut self) -> bool {
        if self.power.is_off() {
            return false;
        }
        self.needs_repaint = true;
        self.rates.requested(std::time::Instant::now());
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
        self.followup = false;
        self.consecutive_errors = 0;
    }

    /// Forgets the scheduled render of an output that was switched off, and returns the repaint
    /// and vblank-throttle timers to remove: nothing renders for it until it is back on.
    pub(crate) fn stop_repainting(&mut self) -> Vec<RegistrationToken> {
        self.repaint_scheduled = false;
        self.needs_repaint = false;
        self.vblank_throttle_timer
            .take()
            .into_iter()
            .chain(self.repaint_timer.take())
            .collect()
    }

    /// The timer tokens that still reference this surface. They must be removed from the event
    /// loop before the surface is dropped, or a stale vblank/repaint callback could fire into a
    /// new surface created for the same CRTC.
    pub(crate) fn take_timers(&mut self) -> Vec<RegistrationToken> {
        self.vblank_throttle_timer
            .take()
            .into_iter()
            .chain(self.repaint_timer.take())
            .chain(self.color.auto_timer.take())
            .chain(self.color.metadata_timer.take())
            .chain(self.sink.headless_mut().and_then(|sink| sink.frame_timer.take()))
            .collect()
    }
}

impl Drop for SurfaceData {
    fn drop(&mut self) {
        // Removing the global locks the Wayland state. If this drop runs while the thread is
        // already unwinding from a panic, that lock may be poisoned by the very panic being
        // unwound, and panicking here would turn a recoverable crash into an abort (with a
        // core dump and no useful message). The display is being torn down anyway.
        if std::thread::panicking() {
            return;
        }
        if let Some(global) = self.global.take() {
            self.display_handle.remove_global::<Skarn>(global);
        }
    }
}

/// Why a render or page flip did not succeed.
pub enum RenderFailure {
    /// The session is paused; rendering resumes on activation.
    DeviceInactive,
    /// Transient (`EACCES` while another master is active, swapchain exhausted): retry later.
    Retry,
    /// The atomic test failed (connector/CRTC state changed underneath us): reset the device.
    TestFailed,
    /// Anything else: log and back off.
    Other(String),
    /// The GPU is gone (Vulkan `DEVICE_LOST`): Skarn ends, since nothing it would render or
    /// test from here on means anything. Retrying would only leave a frozen screen behind.
    DeviceLost,
}

/// A renderer error met while doing `what`: a lost device is [`RenderFailure::DeviceLost`],
/// anything else is logged and retried.
pub(super) fn renderer_failure(what: &str, err: &crate::render::VulkanError) -> RenderFailure {
    if err.is_device_lost() {
        RenderFailure::DeviceLost
    } else {
        RenderFailure::Other(format!("{what}: {err}"))
    }
}

impl RenderFailure {
    /// Whether the failure says nothing about what was attempted (the device is inactive or
    /// not ours right now) and the same operation is expected to succeed later.
    pub(super) fn is_transient(&self) -> bool {
        matches!(self, RenderFailure::DeviceInactive | RenderFailure::Retry)
    }
}

pub(super) fn classify_frame_error(err: &SkarnFrameError) -> RenderFailure {
    match err {
        FrameError::DrmError(DrmError::DeviceInactive) => RenderFailure::DeviceInactive,
        FrameError::DrmError(DrmError::Access(DrmAccessError { source, .. }))
            if matches!(source.kind(), io::ErrorKind::PermissionDenied | io::ErrorKind::Interrupted) =>
        {
            RenderFailure::Retry
        }
        FrameError::DrmError(DrmError::TestFailed(_)) => RenderFailure::TestFailed,
        FrameError::EmptyFrame | FrameError::NoFreeSlotsError => RenderFailure::Retry,
        other => RenderFailure::Other(other.to_string()),
    }
}

pub(super) fn classify_render_error(err: &SkarnRenderFrameError) -> RenderFailure {
    match err {
        RenderFrameError::PrepareFrame(err) => classify_frame_error(err),
        RenderFrameError::RenderFrame(OutputDamageTrackerError::Rendering(err)) => renderer_failure("renderer error", err),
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
    /// What the window elements contained (HDR content, fullscreen description).
    content: OutputContent,
    /// Surfaces whose primary scanout output changed with this frame.
    output_changed_surfaces: Vec<WlSurface>,
    /// Blur jobs waited for the next turn (the per-turn budget): the frame after this one owes them a
    /// repaint, or their backdrops stay a frame stale until something else draws.
    blur_deferred: bool,
    /// VRR goes off after a delay: a frame must come back then, even on an idle output.
    vrr_wake: Option<Duration>,
    /// What the frame did to the planes, for the `skarn::frames` summary.
    cursor_plane: bool,
    primary: Primary,
    pointer: bool,
    /// Why the pointer was drawn into the primary plane, when it was.
    refusal: Option<CursorRefusal>,
    /// Why a fullscreen window was composited, when it was.
    scanout: Option<pacing::ScanoutRefusal>,
    /// Where the render's time went.
    stages: pacing::Stages,
    /// The picture the output's mirrors show changed.
    picture_changed: bool,
}

/// The parts of the compositor state a render pass reads.
struct RenderContext<'a> {
    space: &'a Space<Window>,
    pointer_location: Point<f64, Logical>,
    cursor_status: &'a CursorImageStatus,
    dnd_icon: Option<&'a DndIcon>,
    cursor_frame: &'a CursorFrame,
    decorations: &'a mut crate::decor::Decorations,
    // For the overlays; the context is gone before the output's captures render, which need
    // the capture state mutably.
    ui: &'a mut crate::ui::Ui,
    capture: &'a crate::capture::CaptureState,
    /// The panel, whose bands go into the list (02 §11.1).
    panel: &'a mut crate::panel::Panel,
    /// `[blur]`: whether backdrops are built and the look they get.
    blur: &'a BlurConfig,
    /// The monotonic time of the render.
    now: Duration,
    /// What is animating, and the instant the frame is for (its target time).
    anim: &'a crate::anim::Anim,
    anim_now: Duration,
    /// The window drag's snap ghost ([`crate::snap`]).
    snap: &'a mut crate::snap::SnapState,
    /// The largest buffer of the device's cursor plane.
    cursor_plane_max: Option<(u32, u32)>,
    /// Another output mirrors this one: what it shows is kept as a picture.
    mirrored: bool,
    /// The output is shown magnified ([`crate::zoom`]).
    zoom: Option<crate::zoom::Zoom>,
    /// `[general] linear_blending`.
    linear_blending: bool,
}

/// Copies the render state of the pointer element in `elements` to the id of `surface` (the
/// client cursor surface it was converted from), unless the surface has a state of its own.
fn mirror_pointer_state(states: &mut RenderElementStates, elements: &[SkarnRenderElement], surface: &WlSurface) {
    let surface_id = Id::from_wayland_resource(surface);
    if states.states.contains_key(&surface_id) {
        return;
    }
    let pointer_state = elements.iter().find_map(|element| match element {
        SkarnRenderElement::Texture(pointer) if pointer.kind() == Kind::Cursor => {
            states.element_render_state(pointer.id().clone())
        }
        _ => None,
    });
    if let Some(state) = pointer_state {
        states.states.insert(surface_id, state);
    }
}

/// The primary scanout output currently recorded on every surface of the windows on `output`.
fn primary_scanout_outputs(space: &Space<Window>, output: &Output) -> HashMap<ObjectId, (WlSurface, Option<Output>)> {
    let mut outputs = HashMap::new();
    for window in space.elements_for_output(output) {
        window.with_surfaces(|surface, states| {
            outputs.insert(
                surface.id(),
                (surface.clone(), surface_primary_scanout_output(surface, states)),
            );
        });
    }
    outputs
}

/// Renders one frame for `surface`; the caller owns the borrows of the shared state.
/// Draws the next frame of `surface`. `renderer` is the one Skarn composes with; `presenter`
/// the renderer of the output's own GPU where that is another one
/// ([`crate::backend::transfer`]), `None` otherwise.
fn render_frame(
    surface: &mut SurfaceData,
    renderer: &mut VulkanRenderer,
    presenter: Option<&mut VulkanRenderer>,
    context: RenderContext<'_>,
    wake: Wake,
) -> Result<RenderOutcome, RenderFailure> {
    let started = std::time::Instant::now();
    let _ = renderer.take_times();
    let mut stages = pacing::Stages::default();
    let output = surface.output.clone();
    let Some(output_geometry) = context.space.output_geometry(&output) else {
        return Err(RenderFailure::Other("output is not mapped".into()));
    };
    // Before composing: the frame this produces is committed with the new refresh rate mode.
    let fullscreen = crate::shell::fullscreen_window(&output).is_some();
    let vrr_wake = surface.sink.drm().and_then(|drm_output| {
        crate::backend::vrr::apply(&mut surface.vrr, drm_output, &output.name(), fullscreen, started)
    });
    // Tearing, only on an output that is opted in and only for a fullscreen window that asks:
    // the frames from here on may be flipped without waiting for the vertical blank.
    let tearing = crate::tearing::wanted(
        surface.tearing.allowed,
        surface.tearing.supported,
        crate::shell::fullscreen_window(&output)
            .and_then(|window| smithay::wayland::seat::WaylandFocus::wl_surface(&window).map(|surface| crate::tearing::surface_hint(&surface))),
    );
    if tearing != surface.tearing.wanted {
        surface.tearing.wanted = tearing;
        info!(output = output.name(), tearing, "tearing {}", if tearing { "on for the fullscreen window" } else { "off" });
        if let Some(drm_output) = surface.sink.drm() {
            drm_output.with_compositor(|compositor| compositor.use_tearing(tearing));
        }
    }
    let scale = Scale::from(output.current_scale().fractional_scale());
    let color_state = surface.color.state;
    renderer.set_output_color(color_state);

    let mut custom: Vec<SkarnRenderElement> = Vec::new();
    let pointer_location = context.pointer_location;
    let mut client_cursor: Option<ClientCursor> = None;
    let mut pointer_shown = false;
    let mut pointer_check: Option<CursorCheck> = None;
    let output_size = output.current_mode().map(|mode| (mode.size.w, mode.size.h)).unwrap_or_default();
    if output_geometry.to_f64().contains(pointer_location) {
        let cursor_position = pointer_location - output_geometry.loc.to_f64();
        let cursor_buffer = surface.cursor_buffer(context.cursor_frame);
        if let CursorImageStatus::Surface(cursor_surface) = context.cursor_status {
            client_cursor = surface.client_cursor_buffer(cursor_surface, scale.x);
        }
        let pointer = pointer_elements(
            renderer,
            context.cursor_status,
            context.cursor_frame,
            &cursor_buffer,
            client_cursor.as_ref(),
            cursor_position,
            scale,
            &color_state,
        );
        pointer_shown = !pointer.is_empty();
        if pointer_shown {
            // What is known of the image, to say why it is not on the cursor plane when it is not.
            let (size, rect, exact_size) = match context.cursor_status {
                CursorImageStatus::Named(_) => {
                    let (at, _, _) = crate::backend::render_elements::named_cursor_placement(
                        context.cursor_frame,
                        cursor_position,
                        scale,
                    );
                    let (w, h) = (context.cursor_frame.width, context.cursor_frame.height);
                    (
                        (w, h),
                        (at.x, at.y, w as i32, h as i32),
                        crate::backend::render_elements::fits_cursor_plane(w, scale.x),
                    )
                }
                _ => {
                    let at = cursor_position.to_physical(scale).to_i32_round::<i32>();
                    ((0, 0), (at.x, at.y, 0, 0), true)
                }
            };
            pointer_check = Some(CursorCheck {
                planes_allowed: true,
                named: matches!(context.cursor_status, CursorImageStatus::Named(_)),
                converted: client_cursor.is_some(),
                exact_size,
                size,
                plane_max: context.cursor_plane_max,
                rect,
                output: output_size,
            });
        }
        // An image the plane cannot take is composited: say so once, since it costs the pointer its
        // plane (`docs/ARCHITECTURE.md`, "Damage and frame accounting").
        if matches!(context.cursor_status, CursorImageStatus::Named(_)) && pointer_shown {
            let key = (context.cursor_frame.width, scale.x.to_bits());
            if surface.cursor_size_warned != Some(key) && !crate::backend::render_elements::fits_cursor_plane(key.0, scale.x)
            {
                surface.cursor_size_warned = Some(key);
                warn!(
                    output = output.name(),
                    pixels = key.0,
                    scale = scale.x,
                    "the pointer image is not drawn at its pixel size at this scale, so it cannot go on the cursor plane"
                );
            }
        }
        custom.extend(pointer);
        if let Some(icon) = context.dnd_icon.filter(|icon| icon.surface.alive()) {
            let icon_position = (cursor_position + icon.offset.to_f64())
                .to_physical(scale)
                .to_i32_round::<i32>();
            custom.extend(surface_tree_elements(
                renderer,
                &icon.surface,
                icon_position,
                scale,
                Kind::Unspecified,
                &color_state,
            ));
        }
    }
    // The panel's bands, while it has surfaces: the secure band with the overlays, the others in
    // the scene.
    stages.parts.pointer = started.elapsed();
    let mut part = std::time::Instant::now();
    let mut lap = |slot: &mut Duration| {
        let now = std::time::Instant::now();
        *slot = now - part;
        part = now;
    };
    let mut shell = context
        .panel
        .scene(context.now, false)
        .map(|scene| scene.with_thumbnails(context.capture));
    if let Some(shell) = shell.as_mut() {
        shell.begin(&output, renderer, context.decorations);
    }
    // Skarn's own overlays: behind the pointer, in front of every client. Captures build their
    // own lists and never see them.
    lap(&mut stages.parts.panel);
    let mut overlay = OverlayContext {
        ui: context.ui,
        capture: context.capture,
        decorations: &mut *context.decorations,
    };
    custom.extend(overlay_elements(&mut overlay, &output, renderer, scale, &color_state, shell.as_mut()));
    lap(&mut stages.parts.overlays);

    let mode_size = output.current_mode().map(|mode| mode.size).unwrap_or_default();
    let list_size = output.current_transform().invert().transform_size(mode_size);
    // The blurred surfaces' backdrops: none when `[blur] enabled = false` or the device cannot draw
    // FP16 (what they held is given back at once).
    let blurring = context.blur.enabled && renderer.blur_supported();
    if !blurring {
        surface.blur.release_all();
    }
    let mut marks = Vec::new();
    // Only while something animates: an idle output builds the list it always built.
    let anim_scene = context
        .anim
        .is_active_on(&output.name())
        .then(|| crate::anim::AnimScene::new(context.anim, context.anim_now));
    let (elements, clear_color, content) = {
        let mut blur_scene = blurring.then(|| {
            BlurScene::new(
                &mut surface.blur,
                context.blur,
                ListSpec {
                    scale,
                    size: list_size,
                    color: color_state,
                },
            )
        });
        output_elements(
            &output,
            context.space,
            context.decorations,
            custom,
            renderer,
            &color_state,
            shell.as_mut(),
            &mut marks,
            blur_scene.as_mut(),
            anim_scene.as_ref(),
        )
    };
    // The snap ghost, beneath the window being dragged (display only: never in a capture).
    let (mut elements, mut content) = (elements, content);
    let config = context.decorations.config();
    let (accent, radius) = (config.accent, config.corner_radius as f32);
    if let Some((window, ghost)) = context.snap.ghost_elements(
        &output.name(),
        output_geometry.loc,
        scale,
        context.anim_now,
        accent,
        radius,
        &color_state,
    ) {
        crate::snap::insert_ghost(&mut elements, &mut marks, &mut content.xray_start, &window, ghost);
    }
    lap(&mut stages.parts.windows);
    // Groups that keep their size, so what appears in front of the windows does not redraw them.
    if surface.padded_for != Some((list_size, scale.x.to_bits())) {
        surface.padding.reset();
        surface.padded_for = Some((list_size, scale.x.to_bits()));
    }
    let elements = surface.padding.apply(elements, &marks, scale, list_size);
    if let Some(shell) = shell.as_mut() {
        shell.end(&output, renderer, context.decorations);
    }

    lap(&mut stages.parts.rest);
    // The final display resolve: the output's brightness, and the night light unless this frame
    // shows real HDR content that is to stay exact. With one, nothing is scanned out directly.
    let presentation = surface.color.presentation(content.hdr_content);
    // The part of the composed scene a zoomed output shows, in the scene's pixels.
    let view = context
        .zoom
        .map(|zoom| crate::zoom::view(output.current_transform().transform_size(mode_size), zoom.factor, zoom.focus));
    // Blending in linear light, where it is asked for: the list is composed in the output's
    // linear working state and encoded once. Never a frame that shows real HDR content: such a
    // frame is composed as it always was, so that content stays what its metadata says to the
    // bit. Nor one a fullscreen window covers, which is scanned out directly where it can be.
    let linear = crate::backend::render_elements::blends_linear(
        context.linear_blending,
        content.hdr_content,
        content.fullscreen_window,
        renderer,
    );
    let resolved = !presentation.is_identity() || view.is_some() || linear;
    let flags = frame_flags(surface.disable_direct_scanout || resolved, surface.extra_frame_flags, color_state.is_hdr());
    stages.elements = started.elapsed();
    let blur_started = std::time::Instant::now();

    // The blur's two phases (contract §5.2): what changed behind each backdrop, on the CPU, before
    // anything looks at the list's damage; then the GPU work, before the frame that samples it.
    let mut blur_deferred = false;
    // What the jobs' chains drew (`damage-stats`' `blur` pass): not the frame's own draws, which are
    // counted from the next `take_stats` on.
    let mut chains = RenderStats::default();
    if blurring {
        let _ = renderer.take_stats();
        let xray_start = content.xray_start.map_or(elements.len(), |start| padded_index(&elements, start));
        let now = std::time::Instant::now();
        surface.blur.track(&elements, xray_start, clear_color, now);
        let mut gpu = RenderGpu {
            renderer: &mut *renderer,
            color: color_state,
        };
        let executed = surface.blur.execute(&mut gpu, &elements, clear_color, now);
        blur_deferred = executed.deferred > 0;
        chains = renderer.take_stats();
    }
    stages.blur = blur_started.elapsed();

    let changed = if tracing::enabled!(target: "skarn::damage", tracing::Level::TRACE) {
        surface.watch.changed(&elements, scale)
    } else {
        Vec::new()
    };
    // Only this render's draws are counted: whatever the renderer did before was not this frame's.
    let _ = renderer.take_stats();
    let compose_started = std::time::Instant::now();
    let SinkFrame {
        rendered,
        states,
        planes,
    } = if !resolved {
        surface.brightness_scene = None;
        surface
            .sink
            .render_frame(renderer, presenter, &elements, clear_color, flags, &mut surface.primary_commit)?
    } else {
        let (resolved, states) = super::brightness::compose(
            &mut surface.brightness_scene, renderer, &output, &elements, clear_color, presentation, view, linear,
        )?;
        let mut frame =
            surface
                .sink
                .render_frame(renderer, presenter, &[resolved], clear_color, flags, &mut surface.primary_commit)?;
        // Feedback still belongs to the original surfaces, all composited in the scene.
        frame.states = states;
        frame
    };
    stages.compose = compose_started.elapsed();
    let scissored = Scissored::from_render(&renderer.take_stats()).with_chains(&chains);
    // What the output shows, for the outputs that mirror it: drawn after the frame, so behind
    // it on the GPU, from the same list. A picture that cannot be drawn costs the mirrors
    // their picture, never this output its frame.
    let mut picture_changed = false;
    if context.mirrored {
        match mirror::Picture::update(
            &mut surface.picture,
            renderer,
            &output,
            color_state,
            &elements,
            clear_color,
            mirror::Told {
                hdr_content: content.hdr_content,
                lock: content.lock,
                view,
            },
        ) {
            Ok(changed) => {
                picture_changed = changed;
                surface.picture_failed = false;
            }
            Err(err) => {
                if !std::mem::replace(&mut surface.picture_failed, true) {
                    warn!(output = output.name(), "cannot draw the picture the output's mirrors show: {err}");
                }
            }
        }
        let _ = renderer.take_stats();
    } else {
        surface.picture = None;
    }
    let output_px = output
        .current_mode()
        .map(|mode| u64::try_from(mode.size.w).unwrap_or(0) * u64::try_from(mode.size.h).unwrap_or(0))
        .unwrap_or(0);
    // Why the pointer is in the primary plane's frame, when it is (KMS only: a headless sink has no
    // planes to refuse it).
    let refusal = match pointer_check {
        Some(mut check) if !planes.cursor_plane && surface.sink.drm().is_some() => {
            check.planes_allowed = flags.contains(FrameFlags::ALLOW_CURSOR_PLANE_SCANOUT) && !resolved;
            Some(pacing::cursor_refusal(&check))
        }
        _ => None,
    };
    // A fullscreen window the frame composited instead of scanning out (KMS only), and why.
    let scanout = (rendered && fullscreen && surface.sink.drm().is_some() && planes.primary != Primary::Scanout)
        .then(|| {
            crate::backend::render_elements::scanout_check(
                &elements,
                !flags.is_empty() && !resolved,
                &states,
            )
        })
        .flatten()
        .map(|check| pacing::scanout_refusal(&check));
    // The facts to read the refusal with, once per change: it is the log that says which of the
    // conditions failed (the buffer's format and modifier against the output's encoding, the
    // plane's verdict) when the summary only counts them.
    if rendered && fullscreen && surface.sink.drm().is_some() && tracing::enabled!(target: "skarn::frames", tracing::Level::DEBUG) {
        match scanout {
            Some(refusal) => {
                if let Some(facts) = crate::backend::render_elements::scanout_facts(&elements, renderer, &color_state, &states) {
                    if surface.last_scanout_refusal.as_ref() != Some(&(refusal, facts.clone())) {
                        debug!(
                            target: "skarn::frames",
                            output = output.name(),
                            reason = refusal.name(),
                            buffer = ?facts.buffer,
                            window = facts.source,
                            display = facts.output,
                            in_output_encoding = facts.passthrough,
                            plane_state = facts.state,
                            swapchain = ?surface.sink.drm().map(|drm| drm.with_compositor(|compositor| compositor.format())),
                            "a fullscreen window is composited instead of scanned out"
                        );
                        surface.last_scanout_refusal = Some((refusal, facts));
                    }
                }
            }
            None => {
                if surface.last_scanout_refusal.take().is_some() {
                    debug!(target: "skarn::frames", output = output.name(), "the fullscreen window is scanned out");
                }
            }
        }
    }
    surface.damage.render(&FrameNote {
        output: &output.name(),
        output_px,
        wake,
        rendered,
        planes: &planes,
        scissored,
        pointer: pointer_shown,
        changed: &changed,
    });
    // The sink's result is gone: `elements` may be moved into the frame user data now.

    // A converted client cursor is drawn from a memory buffer with its own element id: mirror
    // its state under the surface's id so the surface keeps its primary scanout output (frame
    // callbacks at full rate) and its presentation feedback flags.
    let mut states = states;
    if let (Some(_), CursorImageStatus::Surface(cursor_surface)) = (client_cursor.as_ref(), context.cursor_status) {
        mirror_pointer_state(&mut states, &elements, cursor_surface);
    }

    let previous_outputs = primary_scanout_outputs(context.space, &output);
    update_primary_scanout_output(context.space, &output, context.cursor_status, context.dnd_icon, &states);
    let output_changed_surfaces: Vec<WlSurface> = primary_scanout_outputs(context.space, &output)
        .into_iter()
        .filter(|(id, (_, now))| previous_outputs.get(id).map(|(_, before)| before != now).unwrap_or(true))
        .map(|(_, (surface, _))| surface)
        .collect();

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
        let queue_started = std::time::Instant::now();
        surface.sink.queue_frame(FrameUserData {
            presentation_feedback: Some(presentation_feedback),
            elements,
        })?;
        stages.queue = queue_started.elapsed();
        // Whether this one tore: its flip is reported at once, not at the vertical blank.
        surface.tearing.tore = surface.tearing.wanted
            && surface
                .sink
                .drm()
                .is_some_and(|drm_output| drm_output.with_compositor(|compositor| compositor.tore()));
        surface.pending_frame = true;
        surface.rates.queued(std::time::Instant::now());
        surface.damage.submitted();
        // Whether the frame shows the lock, for `locked` once it is on screen.
        surface.lock_queued = content.lock;
    } else {
        // Nothing changed on screen, so no frame is queued and no flip will report this one: the
        // feedback the surfaces asked for with their commits is answered now (their update was
        // not shown, there was nothing to show), or it waits for the next frame that is queued and
        // a client that paces itself on it (a browser sends its next frame once the last one was
        // reported) stops until the pointer moves.
        take_presentation_feedback(context.space, &output, context.cursor_status, &states).discarded();
    }

    stages.renderer = renderer.take_times();
    stages.after = started
        .elapsed()
        .saturating_sub(stages.elements + stages.blur + stages.compose + stages.queue);
    Ok(RenderOutcome {
        stages,
        rendered,
        states,
        content,
        output_changed_surfaces,
        blur_deferred,
        vrr_wake,
        cursor_plane: planes.cursor_plane,
        primary: planes.primary,
        pointer: pointer_shown,
        refusal,
        scanout,
        picture_changed,
    })
}

impl Skarn {
    /// The last locked frame `output` presented: its lock generation (0: none) and whether its
    /// lock surface was in it. `None` for an output without backend state.
    pub(crate) fn lock_presented(&self, output: &Output) -> Option<(u64, bool)> {
        let id = output.user_data().get::<OutputId>()?;
        self.backend
            .devices
            .get(&id.node)?
            .surfaces
            .get(&id.crtc)
            .map(|surface| surface.lock_presented)
    }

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

    /// Requests a repaint of `output` in `delay`, whatever happens until then (a one-shot timer
    /// that nothing cancels: at worst it asks for a frame nobody needed).
    fn repaint_output_after(&mut self, output: &Output, delay: Duration) {
        let output = output.clone();
        let timer = Timer::from_duration(delay);
        if let Err(err) = self.handle.insert_source(timer, move |_, _, state| {
            state.schedule_repaint_output(&output);
            TimeoutAction::Drop
        }) {
            error!("failed to schedule a delayed repaint: {err}");
        }
    }

    /// Requests a repaint of the outputs showing `surface` (all outputs when unknown).
    pub fn schedule_repaint_for_surface(&mut self, surface: &WlSurface) {
        // A layer surface belongs to exactly one output.
        if let Some((output, _)) = self.layer_for_surface(surface) {
            self.schedule_repaint_output(&output);
            return;
        }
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

    /// Drops the swapchain buffers of the outputs showing `surface` (all outputs when
    /// unknown) so their next frame is redrawn completely; used when something the damage
    /// tracker cannot see changed, such as the surface's image description.
    pub fn reset_buffers_for_surface(&mut self, surface: &WlSurface) {
        let outputs = self
            .window_for_surface_tree(surface)
            .map(|window| self.space.outputs_for_element(&window))
            .filter(|outputs| !outputs.is_empty());
        match outputs {
            Some(outputs) => {
                for output in outputs {
                    self.backend.reset_buffers(&output);
                }
            }
            None => self.backend.reset_device_buffers(None),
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
                // The device was not ours for a while: its images may be gone (contract §5.4, the
                // renderer's generation).
                surface.blur.invalidate();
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

    pub(crate) fn schedule_render_now(&mut self, node: DrmNode, crtc: crtc::Handle) {
        self.handle.insert_idle(move |state| {
            let now = state.clock.now();
            state.render_surface(node, crtc, now, Wake::Repaint);
        });
        // Idle callbacks only run once the loop wakes up, and a pending one does not wake it.
        // On KMS some device always has something to say soon enough; a headless Skarn with no
        // client may have nothing at all, and would not draw its first frame until one connects.
        if self.backend.is_headless() {
            self.loop_signal.wakeup();
        }
    }

    /// Schedules a render of `crtc` after `delay`, targeting `frame_target`.
    fn schedule_render_after(
        &mut self,
        node: DrmNode,
        crtc: crtc::Handle,
        delay: Duration,
        frame_target: Time<Monotonic>,
        wake: Wake,
    ) {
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
            state.render_surface(node, crtc, frame_target, wake);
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
    pub fn render_surface(&mut self, node: DrmNode, crtc: crtc::Handle, frame_target: Time<Monotonic>, wake: Wake) {
        // What this render costs is counted from here: the timer fired, the frame is not committed.
        let entered = std::time::Instant::now();
        let Some(output) = self
            .backend
            .devices
            .get_mut(&node)
            .and_then(|device| device.surfaces.get_mut(&crtc))
            .and_then(|surface| {
                surface.repaint_scheduled = false;
                surface.repaint_timer = None;
                surface.needs_repaint = false;
                // An output that is off shows nothing: no render, no capture (its pacer runs the
                // clients' frame callbacks).
                (!surface.power.is_off()).then(|| surface.output.clone())
            })
        else {
            return;
        };

        // A mirror shows another output's picture: it has no scene of its own.
        let mirror = self
            .backend
            .devices
            .get(&node)
            .and_then(|device| device.surfaces.get(&crtc))
            .and_then(|surface| surface.mirror.clone());
        if let Some(source) = mirror {
            self.render_mirror_surface(node, crtc, &output, &source, frame_target);
            return;
        }

        // A client cursor surface that died (client exit, surface destroyed) would otherwise
        // leave the pointer invisible until the next motion event replaces the status.
        if matches!(&self.client_cursor, smithay::input::pointer::CursorImageStatus::Surface(s) if !smithay::utils::IsAlive::alive(s))
        {
            self.client_cursor = smithay::input::pointer::CursorImageStatus::default_named();
            self.refresh_cursor_status();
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
        // Animations that ended by this frame's time end now; the other outputs' last animated
        // frame is replaced by the settled one.
        if self.anim_prune(frame_target.into()) && self.space.outputs().count() > 1 {
            self.schedule_repaint_all();
        }
        let now = self.clock.now();
        let cursor_scale = output.current_scale().fractional_scale();
        let cursor_icon = match &self.cursor_status {
            smithay::input::pointer::CursorImageStatus::Named(icon) => *icon,
            _ => smithay::input::pointer::CursorIcon::Default,
        };
        let cursor_frame = self.backend.cursor.icon(cursor_icon, cursor_scale, now.into());
        let cursor_animation = self.backend.cursor.next_frame_delay(cursor_icon, cursor_scale, now.into());
        let mirrored = self.is_mirrored(&output.name());
        let zoom = self.zoom_for_frame(&output);

        // The output's GPU and, where that is another, the one Skarn composes on.
        let primary = self.backend.primary_node;
        let Some((device, composer)) = super::device_and_composer(&mut self.backend.devices, primary, node) else {
            return;
        };
        let Some(surface) = device.surfaces.get_mut(&crtc) else {
            return;
        };
        if surface.pending_frame {
            // A page flip is still in flight; the vblank handler schedules the next render.
            surface.needs_repaint = true;
            surface.damage.wakeups.deferred += 1;
            surface.rates.deferred(entered);
            return;
        }

        let started = std::time::Instant::now();
        // The pointer of an output of another GPU is in the picture that GPU is handed: there
        // is no cursor plane to make an image for.
        let cursor_plane_max = device.kms.as_ref().filter(|_| composer.is_none()).map(|kms| {
            let size = kms.drm_output_manager.device().cursor_size();
            (size.w, size.h)
        });
        let context = RenderContext {
            space: &self.space,
            pointer_location: self.pointer.current_location(),
            cursor_status: &self.cursor_status,
            dnd_icon: self.dnd_icon.as_ref(),
            cursor_frame: &cursor_frame,
            decorations: &mut self.decorations,
            ui: &mut self.ui,
            capture: &self.capture,
            panel: &mut self.panel,
            blur: self.effects.blur(),
            now: now.into(),
            anim: &self.anim,
            anim_now: frame_target.into(),
            snap: &mut self.snap,
            cursor_plane_max,
            mirrored,
            zoom,
            linear_blending: self.config.general.linear_blending,
        };
        let (renderer, presenter) = match composer {
            Some(composer) => (composer, Some(&mut device.renderer)),
            None => (&mut device.renderer, None),
        };
        let result = render_frame(surface, renderer, presenter, context, wake);
        let frame_duration = frame_duration(&output);

        match result {
            Ok(mut outcome) => {
                outcome.stages.before = started.saturating_duration_since(entered);
                let dmabuf_feedback = surface.dmabuf_feedback.clone();
                surface.consecutive_errors = 0;
                surface.cost_of_render(entered, &outcome, wake);
                surface.color.hdr_content = outcome.content.hdr_content;
                surface.color.set_fullscreen_content(outcome.content.fullscreen, std::time::Instant::now());
                self.post_repaint(&output, frame_target, dmabuf_feedback, &outcome.states);
                // The panel's damage and frame count (A30), and what its surfaces want now that
                // they were drawn: the wall clock's resolution (A15), the repaints they asked for.
                self.panel.frame_done(&output.name(), outcome.rendered);
                self.panel_host_flush();
                for surface in &outcome.output_changed_surfaces {
                    crate::color::protocol::ColorManagementState::surface_output_changed(self, surface);
                }
                // Captures of the output draw what this frame shows, behind it on the GPU: the
                // frame is queued already, so they never delay its flip.
                self.capture_after_output_render(node, crtc, frame_target.into());
                // Its mirrors show what it shows now.
                if outcome.picture_changed {
                    self.schedule_repaint_mirrors(&output.name());
                }
                trace!(output = output.name(), elapsed = ?started.elapsed(), rendered = outcome.rendered, "rendered");
                if let Some(wait) = outcome.vrr_wake {
                    self.repaint_output_after(&output, wait);
                }

                // Whether something time-based needs a repaint, rendered or not: an animated
                // cursor, a commit-timing deadline, a panel surface that animates.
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
                let mut delay = match (animation, commit_deadline) {
                    (Some(a), Some(b)) => Some(a.min(b)),
                    (Some(a), None) | (None, Some(a)) => Some(a),
                    (None, None) => None,
                };
                // An animation on this output: the next frame is drawn at the refresh, and the
                // frame after the last animated one is the settled one (the animation is over by
                // then, so nothing asks for a frame after it).
                if self.anim.is_active_on(&output.name()) || self.snap.animating_on(&output.name(), frame_target.into()) {
                    delay = Some(delay.map_or(frame_duration, |delay| delay.min(frame_duration)));
                }
                // Blur jobs the budget left for this turn: one more frame finishes them.
                if outcome.blur_deferred {
                    delay = Some(delay.map_or(frame_duration, |delay| delay.min(frame_duration)));
                }
                // A panel surface that animates, or changes at a later instant (02 §10.2): within
                // a frame this render loop draws it, further away the panel's own timer wakes for
                // it, so an idle output renders nothing in between.
                let now_mono: Duration = now.into();
                if let Some(at) = self.panel.host.wish(&output.name()) {
                    let wait = at.saturating_sub(now_mono);
                    if wait <= frame_duration {
                        delay = Some(delay.map_or(wait, |delay| delay.min(wait)));
                    } else {
                        self.panel_wake_at(at);
                    }
                }
                if outcome.rendered {
                    // A frame is on its way: what wants a repaint soon is drawn by the render
                    // after its flip, which only runs when something asks for it (a request
                    // that came while the flip was in flight, or this).
                    if let Some(surface) = self
                        .backend
                        .devices
                        .get_mut(&node)
                        .and_then(|device| device.surfaces.get_mut(&crtc))
                    {
                        surface.followup = delay.is_some();
                    }
                    // A headless output has no vblank: a timer stands in for it.
                    self.arm_headless_frame_timer(node, crtc, frame_target, frame_duration);
                    // The vblank handler schedules the next render (and applies a colour
                    // state the content may request now).
                    self.update_auto_hdr(node, crtc);
                    return;
                }

                // Nothing changed: stay idle unless something time-based needs a repaint.
                if let Some(delay) = delay {
                    // Bounded by one frame: while this timer is armed the surface counts as
                    // busy, so input-driven repaints wait for it instead of rendering at once.
                    let delay = delay.clamp(frame_duration / 4, frame_duration);
                    self.schedule_render_after(node, crtc, delay, now + delay, Wake::Animation);
                }
                // After the scheduling above: a colour state change applied right away
                // requests its own repaint only if none is scheduled yet.
                self.update_auto_hdr(node, crtc);
            }
            Err(failure) => {
                // Captures render whether or not the display took the frame, but not while the
                // session is paused.
                if !matches!(failure, RenderFailure::DeviceInactive) {
                    self.capture_after_output_render(node, crtc, frame_target.into());
                }
                self.render_failed(node, crtc, &output, failure, frame_duration);
            }
        }
    }

    /// What follows a render of `output` that failed: a retry later, a reset of the device, HDR
    /// given up after too many, or the end of the session when the GPU is lost.
    fn render_failed(
        &mut self,
        node: DrmNode,
        crtc: crtc::Handle,
        output: &Output,
        failure: RenderFailure,
        frame_duration: Duration,
    ) {
        let device = self.backend.devices.get_mut(&node);
        let surface = device.as_ref().and_then(|d| d.surfaces.get(&crtc));
        let errors = surface.map(|s| s.consecutive_errors).unwrap_or(0);
        let hdr = surface.map(|s| s.color.state.is_hdr()).unwrap_or(false);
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
                if let Some(kms) = self.backend.devices.get_mut(&node).and_then(|device| device.kms.as_mut()) {
                    if let Err(err) = kms.drm_output_manager.device_mut().reset_state() {
                        error!("failed to reset the drm device: {err}");
                    }
                }
                // The reset disabled every connector: check the colour properties
                // again once a frame is on screen.
                self.mark_color_reapply(node);
                self.bump_errors_and_retry(node, crtc, frame_duration, errors);
                // `reset_state` disabled every connector of the device: the sibling
                // outputs need a full frame too, not just the one that failed.
                self.schedule_repaint_all();
                // An HDR configuration the driver keeps rejecting at commit time would
                // loop through reset and retry forever: give up on HDR instead.
                if hdr_fallback_due(hdr, errors.saturating_add(1)) {
                    self.fall_back_to_sdr(node, crtc, "atomic test failed repeatedly");
                }
            }
            RenderFailure::Other(message) => {
                error!(output = output.name(), "rendering failed: {message}");
                self.bump_errors_and_retry(node, crtc, frame_duration, errors);
                if hdr_fallback_due(hdr, errors.saturating_add(1)) {
                    self.fall_back_to_sdr(node, crtc, &message);
                }
            }
            RenderFailure::DeviceLost => {
                error!(
                    output = output.name(),
                    "the GPU was lost (the kernel log may say why: an NVRM Xid line); stopping"
                );
                self.backend.fatal = Some(format!("the GPU was lost while rendering {}", output.name()));
                self.running = false;
                self.loop_signal.stop();
            }
        }
    }

    /// Stands in for the vblank of a headless output whose frame was just queued: a timer
    /// calls [`Skarn::frame_finish`] when the frame is due ([`headless_frame_delay`]). Nothing
    /// for a KMS output, whose page flip does it.
    fn arm_headless_frame_timer(
        &mut self,
        node: DrmNode,
        crtc: crtc::Handle,
        frame_target: Time<Monotonic>,
        frame_duration: Duration,
    ) {
        let Some(sink) = self
            .backend
            .devices
            .get_mut(&node)
            .and_then(|device| device.surfaces.get_mut(&crtc))
            .and_then(|surface| surface.sink.headless_mut())
        else {
            return;
        };
        if let Some(previous) = sink.frame_timer.take() {
            self.handle.remove(previous);
        }
        let delay = headless_frame_delay(self.clock.now(), frame_target, frame_duration);
        let timer = Timer::from_duration(delay);
        let token = self.handle.insert_source(timer, move |_, _, state| {
            if let Some(sink) = state
                .backend
                .devices
                .get_mut(&node)
                .and_then(|device| device.surfaces.get_mut(&crtc))
                .and_then(|surface| surface.sink.headless_mut())
            {
                sink.frame_timer = None;
            }
            state.frame_finish(node, crtc, &mut None);
            TimeoutAction::Drop
        });
        match token {
            Ok(token) => sink.frame_timer = Some(token),
            Err(err) => {
                // Without its "vblank" the output would wait for the frame for ever.
                error!("failed to arm the headless frame timer: {err}");
                self.frame_finish(node, crtc, &mut None);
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
        self.schedule_render_after(node, crtc, delay, now + delay, Wake::Retry);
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
        // A frame that tore was shown at once, from wherever the scan was: not at a vertical
        // blank, and its client is told so.
        let tore = std::mem::take(&mut surface.tearing.tore);
        let flags = if tore {
            flags.difference(wp_presentation_feedback::Kind::Vsync)
        } else {
            flags
        };

        // Throttle vblanks that arrive implausibly early (seen on some drivers after a modeset).
        // Not with variable refresh rate: a frame is shown when it is committed, at any time after
        // the shortest interval, so how far apart two flips are says nothing of a display that runs
        // too fast. Nor for a frame that tore, whose flip is done as soon as it is asked for.
        let vrr_on = surface
            .sink
            .drm()
            .is_some_and(|drm_output| drm_output.with_compositor(|compositor| compositor.vrr_enabled()));
        if let Some(last) = surface.last_presentation_time.filter(|_| !vrr_on && !tore) {
            let remaining = frame_duration.saturating_sub(Time::elapsed(&last, presented_at));
            if remaining > frame_duration / 2 {
                surface.rates.flip(std::time::Instant::now(), frame_duration, true);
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
        surface.rates.flip(std::time::Instant::now(), frame_duration, false);
        surface.log_frames(std::time::Instant::now());

        // A colour state change requested while the flip was in flight (or a connector
        // property check after a reset) is applied now that no frame is pending.
        let mut color_change: Option<(OutputColorState, ColorChangeReason)> = None;
        // Whether a render must follow the flip. A failed flip is retried by one; after a good
        // one the output goes idle unless something changed while it was in flight or something
        // time-based wants a repaint soon: a render that finds nothing to draw costs the loop's
        // time (the element list, the damage) and, at every flip, doubled the loop's wakeups.
        let mut render_next = true;
        let schedule = match surface.sink.frame_submitted() {
            Ok(user_data) => {
                surface.damage.flipped();
                let followup = std::mem::take(&mut surface.followup);
                render_next = surface.needs_repaint || followup;
                // Dropping `user_data` releases the previous frame's elements and buffers.
                if let Some(FrameUserData {
                    presentation_feedback: Some(mut feedback),
                    ..
                }) = user_data
                {
                    feedback.presented(presented_at, Refresh::fixed(frame_duration), sequence as u64, flags);
                }
                if let Some(lock) = surface.lock_queued.take() {
                    surface.lock_presented = lock;
                }
                color_change = match surface.color.pending.take() {
                    Some(pending) => Some((pending.target, pending.reason)),
                    None if surface.color.reapply => Some((surface.color.state, ColorChangeReason::Session)),
                    None => None,
                };
                true
            }
            Err((failure, err)) => match failure {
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
                // Only a render reports it, never a frame submission.
                RenderFailure::DeviceLost => {
                    error!(output = output.name(), "frame submission error: {err}");
                    true
                }
            },
        };

        if !schedule {
            return;
        }
        if let Some((target, reason)) = color_change {
            self.apply_color_state(node, crtc, target, reason);
        }
        // A locked frame on screen may be the last one `locked` waited for.
        self.lock_check();
        // An output switched off while this frame was on its way goes off now that no flip is
        // in flight, and renders nothing more.
        if self.power_flip_done(node, crtc) {
            return;
        }

        // Render the next frame a bit before the next vblank so clients that react to the
        // frame callback / presentation feedback we just sent can still make it.
        if !render_next {
            trace!(?crtc, "flip done, nothing to draw: idle");
            return;
        }
        let next_frame_target = presented_at + frame_duration;
        // Late enough for the clients' answers to the frame callbacks, early enough that what this
        // output's renders cost leaves the frame committed before the next vblank (`pacing`). The
        // time since the vblank counts: the flip event is handled after it.
        let cost = self
            .backend
            .devices
            .get(&node)
            .and_then(|device| device.surfaces.get(&crtc))
            .map(|surface| surface.cost.estimate())
            .unwrap_or_default();
        let since_vblank = Time::elapsed(&presented_at, self.clock.now());
        // After a frame that tore there is no vertical blank to aim at: the next one is drawn
        // as soon as there is something to draw.
        let repaint_delay = if tore {
            Duration::ZERO
        } else {
            pacing::repaint_delay(frame_duration, cost, since_vblank)
        };
        trace!(?crtc, ?repaint_delay, ?cost, "scheduling repaint after vblank");
        self.schedule_render_after(node, crtc, repaint_delay, next_frame_target, Wake::AfterFlip);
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

/// How long after `now` the frame of a headless output that was rendered for `frame_target`
/// counts as presented: at its target when that is still ahead (the renders [`Skarn::frame_finish`]
/// schedules at 0.6 of a frame, so the output keeps its refresh rate), else one frame from now,
/// as a KMS output that was idle shows a frame at the next vblank.
pub(crate) fn headless_frame_delay(
    now: Time<Monotonic>,
    frame_target: Time<Monotonic>,
    frame_duration: Duration,
) -> Duration {
    let ahead = Time::elapsed(&now, frame_target);
    if ahead.is_zero() {
        frame_duration
    } else {
        ahead.min(frame_duration)
    }
}

/// Logs the swapchain format and modifiers picked for an output.
pub fn log_swapchain_format(output_name: &str, drm_output: &SkarnDrmOutput) {
    let (format, modifiers) = drm_output.with_compositor(|compositor| {
        (compositor.format(), compositor.modifiers().to_vec())
    });
    info!(output = output_name, ?format, ?modifiers, "primary plane swapchain");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hdr_frames_allow_primary_scanout_of_any_format() {
        let sdr = frame_flags(false, FrameFlags::empty(), false);
        assert_eq!(sdr, FrameFlags::DEFAULT);
        assert!(!sdr.contains(FrameFlags::ALLOW_PRIMARY_PLANE_SCANOUT_ANY));
        let hdr = frame_flags(false, FrameFlags::empty(), true);
        assert!(hdr.contains(FrameFlags::DEFAULT));
        assert!(hdr.contains(FrameFlags::ALLOW_PRIMARY_PLANE_SCANOUT_ANY));
        // The environment override applies to SDR as well.
        let forced = frame_flags(false, FrameFlags::ALLOW_PRIMARY_PLANE_SCANOUT_ANY, false);
        assert!(forced.contains(FrameFlags::ALLOW_PRIMARY_PLANE_SCANOUT_ANY));
        // Direct scanout disabled: nothing, whatever the mode.
        assert_eq!(frame_flags(true, FrameFlags::ALLOW_PRIMARY_PLANE_SCANOUT_ANY, true), FrameFlags::empty());
    }

    #[test]
    fn hdr_falls_back_after_repeated_failures() {
        // The first two failures keep retrying, the third one gives up on HDR.
        for errors in 1..HDR_FALLBACK_ERRORS {
            assert!(!hdr_fallback_due(true, errors), "{errors} errors");
        }
        assert!(hdr_fallback_due(true, HDR_FALLBACK_ERRORS));
        // A fallback whose SDR switch did not apply keeps being requested.
        assert!(hdr_fallback_due(true, HDR_FALLBACK_ERRORS + 1));
        assert!(hdr_fallback_due(true, u32::MAX));
        // Nothing to fall back from in SDR, however long the failure streak.
        assert!(!hdr_fallback_due(false, HDR_FALLBACK_ERRORS));
        assert!(!hdr_fallback_due(false, u32::MAX));
        assert!(!hdr_fallback_due(true, 0));
    }

    #[test]
    fn transient_failures_are_classified() {
        assert!(classify_frame_error(&FrameError::DrmError(DrmError::DeviceInactive)).is_transient());
        assert!(classify_frame_error(&FrameError::NoFreeSlotsError).is_transient());
        assert!(!classify_frame_error(&FrameError::DrmError(DrmError::NoPlane)).is_transient());
        assert!(!RenderFailure::TestFailed.is_transient());
        assert!(!RenderFailure::Other("rejected".into()).is_transient());
    }

    #[test]
    fn a_lost_device_is_fatal_on_kms_too() {
        use crate::render::VulkanError;
        use ash::vk;
        let lost: SkarnRenderFrameError =
            RenderFrameError::RenderFrame(OutputDamageTrackerError::Rendering(VulkanError::Vk(vk::Result::ERROR_DEVICE_LOST)));
        assert!(matches!(classify_render_error(&lost), RenderFailure::DeviceLost));
        let other: SkarnRenderFrameError = RenderFrameError::RenderFrame(OutputDamageTrackerError::Rendering(
            VulkanError::Vk(vk::Result::ERROR_OUT_OF_DEVICE_MEMORY),
        ));
        assert!(matches!(classify_render_error(&other), RenderFailure::Other(_)));
    }

    #[test]
    fn headless_frames_are_presented_at_their_target_or_a_frame_later() {
        let frame = Duration::from_micros(16_667);
        let at = |micros: u64| Time::<Monotonic>::from(Duration::from_micros(micros));
        // Rendered at 0.6 of a frame for the next "vblank": presented at the vblank.
        assert_eq!(
            headless_frame_delay(at(10_000), at(16_667), frame),
            Duration::from_micros(6_667)
        );
        // Rendered on demand (the target is now, or already past): one frame later.
        assert_eq!(headless_frame_delay(at(10_000), at(10_000), frame), frame);
        assert_eq!(headless_frame_delay(at(10_000), at(9_000), frame), frame);
        // A target further away than a frame never holds the output up for longer.
        assert_eq!(headless_frame_delay(at(0), at(1_000_000), frame), frame);
    }

    fn shm(format: wl_shm::Format, width: i32, height: i32, stride: i32, offset: i32) -> BufferData {
        BufferData {
            offset,
            width,
            height,
            stride,
            format,
        }
    }

    #[test]
    fn shm_cursor_pixels_are_packed_respecting_stride_and_format() {
        // 2x2 image, stride 12 (one pixel of padding per row), offset 4.
        let mut pool = vec![0xee; 4];
        for row in 0..2u8 {
            for col in 0..2u8 {
                pool.extend_from_slice(&[row * 16 + col, 0x22, 0x33, 0x40 + row]);
            }
            pool.extend_from_slice(&[0xaa; 4]);
        }
        let argb = tight_argb8888(&pool, &shm(wl_shm::Format::Argb8888, 2, 2, 12, 4)).expect("argb");
        assert_eq!(argb, vec![0, 0x22, 0x33, 0x40, 1, 0x22, 0x33, 0x40, 16, 0x22, 0x33, 0x41, 17, 0x22, 0x33, 0x41]);
        let xrgb = tight_argb8888(&pool, &shm(wl_shm::Format::Xrgb8888, 2, 2, 12, 4)).expect("xrgb");
        assert!(xrgb.chunks_exact(4).all(|px| px[3] == 0xff));
        assert_eq!(&xrgb[0..3], &[0, 0x22, 0x33]);
        // Rejected: other formats, a stride shorter than a row, a buffer past the pool end,
        // empty images, negative values.
        assert!(tight_argb8888(&pool, &shm(wl_shm::Format::Abgr8888, 2, 2, 12, 4)).is_none());
        assert!(tight_argb8888(&pool, &shm(wl_shm::Format::Argb8888, 2, 2, 4, 4)).is_none());
        assert!(tight_argb8888(&pool, &shm(wl_shm::Format::Argb8888, 2, 3, 12, 4)).is_none());
        assert!(tight_argb8888(&pool, &shm(wl_shm::Format::Argb8888, 0, 2, 12, 4)).is_none());
        assert!(tight_argb8888(&pool, &shm(wl_shm::Format::Argb8888, 2, 2, 12, -4)).is_none());
        // Exactly fitting is fine.
        assert!(tight_argb8888(&pool[..24], &shm(wl_shm::Format::Argb8888, 2, 2, 12, 4)).is_some());
    }
}
