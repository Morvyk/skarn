//! Where an output's frames go: [`OutputSink`].
//!
//! The frame loop in [`crate::backend::surface`] renders, queues and retires frames the same way
//! whatever shows them; only these few operations differ between a CRTC driven through the DRM
//! compositor and an offscreen target of the headless backend ([`HeadlessSink`]). Everything
//! that is specific to KMS (modes, planes, connector properties, variable refresh rate) reaches
//! the DRM output through [`OutputSink::drm`] and does nothing for other sinks.

use std::sync::Once;

use ash::vk;
use smithay::{
    backend::{
        allocator::Fourcc,
        drm::{
            compositor::{FrameFlags, PrimaryPlaneElement},
            DrmError,
        },
        renderer::{
            damage::{Error as DamageError, OutputDamageTracker},
            element::RenderElementStates,
            sync::SyncPoint,
            utils::CommitCounter,
            Bind, Color32F, Offscreen,
        },
    },
    output::Output,
    reexports::calloop::RegistrationToken,
    utils::{Buffer as BufferCoords, Physical, Rectangle, Size},
};
use tracing::{trace, warn};

use super::{
    damage::{PlaneUse, Primary},
    render_elements::SkarnRenderElement,
    surface::{classify_frame_error, classify_render_error, FrameUserData, RenderFailure, SkarnDrmOutput},
};
use crate::render::{VulkanError, VulkanRenderer, VulkanTexture};

/// The destination of one output's frames.
// One per output, created once and never moved about: boxing the DRM output would only add an
// indirection to every KMS frame.
#[allow(clippy::large_enum_variant)]
pub enum OutputSink {
    /// A CRTC, through smithay's DRM compositor (planes, page flips).
    Drm(SkarnDrmOutput),
    /// An offscreen target of the headless backend, "flipped" by a timer.
    Headless(HeadlessSink),
}

/// What a render produced, independent of the sink.
pub struct SinkFrame {
    /// Something was drawn (a frame must be queued).
    pub rendered: bool,
    /// Presentation states of the elements (for feedback and primary scanout outputs).
    pub states: RenderElementStates,
    /// What the frame did to the planes and how much of the primary one it painted.
    pub planes: PlaneUse,
}

impl OutputSink {
    /// Renders `elements` into the sink's next buffer. The render fence is waited for on the CPU
    /// when the sink cannot hand it on (KMS without in-fences), so the returned frame can always
    /// be queued at once. `primary_commit` is the accounting's memory of the primary plane's
    /// damage bag: which of its entries the last frame already counted.
    pub fn render_frame(
        &mut self,
        renderer: &mut VulkanRenderer,
        elements: &[SkarnRenderElement],
        clear: Color32F,
        flags: FrameFlags,
        primary_commit: &mut Option<CommitCounter>,
    ) -> Result<SinkFrame, RenderFailure> {
        match self {
            OutputSink::Drm(drm_output) => {
                let result = drm_output
                    .render_frame(renderer, elements, clear, flags)
                    .map_err(|err| classify_render_error(&err))?;
                if result.needs_sync() {
                    static WARN_ONCE: Once = Once::new();
                    WARN_ONCE
                        .call_once(|| warn!("the render fence cannot be exported to KMS; waiting on the CPU instead"));
                    if let PrimaryPlaneElement::Swapchain(ref element) = result.primary_element {
                        if element.sync.wait().is_err() {
                            warn!("interrupted while waiting for the render fence");
                        }
                    }
                }
                // What the frame did to the planes. The swapchain's damage bag gets an entry
                // whenever the primary plane was painted (and only then), newest first.
                let (primary, damage) = match &result.primary_element {
                    PrimaryPlaneElement::Swapchain(element) => {
                        let commit = element.damage.current_commit();
                        let painted = *primary_commit != Some(commit);
                        *primary_commit = Some(commit);
                        let damage = if painted {
                            let newest = element.damage.raw().next();
                            newest.map(|rects| rects.map(as_physical).collect()).unwrap_or_default()
                        } else {
                            Vec::new()
                        };
                        (if painted { Primary::Painted } else { Primary::Untouched }, damage)
                    }
                    PrimaryPlaneElement::Element(_) => (Primary::Scanout, Vec::new()),
                };
                let planes = PlaneUse {
                    primary,
                    damage,
                    overlays: result.overlay_elements.len(),
                    cursor_plane: result.cursor_element.is_some(),
                };
                Ok(SinkFrame {
                    rendered: !result.is_empty,
                    states: result.states,
                    planes,
                })
            }
            OutputSink::Headless(sink) => sink.render_frame(renderer, elements, clear),
        }
    }

    /// Queues the frame rendered last; `data` comes back from [`OutputSink::frame_submitted`]
    /// once the frame is on screen.
    pub fn queue_frame(&mut self, data: FrameUserData) -> Result<(), RenderFailure> {
        match self {
            OutputSink::Drm(drm_output) => drm_output.queue_frame(data).map_err(|err| classify_frame_error(&err)),
            OutputSink::Headless(sink) => {
                sink.queue_frame(data);
                Ok(())
            }
        }
    }

    /// Retires the frame that was on its way to the screen and returns its data. A failure
    /// carries the underlying error's text as well, for the log.
    pub fn frame_submitted(&mut self) -> Result<Option<FrameUserData>, (RenderFailure, String)> {
        match self {
            OutputSink::Drm(drm_output) => drm_output
                .frame_submitted()
                .map_err(|err| (classify_frame_error(&err), err.to_string())),
            OutputSink::Headless(sink) => Ok(sink.frame_submitted()),
        }
    }

    /// Drops the sink's buffers (their damage history), so the next frame is drawn completely.
    pub fn reset_buffers(&mut self) {
        match self {
            OutputSink::Drm(drm_output) => drm_output.reset_buffers(),
            OutputSink::Headless(sink) => sink.reset_buffers(),
        }
    }

    /// Switches what shows the frames off (`on = false`) or back on (01 §11.1). On KMS, off
    /// disables the CRTC and its connector (`DrmCompositor::clear`, a modeset) and on drops the
    /// swapchain's buffers: the next queued frame re-enables the CRTC. A headless sink stops
    /// rendering and its target goes black, which is what a readback shows while it is off.
    /// An inactive device answers [`RenderFailure::DeviceInactive`].
    pub fn set_power(&mut self, on: bool, renderer: &mut VulkanRenderer) -> Result<(), RenderFailure> {
        match self {
            OutputSink::Drm(drm_output) if on => {
                drm_output.reset_buffers();
                Ok(())
            }
            OutputSink::Drm(drm_output) => drm_output
                .with_compositor(|compositor| compositor.clear())
                .map_err(|err| match err {
                    DrmError::DeviceInactive => RenderFailure::DeviceInactive,
                    other => RenderFailure::Other(other.to_string()),
                }),
            OutputSink::Headless(sink) => sink.set_power(on, renderer),
        }
    }

    /// The pixel format frames are rendered in.
    pub fn format(&self) -> Fourcc {
        match self {
            OutputSink::Drm(drm_output) => drm_output.format(),
            OutputSink::Headless(sink) => sink.format,
        }
    }

    /// The DRM output behind a KMS sink.
    pub fn drm(&self) -> Option<&SkarnDrmOutput> {
        match self {
            OutputSink::Drm(drm_output) => Some(drm_output),
            OutputSink::Headless(_) => None,
        }
    }

    /// The DRM output behind a KMS sink, mutably.
    pub fn drm_mut(&mut self) -> Option<&mut SkarnDrmOutput> {
        match self {
            OutputSink::Drm(drm_output) => Some(drm_output),
            OutputSink::Headless(_) => None,
        }
    }

    /// The offscreen target behind a headless sink.
    pub fn headless(&self) -> Option<&HeadlessSink> {
        match self {
            OutputSink::Headless(sink) => Some(sink),
            OutputSink::Drm(_) => None,
        }
    }

    /// The offscreen target behind a headless sink, mutably.
    pub fn headless_mut(&mut self) -> Option<&mut HeadlessSink> {
        match self {
            OutputSink::Headless(sink) => Some(sink),
            OutputSink::Drm(_) => None,
        }
    }
}

/// The formats a headless output renders SDR frames in, in order of preference: 8-bit, as a KMS
/// output without 10-bit support would. The renderer offers only formats with alpha as offscreen
/// targets, so `Xrgb8888` normally gives way to `Argb8888`, whose alpha nothing reads.
pub const HEADLESS_SDR_FORMATS: &[Fourcc] = &[Fourcc::Xrgb8888, Fourcc::Argb8888, Fourcc::Abgr8888];

/// The formats a headless output renders HDR frames in: FP16, PQ-encoded, as the HDR swapchain of
/// a KMS output is (`docs/HDR.md`). Not the 10-bit fall-back KMS has: a readback encodes FP16 as
/// 16-bit PQ, and an HDR output that cannot render FP16 is not HDR-capable at all (04 §4.2).
pub const HEADLESS_HDR_FORMATS: &[Fourcc] = &[Fourcc::Abgr16161616f];

/// The "swapchain" of a headless output: one offscreen target every frame is drawn into, and
/// the frame between [`OutputSink::queue_frame`] and the frame timer that stands in for the
/// vblank (armed by [`crate::backend::surface`] once the frame is queued).
///
/// Every element is composited, as with `SKARN_DISABLE_DIRECT_SCANOUT`: there are no planes.
pub struct HeadlessSink {
    /// The target frames are drawn into. It keeps the last frame, so a frame only redraws what
    /// its damage covers, and it is what the screen shows (readbacks copy it).
    pub(crate) target: VulkanTexture,
    /// The target's format (8-bit in SDR).
    pub(crate) format: Fourcc,
    /// The target's size: the output mode's, before the output's transform.
    pub(crate) size: Size<i32, Physical>,
    /// Follows the output's mode, scale and transform, as the DRM compositor's tracker does.
    damage: OutputDamageTracker,
    /// The target does not hold a complete frame (it is new, or its content was given up by
    /// [`OutputSink::reset_buffers`]): the next frame is drawn completely.
    full_redraw: bool,
    /// The frame between `queue_frame` and its timer, as a KMS output keeps it until the flip.
    queued: Option<FrameUserData>,
    /// The fence of the last render; readbacks wait on it.
    pub(crate) last_sync: Option<SyncPoint>,
    /// The frame timer while it is armed (removed with the output's other timers).
    pub(crate) frame_timer: Option<RegistrationToken>,
    /// Frames that drew something.
    pub rendered: u64,
    /// Frames retired by their timer ("presented").
    pub presented: u64,
    /// The output is on (DPMS, [`crate::power`]): off, nothing is rendered and the target is
    /// black.
    pub powered: bool,
}

impl HeadlessSink {
    /// Allocate before publishing a mode change, retaining the old target if allocation fails.
    pub(crate) fn resize(&mut self, renderer: &mut VulkanRenderer, output: &Output, size: Size<i32, Physical>) -> Result<(), String> {
        if self.size == size { return Ok(()); }
        let target = renderer.create_buffer(self.format, (size.w, size.h).into()).map_err(|e| e.to_string())?;
        self.target = target;
        self.size = size;
        self.damage = OutputDamageTracker::from_output(output);
        self.full_redraw = true;
        if !self.powered { self.clear(renderer).map_err(|_| "cannot clear resized target".to_owned())?; }
        Ok(())
    }

    /// A sink for `output` whose target is `size` (the mode's) in the first of `formats` the
    /// renderer can render into offscreen.
    pub fn new(
        renderer: &mut VulkanRenderer,
        output: &Output,
        size: Size<i32, Physical>,
        formats: &[Fourcc],
    ) -> Result<HeadlessSink, VulkanError> {
        let format = formats
            .iter()
            .copied()
            .find(|format| renderer.offscreen_formats().contains(format))
            .ok_or_else(|| VulkanError::Other(format!("the renderer offers none of {formats:?} as a render target")))?;
        let target = renderer.create_buffer(format, (size.w, size.h).into())?;
        Ok(HeadlessSink {
            target,
            format,
            size,
            damage: OutputDamageTracker::from_output(output),
            full_redraw: true,
            queued: None,
            last_sync: None,
            frame_timer: None,
            rendered: 0,
            presented: 0,
            powered: true,
        })
    }

    /// Switches the target to the first of `formats` the renderer can render into offscreen (the
    /// colour state changed between SDR and HDR, 04 §4.2 "HDR"): a new target of the same size,
    /// a new damage tracker, and the next frame drawn completely. The old target lives on while a
    /// render or readback still uses it (it is retired with its last submit). Unchanged on
    /// failure, whose text is for the log.
    pub(crate) fn set_format(
        &mut self,
        renderer: &mut VulkanRenderer,
        output: &Output,
        formats: &[Fourcc],
    ) -> Result<Fourcc, String> {
        let format = formats
            .iter()
            .copied()
            .find(|format| renderer.offscreen_formats().contains(format))
            .ok_or_else(|| format!("the renderer offers none of {formats:?} as a render target"))?;
        if format == self.format {
            return Ok(format);
        }
        let target = renderer
            .create_buffer(format, (self.size.w, self.size.h).into())
            .map_err(|err| format!("cannot create a {format:?} target: {err}"))?;
        self.target = target;
        self.format = format;
        self.damage = OutputDamageTracker::from_output(output);
        self.full_redraw = true;
        if !self.powered {
            // An output that is off shows black whatever its format; the new target has nothing
            // to read back until something is drawn into it.
            if self.clear(renderer).is_err() {
                warn!("cannot clear the new target of an output that is off");
            }
        }
        Ok(format)
    }

    /// Draws the damaged part of `elements` into the target. A render that draws nothing
    /// queues no frame, as on KMS.
    fn render_frame(
        &mut self,
        renderer: &mut VulkanRenderer,
        elements: &[SkarnRenderElement],
        clear: Color32F,
    ) -> Result<SinkFrame, RenderFailure> {
        if !self.powered {
            // The frame loop does not render an output that is off; nothing to show if it did.
            return Ok(SinkFrame {
                rendered: false,
                states: RenderElementStates::default(),
                planes: PlaneUse::none(),
            });
        }
        // Age 1: the target holds the previous frame. Age 0: it holds nothing to build on.
        let age = if self.full_redraw { 0 } else { 1 };
        let mut framebuffer = renderer.bind(&mut self.target).map_err(|err| headless_failure(&err))?;
        let result = self
            .damage
            .render_output(renderer, &mut framebuffer, age, elements, clear)
            .map_err(|err| match err {
                DamageError::Rendering(err) => headless_failure(&err),
                DamageError::OutputNoMode(_) => RenderFailure::Other("output has no mode".into()),
            })?;
        let rendered = result.damage.is_some();
        let planes = PlaneUse::painted(result.damage.cloned().unwrap_or_default());
        if rendered {
            self.full_redraw = false;
            self.last_sync = Some(result.sync);
            self.rendered += 1;
            trace!(rendered = self.rendered, "headless frame drawn");
        }
        Ok(SinkFrame {
            rendered,
            states: result.states,
            planes,
        })
    }

    /// Keeps the frame until its timer retires it. A frame still queued (its timer went with
    /// the output's scheduling state) is dropped, which tells its clients it was discarded.
    fn queue_frame(&mut self, data: FrameUserData) {
        self.queued = Some(data);
    }

    /// Retires the queued frame. The render must be done before its elements, and with them the
    /// client buffers, are let go (on KMS the flip implies it); a frame duration after the
    /// render it always is, so the wait costs nothing.
    fn frame_submitted(&mut self) -> Option<FrameUserData> {
        let data = self.queued.take()?;
        if let Some(sync) = self.last_sync.as_ref().filter(|sync| !sync.is_reached()) {
            if sync.wait().is_err() {
                warn!("interrupted while waiting for a headless frame's render");
            }
        }
        self.presented += 1;
        Some(data)
    }

    /// Gives up the target's content, so the next frame is drawn completely.
    fn reset_buffers(&mut self) {
        self.full_redraw = true;
    }

    /// Off: no more frames, and the target goes black, as a screen that is off is. On: the next
    /// frame is drawn completely.
    fn set_power(&mut self, on: bool, renderer: &mut VulkanRenderer) -> Result<(), RenderFailure> {
        self.powered = on;
        self.full_redraw = true;
        if on {
            return Ok(());
        }
        self.clear(renderer)
    }

    /// Clears the whole target to black.
    fn clear(&mut self, renderer: &mut VulkanRenderer) -> Result<(), RenderFailure> {
        let mut framebuffer = renderer.bind(&mut self.target).map_err(|err| headless_failure(&err))?;
        // Age 0 and no element: the whole target is cleared.
        let nothing: &[SkarnRenderElement] = &[];
        let result = self
            .damage
            .render_output(renderer, &mut framebuffer, 0, nothing, Color32F::BLACK)
            .map_err(|err| match err {
                DamageError::Rendering(err) => headless_failure(&err),
                DamageError::OutputNoMode(_) => RenderFailure::Other("output has no mode".into()),
            })?;
        self.last_sync = Some(result.sync);
        Ok(())
    }
}

/// A rectangle of the primary plane's damage bag as one of the output's physical pixels. The bag
/// keeps the output's own orientation, which a transform would only turn: the areas are what the
/// accounting counts.
fn as_physical(rect: &Rectangle<i32, BufferCoords>) -> Rectangle<i32, Physical> {
    Rectangle::new((rect.loc.x, rect.loc.y).into(), (rect.size.w, rect.size.h).into())
}

/// How a failed headless render is handled: a lost device ends Skarn (tests must not go on
/// with a dead GPU), anything else is retried like a failed KMS render.
fn headless_failure(err: &VulkanError) -> RenderFailure {
    match err {
        VulkanError::Vk(vk::Result::ERROR_DEVICE_LOST) => RenderFailure::DeviceLost,
        other => RenderFailure::Other(format!("renderer error: {other}")),
    }
}
