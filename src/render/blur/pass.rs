//! Running the blur chain on the GPU: [`VulkanRenderer::blur_chain`].
//!
//! One chain is one command buffer from the frame ring, recorded and submitted on its own, with
//! no CPU wait: `2 * levels - 1` small render passes (dynamic rendering, one quad each) over
//! the textures of a [`BlurImages`], in the order [`BlurPlan::passes`] gives. The shaders are
//! `shaders/blur_down.frag` and `blur_up.frag`; `reference.rs` is what they must equal.
//!
//! # Synchronisation
//!
//! * `S` (level 0) was rendered by an earlier submit whose release barrier made it readable by
//!   fragment shaders; submission order on the one queue orders this chain after it, as it does
//!   any later frame that samples an offscreen texture. A frame that redraws part of `S` later
//!   acquires it from `SHADER_READ_ONLY_OPTIMAL` and so waits for this chain's reads (its
//!   acquire barrier's first scope holds fragment-shader reads).
//! * Every level the chain writes is **discarded and fully rewritten**: its acquire barrier goes
//!   from `UNDEFINED` to `COLOR_ATTACHMENT_OPTIMAL` (no content to keep, so nothing is
//!   decompressed or copied) and waits for whatever sampled or wrote it before (the previous
//!   chain, or a display frame sampling `B`: write after read); the release barrier after its
//!   pass makes the pixels visible to the next pass and, for level 1, to the display frame.
//! * Down passes write levels `1 ..= P`; up passes then write levels `P - 1` down to 1 *in place*
//!   (the down result of a level is dead once the next level has been built from it), so `B`
//!   is level 1 and no level needs a second image. Between passes every level rests in
//!   `SHADER_READ_ONLY_OPTIMAL`; nothing is ever sampled while it is a colour attachment.
//! * Nothing here waits for a fence or the timeline: a busy ring grows (`acquire_slot`) up to
//!   `MAX_FRAME_SLOTS` before any CPU wait, and the test in `selftest.rs` counts the waits.

use ash::vk;
use smithay::backend::renderer::TextureFilter;
use smithay::utils::{Physical, Size};

use super::plan::{BlurPlan, Pass, PassKind};
use super::BlurImages;
use crate::render::frame::{self, image_barrier, Pass as StatPass};
use crate::render::pipeline::{PushConstants, BLUR_FORMAT};
use crate::render::{VulkanError, VulkanRenderer};

/// The `mvp` that maps the unit quad onto the whole render target: `(0, 0)` to the top-left
/// corner, `(1, 1)` to the bottom-right (Vulkan's clip space has y down).
const FULL_TARGET: [f32; 16] = [
    2.0, 0.0, 0.0, 0.0, // column 0
    0.0, 2.0, 0.0, 0.0, // column 1
    0.0, 0.0, 1.0, 0.0, // column 2
    -1.0, -1.0, 0.0, 1.0, // column 3
];

/// The size of a pass's render area: the valid size of the level it writes plus one texel, so
/// that the texel a bilinear tap at the very edge reads with weight 0 is defined too (a
/// never-written half float may be a NaN, and `0 * NaN` is one), but never more than the level
/// holds.
fn written_extent(valid: (u32, u32), allocated: Size<i32, smithay::utils::Buffer>) -> vk::Extent2D {
    vk::Extent2D {
        width: (valid.0 + 1).min(allocated.w as u32),
        height: (valid.1 + 1).min(allocated.h as u32),
    }
}

/// The barrier that takes a level that is about to be overwritten to `COLOR_ATTACHMENT_OPTIMAL`.
fn discard_barrier(image: vk::Image) -> vk::ImageMemoryBarrier2<'static> {
    image_barrier(
        image,
        vk::ImageLayout::UNDEFINED,
        vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL,
        vk::QUEUE_FAMILY_IGNORED,
        vk::QUEUE_FAMILY_IGNORED,
        vk::PipelineStageFlags2::FRAGMENT_SHADER
            | vk::PipelineStageFlags2::TRANSFER
            | vk::PipelineStageFlags2::COLOR_ATTACHMENT_OUTPUT,
        vk::AccessFlags2::SHADER_SAMPLED_READ
            | vk::AccessFlags2::TRANSFER_READ
            | vk::AccessFlags2::COLOR_ATTACHMENT_WRITE,
        vk::PipelineStageFlags2::COLOR_ATTACHMENT_OUTPUT,
        vk::AccessFlags2::COLOR_ATTACHMENT_WRITE,
    )
}

impl VulkanRenderer {
    /// Runs the blur chain over `images`: down passes into levels `1 ..= plan.levels`, then up
    /// passes back to level 1, which ends up holding `B` (what [`BlurImages::backdrop`] returns).
    ///
    /// `valid` is the size of the region `S` holds, in physical pixels (at most the images'
    /// size): every tap clamps to it and its level-by-level halving (`ceil(n / 2^i)`), so the
    /// edge of the region repeats instead of reading what lies beyond. `S` must hold the scene
    /// over `valid` plus one texel where the images are larger (a scene drawn over the whole
    /// of `S` does).
    ///
    /// Records into a slot of the frame ring and submits at once; it neither waits for the
    /// GPU nor makes the CPU wait unless every one of the ring's sixteen slots is in flight. `B`
    /// is ordered after the chain by submission and the release barrier at the end of it, so a
    /// display frame submitted afterwards may sample it with no further synchronisation.
    /// `images` may be dropped as soon as this returns: destruction waits for the GPU.
    ///
    /// # Errors
    ///
    /// `S` has not been drawn yet, the plan needs more levels than the images have, `valid` is
    /// empty or larger than the images, or a Vulkan call failed (the ring is left as it was).
    pub fn blur_chain(
        &mut self,
        images: &BlurImages,
        plan: &BlurPlan,
        valid: Size<i32, Physical>,
    ) -> Result<(), VulkanError> {
        let size = images.size();
        if plan.levels == 0 || plan.levels > images.levels() {
            return Err(VulkanError::Other(format!(
                "a plan of {} levels does not fit images of {}",
                plan.levels,
                images.levels()
            )));
        }
        if valid.w <= 0 || valid.h <= 0 || valid.w > size.w || valid.h > size.h {
            return Err(VulkanError::Other(format!(
                "the valid region {valid:?} is empty or larger than the images ({size:?})"
            )));
        }
        if !images.scene().is_initialized() {
            return Err(VulkanError::Other("the scene of a blur has not been drawn yet".into()));
        }
        self.housekeeping()?;
        let dev = self.device.device.clone();
        let blur = self.pipelines.get_blur(&dev)?;
        let slot = self.acquire_slot()?;
        self.prepare_slot(slot)?;
        let (cb_acquire, cb_render) = (self.slots[slot].cb_acquire, self.slots[slot].cb_render);

        let passes = plan.passes();
        if let Err(err) = self.record_chain(slot, images, &passes, valid, blur) {
            // Abandon the half-recorded buffers (`prepare_slot` begins them anew next time).
            // SAFETY: the slot's previous submit has completed and nothing was submitted.
            unsafe {
                let _ = dev.reset_command_buffer(cb_acquire, vk::CommandBufferResetFlags::empty());
                let _ = dev.reset_command_buffer(cb_render, vk::CommandBufferResetFlags::empty());
            }
            return Err(err);
        }
        // SAFETY: both buffers are recording and no rendering instance is open.
        unsafe {
            dev.end_command_buffer(cb_render)?;
            dev.end_command_buffer(cb_acquire)?;
        }
        let fence = self.slots[slot].fence;
        let value = self.submit(&[cb_acquire, cb_render], fence)?;
        self.slots[slot].value = value;
        self.next_slot = (slot + 1) % self.slots.len();
        // From this submit on the levels hold content and rest in `SHADER_READ_ONLY_OPTIMAL`.
        for level in 1..=plan.levels {
            images.level(level).mark_initialized();
        }
        Ok(())
    }

    /// Records every pass of a chain into the slot's render command buffer.
    fn record_chain(
        &mut self,
        slot: usize,
        images: &BlurImages,
        passes: &[Pass],
        valid: Size<i32, Physical>,
        pipelines: crate::render::pipeline::BlurPipelines,
    ) -> Result<(), VulkanError> {
        let dev = self.device.device.clone();
        let cb = self.slots[slot].cb_render;
        let sampler = self.samplers.get(TextureFilter::Linear, TextureFilter::Linear);
        let layout = self.pipelines.layout;
        let set_layout = self.pipelines.set_layout;
        let valid = (valid.w as u32, valid.h as u32);
        debug_assert_eq!(BLUR_FORMAT, images.level(0).0.vk_format);
        for pass in passes {
            let (src, dst) = (images.level(pass.from), images.level(pass.to));
            let src_valid = BlurPlan::level_size(valid, pass.from);
            let dst_valid = BlurPlan::level_size(valid, pass.to);
            let extent = written_extent(dst_valid, dst.0.size);
            let descriptor = self.slots[slot]
                .descriptors
                .alloc(&dev, set_layout, src.0.view, sampler, src.sample_layout())?;

            let mut pc = PushConstants::new();
            pc.mvp = FULL_TARGET;
            pc.quad_rect = [0.0, 0.0, extent.width as f32, extent.height as f32];
            pc.color = [pass.offset, 0.0, src_valid.0 as f32, src_valid.1 as f32];
            pc.color_params[0] = src.0.size.w as f32;
            pc.color_params[1] = src.0.size.h as f32;

            let attachment = vk::RenderingAttachmentInfo::default()
                .image_view(dst.0.view)
                .image_layout(vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL)
                .load_op(vk::AttachmentLoadOp::DONT_CARE)
                .store_op(vk::AttachmentStoreOp::STORE);
            let attachments = [attachment];
            let area = vk::Rect2D {
                offset: vk::Offset2D { x: 0, y: 0 },
                extent,
            };
            let rendering = vk::RenderingInfo::default()
                .render_area(area)
                .layer_count(1)
                .color_attachments(&attachments);
            let pipeline = match pass.kind {
                PassKind::Down => pipelines.down,
                PassKind::Up => pipelines.up,
            };
            // SAFETY: `cb` is recording outside a rendering instance; every handle is alive (the
            // caller holds `images`) and the pipeline layout is the shared one.
            unsafe {
                frame::cmd_image_barrier(&dev, cb, discard_barrier(dst.0.image));
                dev.cmd_begin_rendering(cb, &rendering);
                dev.cmd_set_viewport(
                    cb,
                    0,
                    &[vk::Viewport {
                        x: 0.0,
                        y: 0.0,
                        width: extent.width as f32,
                        height: extent.height as f32,
                        min_depth: 0.0,
                        max_depth: 1.0,
                    }],
                );
                dev.cmd_set_scissor(cb, 0, &[area]);
                dev.cmd_bind_pipeline(cb, vk::PipelineBindPoint::GRAPHICS, pipeline);
                dev.cmd_bind_descriptor_sets(cb, vk::PipelineBindPoint::GRAPHICS, layout, 0, &[descriptor], &[]);
                dev.cmd_push_constants(
                    cb,
                    layout,
                    vk::ShaderStageFlags::VERTEX | vk::ShaderStageFlags::FRAGMENT,
                    0,
                    pc.as_bytes(),
                );
                dev.cmd_draw(cb, 4, 1, 0, 0);
                dev.cmd_end_rendering(cb);
                frame::cmd_image_barrier(&dev, cb, frame::offscreen_release_barrier(dst.0.image));
            }
            let counted = self.stats.pass_mut(StatPass::Blur);
            counted.draws += 1;
            counted.area += u64::from(extent.width) * u64::from(extent.height);
        }
        Ok(())
    }
}
