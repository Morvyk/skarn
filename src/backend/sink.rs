//! Where an output's frames go: [`OutputSink`].
//!
//! The frame loop in [`crate::backend::surface`] renders, queues and retires frames the same way
//! whatever shows them; only these few operations differ between a CRTC driven through the DRM
//! compositor and an offscreen target (the headless backend adds its arm). Everything that is
//! specific to KMS (modes, planes, connector properties, variable refresh rate) reaches the DRM
//! output through [`OutputSink::drm`] and does nothing for other sinks.

use std::sync::Once;

use smithay::backend::{
    allocator::Fourcc,
    drm::compositor::{FrameFlags, PrimaryPlaneElement},
    renderer::{element::RenderElementStates, Color32F},
};
use tracing::warn;

use super::{
    render_elements::SkarnRenderElement,
    surface::{classify_frame_error, classify_render_error, FrameUserData, RenderFailure, SkarnDrmOutput},
};
use crate::render::VulkanRenderer;

/// The destination of one output's frames.
pub enum OutputSink {
    /// A CRTC, through smithay's DRM compositor (planes, page flips).
    Drm(SkarnDrmOutput),
}

/// What a render produced, independent of the sink.
pub struct SinkFrame {
    /// Something was drawn (a frame must be queued).
    pub rendered: bool,
    /// Presentation states of the elements (for feedback and primary scanout outputs).
    pub states: RenderElementStates,
}

impl OutputSink {
    /// Renders `elements` into the sink's next buffer. The render fence is waited for on the CPU
    /// when the sink cannot hand it on (KMS without in-fences), so the returned frame can always
    /// be queued at once.
    pub fn render_frame(
        &mut self,
        renderer: &mut VulkanRenderer,
        elements: &[SkarnRenderElement],
        clear: Color32F,
        flags: FrameFlags,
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
                Ok(SinkFrame {
                    rendered: !result.is_empty,
                    states: result.states,
                })
            }
        }
    }

    /// Queues the frame rendered last; `data` comes back from [`OutputSink::frame_submitted`]
    /// once the frame is on screen.
    pub fn queue_frame(&mut self, data: FrameUserData) -> Result<(), RenderFailure> {
        match self {
            OutputSink::Drm(drm_output) => drm_output.queue_frame(data).map_err(|err| classify_frame_error(&err)),
        }
    }

    /// Retires the frame that was on its way to the screen and returns its data. A failure
    /// carries the underlying error's text as well, for the log.
    pub fn frame_submitted(&mut self) -> Result<Option<FrameUserData>, (RenderFailure, String)> {
        match self {
            OutputSink::Drm(drm_output) => drm_output
                .frame_submitted()
                .map_err(|err| (classify_frame_error(&err), err.to_string())),
        }
    }

    /// Drops the sink's buffers (their damage history), so the next frame is drawn completely.
    pub fn reset_buffers(&mut self) {
        match self {
            OutputSink::Drm(drm_output) => drm_output.reset_buffers(),
        }
    }

    /// The pixel format frames are rendered in.
    pub fn format(&self) -> Fourcc {
        match self {
            OutputSink::Drm(drm_output) => drm_output.format(),
        }
    }

    /// The DRM output behind a KMS sink.
    pub fn drm(&self) -> Option<&SkarnDrmOutput> {
        match self {
            OutputSink::Drm(drm_output) => Some(drm_output),
        }
    }

    /// The DRM output behind a KMS sink, mutably.
    pub fn drm_mut(&mut self) -> Option<&mut SkarnDrmOutput> {
        match self {
            OutputSink::Drm(drm_output) => Some(drm_output),
        }
    }
}
