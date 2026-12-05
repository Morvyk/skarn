//! Frame recording: dynamic rendering into a bound dma-buf or offscreen texture, quads per
//! damage rectangle, queue-family ownership transfers and the final submit with an exportable
//! fence.
//!
//! Each frame slot owns two command buffers: `cb_acquire` collects the ownership-acquire
//! barriers for the target and for every client dma-buf sampled during the frame (barriers
//! cannot be recorded inside a dynamic rendering instance), `cb_render` holds the rendering
//! itself followed by the release barriers. They are submitted together, in that order.
//!
//! An offscreen texture target never changes queue family: its acquire and release barriers
//! are plain layout transitions between `SHADER_READ_ONLY_OPTIMAL` (where it rests, ready to
//! be sampled or read back) and `COLOR_ATTACHMENT_OPTIMAL`. Every later use of the texture is
//! a submit on the same queue, so these barriers alone order the render before it.

use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use ash::vk;
use smithay::backend::renderer::{sync::SyncPoint, Color32F, ContextId, DebugFlags, Frame, Texture, TextureFilter};
use smithay::utils::{Buffer as BufferCoord, Physical, Point, Rectangle, Size, Transform};

use super::math::{self, Mat3};
use super::pipeline::{Pipelines, PushConstants};
use super::texture::{TargetBacking, TextureKind, VulkanTarget, VulkanTexture};
use super::xform::Xf;
use super::{VulkanError, VulkanRenderer};
use crate::color::math::Conversion;
use super::blur::BlurLook;
use crate::color::ImageDescription;

/// The colour subresource range used for every image.
pub(super) const COLOR_RANGE: vk::ImageSubresourceRange = vk::ImageSubresourceRange {
    aspect_mask: vk::ImageAspectFlags::COLOR,
    base_mip_level: 0,
    level_count: 1,
    base_array_layer: 0,
    layer_count: 1,
};

/// What a draw is for, to tell the work of a frame apart in [`RenderStats`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Pass {
    /// The background clear of the damaged regions.
    Clear,
    /// A solid colour quad.
    Solid,
    /// A textured quad (client surfaces, images, thumbnails).
    Texture,
    /// A drop shadow.
    Shadow,
    /// The composite of a blurred backdrop.
    Backdrop,
    /// A pass of a blur chain (`VulkanRenderer::blur_chain`): not part of any frame, counted with
    /// the frames so that the GPU work a turn asked for is in one place.
    Blur,
}

/// The draws of one kind and the pixels their scissors covered (a pixel drawn twice counts
/// twice: the figure is the fragment work the frame asked for).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PassStats {
    pub draws: u64,
    pub area: u64,
}

/// What the frames drew, per pass: kept by the renderer, read with `take_stats`. Counting is a few
/// integer additions per draw in every build, so the figures are those of the binary that ships.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RenderStats {
    /// Frames begun.
    pub frames: u64,
    pub clear: PassStats,
    pub solid: PassStats,
    pub texture: PassStats,
    pub shadow: PassStats,
    pub backdrop: PassStats,
    pub blur: PassStats,
}

impl RenderStats {
    /// Every pass together.
    pub fn total(&self) -> PassStats {
        let passes = [
            self.clear,
            self.solid,
            self.texture,
            self.shadow,
            self.backdrop,
            self.blur,
        ];
        PassStats {
            draws: passes.iter().map(|pass| pass.draws).sum(),
            area: passes.iter().map(|pass| pass.area).sum(),
        }
    }

    pub(super) fn pass_mut(&mut self, pass: Pass) -> &mut PassStats {
        match pass {
            Pass::Clear => &mut self.clear,
            Pass::Solid => &mut self.solid,
            Pass::Texture => &mut self.texture,
            Pass::Shadow => &mut self.shadow,
            Pass::Backdrop => &mut self.backdrop,
            Pass::Blur => &mut self.blur,
        }
    }
}

/// Where the CPU time of the frames went, per stage: kept by the renderer, read with `take_times`.
/// The CPU waits are the figures to look at: a stage that waits is a stage that is not working
/// (`skarn::frames` prints them next to the render cost).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RenderTimes {
    /// Frames begun.
    pub frames: u64,
    /// Frames that found their slot's previous submit still running and waited for it.
    pub blocked: u64,
    /// Housekeeping and the shm uploads at the start of a frame.
    pub housekeeping: Duration,
    /// Waiting on the CPU for the frame slot's previous submit.
    pub slot_wait: Duration,
    /// `vkQueueSubmit2`.
    pub submit: Duration,
    /// Exporting the frame's fence as a `sync_file`.
    pub export: Duration,
    /// Waiting on the CPU for a client's sync point (a fence that could not go to the GPU).
    pub sync_wait: Duration,
    /// Importing client dma-bufs that were not known yet.
    pub import: Duration,
    /// Everything of a frame from `begin` to the end of `finish` (recording included).
    pub frame: Duration,
}

impl RenderTimes {
    /// Adds `other` to `self`.
    pub fn add(&mut self, other: &RenderTimes) {
        self.frames += other.frames;
        self.blocked += other.blocked;
        self.housekeeping += other.housekeeping;
        self.slot_wait += other.slot_wait;
        self.submit += other.submit;
        self.export += other.export;
        self.sync_wait += other.sync_wait;
        self.import += other.import;
        self.frame += other.frame;
    }
}

/// Builds a synchronization2 image barrier.
#[allow(clippy::too_many_arguments)]
pub(super) fn image_barrier(
    image: vk::Image,
    old_layout: vk::ImageLayout,
    new_layout: vk::ImageLayout,
    src_queue: u32,
    dst_queue: u32,
    src_stage: vk::PipelineStageFlags2,
    src_access: vk::AccessFlags2,
    dst_stage: vk::PipelineStageFlags2,
    dst_access: vk::AccessFlags2,
) -> vk::ImageMemoryBarrier2<'static> {
    vk::ImageMemoryBarrier2::default()
        .src_stage_mask(src_stage)
        .src_access_mask(src_access)
        .dst_stage_mask(dst_stage)
        .dst_access_mask(dst_access)
        .old_layout(old_layout)
        .new_layout(new_layout)
        .src_queue_family_index(src_queue)
        .dst_queue_family_index(dst_queue)
        .image(image)
        .subresource_range(COLOR_RANGE)
}

/// Records a single image barrier.
pub(super) unsafe fn cmd_image_barrier(device: &ash::Device, cb: vk::CommandBuffer, barrier: vk::ImageMemoryBarrier2<'_>) {
    let barriers = [barrier];
    let dep = vk::DependencyInfo::default().image_memory_barriers(&barriers);
    device.cmd_pipeline_barrier2(cb, &dep);
}

/// Acquire barrier for a client dma-buf about to be sampled (foreign -> ours, ends in `GENERAL`).
///
/// The first acquire (`first_use`) transitions out of the image's initial `UNDEFINED` layout;
/// with the foreign queue family as source the driver keeps the externally written content.
/// Afterwards the image lives in `GENERAL` between frames, so the old layout must be `GENERAL`
/// (VUID-VkImageMemoryBarrier2-oldLayout-01197).
pub(super) fn texture_acquire_barrier(
    image: vk::Image,
    queue_family: u32,
    first_use: bool,
) -> vk::ImageMemoryBarrier2<'static> {
    image_barrier(
        image,
        if first_use {
            vk::ImageLayout::UNDEFINED
        } else {
            vk::ImageLayout::GENERAL
        },
        vk::ImageLayout::GENERAL,
        vk::QUEUE_FAMILY_FOREIGN_EXT,
        queue_family,
        vk::PipelineStageFlags2::NONE,
        vk::AccessFlags2::NONE,
        vk::PipelineStageFlags2::FRAGMENT_SHADER | vk::PipelineStageFlags2::TRANSFER,
        vk::AccessFlags2::SHADER_SAMPLED_READ | vk::AccessFlags2::TRANSFER_READ,
    )
}

/// Release barrier for a client dma-buf after sampling (ours -> foreign).
pub(super) fn texture_release_barrier(image: vk::Image, queue_family: u32) -> vk::ImageMemoryBarrier2<'static> {
    image_barrier(
        image,
        vk::ImageLayout::GENERAL,
        vk::ImageLayout::GENERAL,
        queue_family,
        vk::QUEUE_FAMILY_FOREIGN_EXT,
        vk::PipelineStageFlags2::FRAGMENT_SHADER | vk::PipelineStageFlags2::TRANSFER,
        vk::AccessFlags2::SHADER_SAMPLED_READ | vk::AccessFlags2::TRANSFER_READ,
        vk::PipelineStageFlags2::NONE,
        vk::AccessFlags2::NONE,
    )
}

/// Acquire barrier for an offscreen texture about to be rendered into (ends in
/// `COLOR_ATTACHMENT_OPTIMAL`).
///
/// A texture that was rendered into before rests in `SHADER_READ_ONLY_OPTIMAL`; the barrier
/// waits for earlier sampling and readbacks of it (write after read) and keeps its content,
/// which is what lets a damage-tracked render redraw only part of it. A texture nothing has
/// rendered into yet starts from `UNDEFINED`: it has no content to keep.
pub(super) fn offscreen_acquire_barrier(image: vk::Image, initialized: bool) -> vk::ImageMemoryBarrier2<'static> {
    image_barrier(
        image,
        if initialized {
            vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL
        } else {
            vk::ImageLayout::UNDEFINED
        },
        vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL,
        vk::QUEUE_FAMILY_IGNORED,
        vk::QUEUE_FAMILY_IGNORED,
        vk::PipelineStageFlags2::FRAGMENT_SHADER | vk::PipelineStageFlags2::TRANSFER,
        vk::AccessFlags2::SHADER_SAMPLED_READ | vk::AccessFlags2::TRANSFER_READ,
        vk::PipelineStageFlags2::COLOR_ATTACHMENT_OUTPUT,
        vk::AccessFlags2::COLOR_ATTACHMENT_READ | vk::AccessFlags2::COLOR_ATTACHMENT_WRITE,
    )
}

/// Release barrier for an offscreen texture after rendering (back to
/// `SHADER_READ_ONLY_OPTIMAL`): makes the rendered pixels visible to later sampling and
/// readbacks on our queue.
pub(super) fn offscreen_release_barrier(image: vk::Image) -> vk::ImageMemoryBarrier2<'static> {
    image_barrier(
        image,
        vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL,
        vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
        vk::QUEUE_FAMILY_IGNORED,
        vk::QUEUE_FAMILY_IGNORED,
        vk::PipelineStageFlags2::COLOR_ATTACHMENT_OUTPUT,
        vk::AccessFlags2::COLOR_ATTACHMENT_WRITE,
        vk::PipelineStageFlags2::FRAGMENT_SHADER | vk::PipelineStageFlags2::TRANSFER,
        vk::AccessFlags2::SHADER_SAMPLED_READ | vk::AccessFlags2::TRANSFER_READ,
    )
}

/// Clamps a destination-relative damage rectangle into `[0, dest_size]` exactly like the GL
/// renderer does.
pub(super) fn clamp_damage(rect: Rectangle<i32, Physical>, dest_size: Size<i32, Physical>) -> Rectangle<i32, Physical> {
    let loc = rect.loc.constrain(Rectangle::from_size(dest_size));
    let size = rect.size.clamp((0, 0), (dest_size.to_point() - loc).to_size());
    Rectangle::new(loc, size)
}

/// One frame being recorded into the slot's command buffers.
pub struct VulkanFrame<'frame, 'buffer> {
    renderer: &'frame mut VulkanRenderer,
    target: &'frame mut VulkanTarget<'buffer>,
    /// Output size after the 90/270 swap; the space `clear`/`draw_solid` rectangles live in.
    output_size: Size<i32, Physical>,
    transform: Transform,
    projection: Mat3,
    fb_extent: vk::Extent2D,
    slot: usize,
    pipelines: Pipelines,
    bound_pipeline: vk::Pipeline,
    /// Every texture drawn this frame, kept alive until the submit.
    used_textures: Vec<VulkanTexture>,
    /// Client dma-bufs acquired from the foreign queue family this frame (released at the end).
    foreign: Vec<VulkanTexture>,
    /// The image description of the next draw's source (reset to sRGB SDR after every draw).
    source_color: ImageDescription,
    /// The final display resolve the next draw is ([`VulkanFrame::set_presentation`]).
    presentation: Option<(f32, [f32; 3])>,
    /// The rounded rectangle the next draw is clipped to (cleared after every draw).
    corner_clip: Option<CornerClip>,
    /// The map every draw goes through while an animated element draws ([`VulkanFrame::set_xf`]):
    /// its opacity multiplies the draw's, and the clip, the shadow and the blur follow its scale.
    xf: Option<Xf>,
    /// The frame's GPU timestamps, while they are on (`skarn::gpu`).
    timestamps: Option<super::gputime::FrameTimestamps>,
    /// When `begin` was called, for [`RenderTimes::frame`].
    begun: Instant,
    finished: bool,
}

/// A rounded rectangle a draw is clipped to: everything outside it is cut away with a
/// one-pixel antialiased edge.
///
/// The rectangle lives in the frame's physical coordinate space (the space destination
/// rectangles use), so it is independent of the quads the damage tracker produces: a window
/// keeps its rounded corners however its damage is split up.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CornerClip {
    /// The rounded rectangle.
    pub rect: Rectangle<i32, Physical>,
    /// Corner radii in physical pixels: top-left, top-right, bottom-right, bottom-left.
    pub radii: [f32; 4],
}

impl CornerClip {
    /// A clip with the same radius on every corner.
    pub fn uniform(rect: Rectangle<i32, Physical>, radius: f32) -> CornerClip {
        CornerClip {
            rect,
            radii: [radius; 4],
        }
    }

    /// Whether the clip actually cuts anything away.
    pub fn rounds(&self) -> bool {
        !self.rect.is_empty() && self.radii.iter().any(|radius| *radius > 0.0)
    }

    /// The corner squares the clip cuts into: the areas that are no longer fully opaque.
    /// Radii are clamped to half the rectangle, as the shader does.
    pub fn corner_squares(&self) -> [Rectangle<i32, Physical>; 4] {
        let limit = (self.rect.size.w.min(self.rect.size.h) as f32 / 2.0).max(0.0);
        let size = |radius: f32| radius.clamp(0.0, limit).ceil() as i32;
        let (x, y) = (self.rect.loc.x, self.rect.loc.y);
        let (w, h) = (self.rect.size.w, self.rect.size.h);
        let [tl, tr, br, bl] = [size(self.radii[0]), size(self.radii[1]), size(self.radii[2]), size(self.radii[3])];
        [
            Rectangle::new((x, y).into(), (tl, tl).into()),
            Rectangle::new((x + w - tr, y).into(), (tr, tr).into()),
            Rectangle::new((x + w - br, y + h - br).into(), (br, br).into()),
            Rectangle::new((x, y + h - bl).into(), (bl, bl).into()),
        ]
    }

    /// The push constant values for this clip (or none at all).
    fn push(clip: Option<CornerClip>, pc: &mut PushConstants) {
        match clip.filter(CornerClip::rounds) {
            Some(clip) => {
                pc.corner_rect = [
                    clip.rect.loc.x as f32,
                    clip.rect.loc.y as f32,
                    clip.rect.size.w as f32,
                    clip.rect.size.h as f32,
                ];
                pc.corner_radii = clip.radii;
            }
            None => {
                pc.corner_rect = [0.0; 4];
                pc.corner_radii = [0.0; 4];
            }
        }
    }
}

/// The drop shadow of a rounded box (02 §6.2): the box's coverage blurred by a Gaussian of
/// standard deviation `sigma`, in `color`. Drawn by [`VulkanFrame::draw_shadow`] with
/// `shaders/shadow.frag`, whose coverage [`shadow_coverage`] mirrors on the CPU.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ShadowParams {
    /// The box casting the shadow (already grown by its spread and moved by its offset), in the
    /// frame's physical space, like [`CornerClip::rect`].
    pub rect: Rectangle<i32, Physical>,
    /// Its corner radii in physical pixels: top-left, top-right, bottom-right, bottom-left.
    pub radii: [f32; 4],
    /// The blur's standard deviation in physical pixels (below half a pixel it is half a pixel).
    pub sigma: f32,
    /// The shadow's premultiplied colour where the box covers fully.
    pub color: Color32F,
    /// A rounded rectangle (like `rect`, and its corner radius) where no shadow is drawn: the card
    /// casting it, so a translucent card does not show its own shadow through itself.
    pub hole: Option<(Rectangle<i32, Physical>, f32)>,
}

impl ShadowParams {
    /// How far the shadow reaches past its box: 3σ, past which it is below 0.2 % of its colour.
    pub fn reach(sigma: f32) -> i32 {
        (3.0 * sigma.max(SHADOW_MIN_SIGMA)).ceil() as i32
    }

    /// The same shadow with its box moved by `by`.
    pub fn moved(mut self, by: Point<i32, Physical>) -> ShadowParams {
        self.rect.loc += by;
        if let Some((hole, _)) = self.hole.as_mut() {
            hole.loc += by;
        }
        self
    }
}

/// The smallest blur the shadow shader draws (a sharper one would divide by almost zero).
const SHADOW_MIN_SIGMA: f32 = 0.5;

/// The coverage of the rounded box `rect` (`[x, y, w, h]`, radii as [`ShadowParams::radii`])
/// blurred by `sigma`, at the point `p` of the same space: `shaders/shadow.frag` function by
/// function, so the self test and the previews can model its pixels.
/// The shader's `outside_hole`: how much of a shadow shows at `p` outside `hole` (origin and
/// size), a rounded rectangle of corner radius `radius`. The tests and the previews model a
/// surface's own shadow with it.
pub fn outside_hole(p: (f32, f32), hole: [f32; 4], radius: f32) -> f32 {
    if hole[2] <= 0.0 || hole[3] <= 0.0 {
        return 1.0;
    }
    let half = (hole[2] * 0.5, hole[3] * 0.5);
    let radius = radius.clamp(0.0, half.0.min(half.1));
    let q = (
        (p.0 - (hole[0] + half.0)).abs() - (half.0 - radius),
        (p.1 - (hole[1] + half.1)).abs() - (half.1 - radius),
    );
    let outside = (q.0.max(0.0).powi(2) + q.1.max(0.0).powi(2)).sqrt();
    let d = outside + q.0.max(q.1).min(0.0) - radius;
    (d + 0.5).clamp(0.0, 1.0)
}

pub fn shadow_coverage(p: (f32, f32), rect: [f32; 4], radii: [f32; 4], sigma: f32) -> f32 {
    let sigma = sigma.max(SHADOW_MIN_SIGMA);
    let gaussian = |x: f32| (-(x * x) / (2.0 * sigma * sigma)).exp() / ((2.0 * std::f32::consts::PI).sqrt() * sigma);
    // Abramowitz and Stegun 7.1.27, as the shader's `erf2`.
    let erf = |x: f32| {
        let a = x.abs();
        let d = 1.0 + (0.278_393 + (0.230_389 + 0.078_108 * (a * a)) * a) * a;
        let d = d * d;
        x.signum() * (1.0 - 1.0 / (d * d))
    };
    let half = ((rect[2] * 0.5).max(0.0), (rect[3] * 0.5).max(0.0));
    let q = (p.0 - (rect[0] + half.0), p.1 - (rect[1] + half.1));
    let corner_at = |x: f32, y: f32| {
        let top = if x < 0.0 { radii[0] } else { radii[1] };
        let bottom = if x < 0.0 { radii[3] } else { radii[2] };
        (if y < 0.0 { top } else { bottom }).clamp(0.0, half.0.min(half.1))
    };
    let row_coverage = |x: f32, y: f32, corner: f32| {
        let delta = (half.1 - corner - y.abs()).min(0.0);
        let curved = half.0 - corner + (corner * corner - delta * delta).max(0.0).sqrt();
        let k = 0.5f32.sqrt() / sigma;
        let low = 0.5 + 0.5 * erf((x - curved) * k);
        let high = 0.5 + 0.5 * erf((x + curved) * k);
        high - low
    };
    let (low, high) = (q.1 - half.1, q.1 + half.1);
    let start = (-3.0 * sigma).clamp(low, high);
    let end = (3.0 * sigma).clamp(low, high);
    let step = (end - start) / 4.0;
    let mut y = start + step * 0.5;
    let mut value = 0.0;
    for _ in 0..4 {
        let row = q.1 - y;
        value += row_coverage(q.0, row, corner_at(q.0, row)) * gaussian(y) * step;
        y += step;
    }
    value.clamp(0.0, 1.0)
}

impl std::fmt::Debug for VulkanFrame<'_, '_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VulkanFrame")
            .field("output_size", &self.output_size)
            .field("transform", &self.transform)
            .field("slot", &self.slot)
            .field("source_color", &self.source_color)
            .field("finished", &self.finished)
            .finish_non_exhaustive()
    }
}

impl<'frame, 'buffer> VulkanFrame<'frame, 'buffer> {
    /// Starts a frame: takes a free slot (growing the ring if needed), acquires the target
    /// and begins rendering.
    pub(super) fn begin(
        renderer: &'frame mut VulkanRenderer,
        target: &'frame mut VulkanTarget<'buffer>,
        output_size: Size<i32, Physical>,
        transform: Transform,
    ) -> Result<Self, VulkanError> {
        let begun = Instant::now();
        renderer.times.frames += 1;
        renderer.housekeeping()?;
        renderer.flush_uploads()?;
        renderer.times.housekeeping += begun.elapsed();

        let slot = renderer.acquire_slot()?;
        renderer.prepare_slot(slot)?;
        renderer.stats.frames += 1;
        let pipelines = renderer.pipelines.get(&renderer.device.device, target.vk_format())?;

        let queue_family = renderer.device.queue_family;
        let (cb_acquire, cb_render) = {
            let s = &renderer.slots[slot];
            (s.cb_acquire, s.cb_render)
        };

        let fb_extent = target.extent();

        let acquire = match &target.backing {
            TargetBacking::Dmabuf { image, .. } => {
                // Acquire the target from the foreign queue family. The first acquire
                // transitions out of the initial `UNDEFINED` layout (DrmCompositor treats a
                // never-rendered buffer as age 0 and redraws it fully anyway); afterwards the
                // content must be preserved, so the old layout is the `GENERAL` the release
                // barrier left it in.
                let first_use = image.first_use.swap(false, Ordering::AcqRel);
                let old_layout = if first_use {
                    vk::ImageLayout::UNDEFINED
                } else {
                    vk::ImageLayout::GENERAL
                };
                image_barrier(
                    image.image,
                    old_layout,
                    vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL,
                    vk::QUEUE_FAMILY_FOREIGN_EXT,
                    queue_family,
                    vk::PipelineStageFlags2::NONE,
                    vk::AccessFlags2::NONE,
                    vk::PipelineStageFlags2::COLOR_ATTACHMENT_OUTPUT,
                    vk::AccessFlags2::COLOR_ATTACHMENT_READ | vk::AccessFlags2::COLOR_ATTACHMENT_WRITE,
                )
            }
            // The texture is marked initialised once this frame is submitted (`finish_internal`).
            TargetBacking::Texture(texture) => offscreen_acquire_barrier(texture.0.image, texture.is_initialized()),
        };
        let timestamps = renderer.begin_frame_timing(slot, cb_acquire);
        let device = &renderer.device;
        let dev = &device.device;
        // SAFETY: the slot's command buffers are in the recording state (`prepare_slot`).
        unsafe {
            cmd_image_barrier(dev, cb_acquire, acquire);

            let attachment = vk::RenderingAttachmentInfo::default()
                .image_view(target.view())
                .image_layout(vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL)
                .load_op(vk::AttachmentLoadOp::LOAD)
                .store_op(vk::AttachmentStoreOp::STORE);
            let attachments = [attachment];
            let rendering = vk::RenderingInfo::default()
                .render_area(vk::Rect2D {
                    offset: vk::Offset2D { x: 0, y: 0 },
                    extent: fb_extent,
                })
                .layer_count(1)
                .color_attachments(&attachments);
            dev.cmd_begin_rendering(cb_render, &rendering);
            dev.cmd_set_viewport(
                cb_render,
                0,
                &[vk::Viewport {
                    x: 0.0,
                    y: 0.0,
                    width: fb_extent.width as f32,
                    height: fb_extent.height as f32,
                    min_depth: 0.0,
                    max_depth: 1.0,
                }],
            );
            dev.cmd_set_scissor(
                cb_render,
                0,
                &[vk::Rect2D {
                    offset: vk::Offset2D { x: 0, y: 0 },
                    extent: fb_extent,
                }],
            );
        }

        let output_size = math::output_size_for_transform(output_size, transform);
        let projection = math::projection(output_size, transform);

        Ok(VulkanFrame {
            renderer,
            target,
            output_size,
            transform,
            projection,
            fb_extent,
            slot,
            pipelines,
            bound_pipeline: vk::Pipeline::null(),
            used_textures: Vec::new(),
            foreign: Vec::new(),
            source_color: ImageDescription::SDR_SRGB,
            presentation: None,
            corner_clip: None,
            xf: None,
            timestamps,
            begun,
            finished: false,
        })
    }

    /// Takes the pending source description (resetting it to sRGB SDR) and returns the
    /// conversion into the output encoding for the draw about to be recorded.
    fn take_conversion(&mut self) -> Conversion {
        let source = std::mem::replace(&mut self.source_color, ImageDescription::SDR_SRGB);
        if let Some((brightness, tint)) = self.presentation.take() {
            // The composed picture: in the output's own encoding, or in its linear working state.
            return crate::color::math::presentation_from(&source, &self.renderer.output_color(), brightness, tint);
        }
        self.renderer.conversion_for(&source)
    }

    /// Takes the pending corner clip (clearing it) for the draw about to be recorded.
    fn take_clip(&mut self) -> Option<CornerClip> {
        let clip = self.corner_clip.take().filter(CornerClip::rounds)?;
        // An animated element's clip goes where its window goes.
        Some(match self.xf {
            Some(xf) => {
                let scale = xf.mean_scale();
                CornerClip {
                    rect: xf.map_rect(clip.rect),
                    radii: clip.radii.map(|radius| radius * scale),
                }
            }
            None => clip,
        })
    }

    /// The opacity animated drawing multiplies in (1 outside it).
    fn xf_alpha(&self) -> f32 {
        self.xf.map_or(1.0, |xf| xf.alpha)
    }

    fn cb_render(&self) -> vk::CommandBuffer {
        self.renderer.slots[self.slot].cb_render
    }

    fn cb_acquire(&self) -> vk::CommandBuffer {
        self.renderer.slots[self.slot].cb_acquire
    }

    fn bind_pipeline(&mut self, pipeline: vk::Pipeline) {
        if self.bound_pipeline != pipeline {
            // SAFETY: `cb_render` is recording inside a rendering instance.
            unsafe {
                self.renderer.device.device.cmd_bind_pipeline(
                    self.cb_render(),
                    vk::PipelineBindPoint::GRAPHICS,
                    pipeline,
                );
            }
            self.bound_pipeline = pipeline;
        }
    }

    /// The framebuffer-space bounding box of an output-space rectangle after projection.
    fn scissor_for(&self, rect: Rectangle<i32, Physical>) -> Option<vk::Rect2D> {
        let (x0, y0) = (rect.loc.x as f32, rect.loc.y as f32);
        let (x1, y1) = (x0 + rect.size.w as f32, y0 + rect.size.h as f32);
        let (fw, fh) = (self.fb_extent.width as f32, self.fb_extent.height as f32);
        let mut min = (f32::MAX, f32::MAX);
        let mut max = (f32::MIN, f32::MIN);
        for (x, y) in [(x0, y0), (x1, y0), (x1, y1), (x0, y1)] {
            let (nx, ny) = self.projection.apply(x, y);
            let fx = (nx + 1.0) * 0.5 * fw;
            let fy = (ny + 1.0) * 0.5 * fh;
            min = (min.0.min(fx), min.1.min(fy));
            max = (max.0.max(fx), max.1.max(fy));
        }
        let clamp = |v: f32, hi: f32| v.round().clamp(0.0, hi) as i32;
        let (x0, y0) = (clamp(min.0, fw), clamp(min.1, fh));
        let (x1, y1) = (clamp(max.0, fw), clamp(max.1, fh));
        if x1 <= x0 || y1 <= y0 {
            return None;
        }
        Some(vk::Rect2D {
            offset: vk::Offset2D { x: x0, y: y0 },
            extent: vk::Extent2D {
                width: (x1 - x0) as u32,
                height: (y1 - y0) as u32,
            },
        })
    }

    /// Draws the unit quad mapped to `rect` (absolute output-space pixels) with `pc`.
    fn draw_quad(&mut self, pass: Pass, rect: Rectangle<i32, Physical>, pc: &mut PushConstants) {
        if rect.size.w <= 0 || rect.size.h <= 0 {
            return;
        }
        let Some(scissor) = self.scissor_for(rect) else {
            return;
        };
        if let Some(mut timestamps) = self.timestamps.take() {
            timestamps.mark(self.renderer, self.cb_render(), pass);
            self.timestamps = Some(timestamps);
        }
        let counted = self.renderer.stats.pass_mut(pass);
        counted.draws += 1;
        counted.area += u64::from(scissor.extent.width) * u64::from(scissor.extent.height);
        pc.quad_rect = [
            rect.loc.x as f32,
            rect.loc.y as f32,
            rect.size.w as f32,
            rect.size.h as f32,
        ];
        let mvp = self.projection
            * Mat3::translation(rect.loc.x as f32, rect.loc.y as f32)
            * Mat3::scale(rect.size.w as f32, rect.size.h as f32);
        pc.mvp = mvp.to_mat4();
        let cb = self.cb_render();
        let layout = self.renderer.pipelines.layout;
        // SAFETY: `cb` is recording inside a rendering instance with a bound pipeline.
        unsafe {
            let dev = &self.renderer.device.device;
            dev.cmd_set_scissor(cb, 0, &[scissor]);
            dev.cmd_push_constants(
                cb,
                layout,
                vk::ShaderStageFlags::VERTEX | vk::ShaderStageFlags::FRAGMENT,
                0,
                pc.as_bytes(),
            );
            dev.cmd_draw(cb, 4, 1, 0, 0);
        }
    }

    /// Draws `color` (converted with `conversion`) over the clamped damage rectangles of
    /// `dest`.
    #[allow(clippy::too_many_arguments)]
    fn draw_solid_internal(
        &mut self,
        dest: Rectangle<i32, Physical>,
        damage: &[Rectangle<i32, Physical>],
        color: Color32F,
        blend: bool,
        conversion: &Conversion,
        clip: Option<CornerClip>,
        pass: Pass,
    ) {
        if damage.is_empty() {
            return;
        }
        // A clipped draw must blend: the cut-away pixels are written as fully transparent
        // and would punch a hole through everything below with blending off.
        let pipeline = if blend || clip.is_some() {
            self.pipelines.solid_blend
        } else {
            self.pipelines.solid_opaque
        };
        self.bind_pipeline(pipeline);
        let mut pc = PushConstants::new();
        pc.color = color.components();
        pc.set_conversion(conversion);
        CornerClip::push(clip, &mut pc);
        for rect in damage {
            let rect = clamp_damage(*rect, dest.size);
            let abs = Rectangle::new(dest.loc + rect.loc, rect.size);
            self.draw_quad(pass, abs, &mut pc);
        }
    }

    /// Records the acquire barrier for a client dma-buf the first time it is used this frame.
    fn acquire_foreign(&mut self, texture: &VulkanTexture) {
        if texture.0.kind != TextureKind::Dmabuf {
            return;
        }
        if self.foreign.iter().any(|t| std::sync::Arc::ptr_eq(&t.0, &texture.0)) {
            return;
        }
        let cb = self.cb_acquire();
        let queue_family = self.renderer.device.queue_family;
        let first_use = texture.0.first_use.swap(false, Ordering::AcqRel);
        // SAFETY: `cb_acquire` is recording (outside any rendering instance).
        unsafe {
            cmd_image_barrier(
                &self.renderer.device.device,
                cb,
                texture_acquire_barrier(texture.0.image, queue_family, first_use),
            );
        }
        self.foreign.push(texture.clone());
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_texture_rects(
        &mut self,
        pipeline: vk::Pipeline,
        descriptor: vk::DescriptorSet,
        dest: Rectangle<i32, Physical>,
        tex_mat: Mat3,
        damage: &[Rectangle<i32, Physical>],
        alpha: f32,
        conversion: &Conversion,
        clip: Option<CornerClip>,
    ) {
        self.bind_pipeline(pipeline);
        let cb = self.cb_render();
        let layout = self.renderer.pipelines.layout;
        // SAFETY: `cb` is recording with a compatible pipeline bound.
        unsafe {
            self.renderer.device.device.cmd_bind_descriptor_sets(
                cb,
                vk::PipelineBindPoint::GRAPHICS,
                layout,
                0,
                &[descriptor],
                &[],
            );
        }
        let tint = if self.renderer.debug_flags.contains(DebugFlags::TINT) {
            1.0
        } else {
            0.0
        };
        let mut pc = PushConstants::new();
        pc.set_conversion(conversion);
        CornerClip::push(clip, &mut pc);
        for rect in damage {
            let rect = clamp_damage(*rect, dest.size);
            if rect.size.w <= 0 || rect.size.h <= 0 {
                continue;
            }
            // UV = tex_mat * (rect.loc + pos * rect.size) with pos in the unit square.
            let uv = tex_mat
                * Mat3::translation(rect.loc.x as f32, rect.loc.y as f32)
                * Mat3::scale(rect.size.w as f32, rect.size.h as f32);
            pc.uv_mat = [uv.0[0][0], uv.0[0][1], uv.0[1][0], uv.0[1][1]];
            pc.uv_off = [uv.0[2][0], uv.0[2][1], alpha, tint];
            let abs = Rectangle::new(dest.loc + rect.loc, rect.size);
            self.draw_quad(Pass::Texture, abs, &mut pc);
        }
    }

    /// Draws the pixels of a blurred backdrop, `b` (level 1 of a blur chain: [`BlurImages::backdrop`]),
    /// over the clamped damage rectangles of `dst`, like [`Frame::render_texture_from_to`]: `src`
    /// is the part of `b`, in its texels, that `dst` shows, so a pixel `(X, Y)` of the region the
    /// chain blurred (measured from its origin) is at `((X + 0.5) / 2, (Y + 0.5) / 2)` in `b`. The
    /// texture is sampled bilinearly whatever the renderer's filters are.
    ///
    /// `b` holds the working state (`blur::working_state`): tag it with its description first
    /// ([`VulkanFrame::set_source_color`], which the draw consumes like any source) and the
    /// conversion turns linear light into the output's encoding. The look (brightness, contrast,
    /// vibrancy, noise) is applied on the way; `alpha` fades the whole thing (blending on); a
    /// pending corner clip rounds it. Every rectangle honours the damage handed in: nothing is
    /// drawn outside it, and nothing depends on what the target held before.
    ///
    /// [`BlurImages::backdrop`]: super::blur::BlurImages::backdrop
    pub fn draw_backdrop(
        &mut self,
        b: &VulkanTexture,
        src: Rectangle<f64, BufferCoord>,
        dst: Rectangle<i32, Physical>,
        damage: &[Rectangle<i32, Physical>],
        look: &BlurLook,
        alpha: f32,
    ) -> Result<(), VulkanError> {
        let conversion = self.take_conversion();
        let clip = self.take_clip();
        let alpha = alpha * self.xf_alpha();
        let tex_size = b.size();
        if src.size.is_empty() || tex_size.is_empty() || damage.is_empty() || alpha <= 0.0 {
            return Ok(());
        }
        if !std::sync::Arc::ptr_eq(&b.0.device, &self.renderer.device) {
            return Err(VulkanError::Other("texture belongs to a different Vulkan device".into()));
        }
        if self.target.texture().is_some_and(|target| target.same_image(b)) {
            return Err(VulkanError::Other("cannot sample the texture the frame renders into".into()));
        }
        if b.0.kind != TextureKind::Offscreen || !b.is_initialized() {
            // No chain has run into it: nothing to show, and it may still be in `UNDEFINED`.
            return Ok(());
        }
        let tex_mat = math::build_texture_mat(src, dst, tex_size, Transform::Normal);
        let sampler = self.renderer.samplers.get(TextureFilter::Linear, TextureFilter::Linear);
        let set_layout = self.renderer.pipelines.set_layout;
        let descriptor = self.renderer.slots[self.slot].descriptors.alloc(
            &self.renderer.device.device,
            set_layout,
            b.0.view,
            sampler,
            b.sample_layout(),
        )?;
        self.used_textures.push(b.clone());

        // An opaque square backdrop needs no blending (and so no read of what it covers); a
        // fading or rounded one does (a clip cuts away pixels as transparent).
        let pipeline = if alpha == 1.0 && clip.is_none() {
            self.pipelines.backdrop_opaque
        } else {
            self.pipelines.backdrop_blend
        };
        self.bind_pipeline(pipeline);
        let cb = self.cb_render();
        let layout = self.renderer.pipelines.layout;
        // SAFETY: `cb` is recording with a compatible pipeline bound.
        unsafe {
            self.renderer.device.device.cmd_bind_descriptor_sets(
                cb,
                vk::PipelineBindPoint::GRAPHICS,
                layout,
                0,
                &[descriptor],
                &[],
            );
        }
        let mut pc = PushConstants::new();
        pc.set_conversion(&conversion);
        CornerClip::push(clip, &mut pc);
        pc.color = [look.brightness, look.contrast, look.vibrancy, look.vibrancy_darkness];
        for rect in damage {
            let rect = clamp_damage(*rect, dst.size);
            if rect.size.w <= 0 || rect.size.h <= 0 {
                continue;
            }
            let uv = tex_mat
                * Mat3::translation(rect.loc.x as f32, rect.loc.y as f32)
                * Mat3::scale(rect.size.w as f32, rect.size.h as f32);
            pc.uv_mat = [uv.0[0][0], uv.0[0][1], uv.0[1][0], uv.0[1][1]];
            pc.uv_off = [uv.0[2][0], uv.0[2][1], alpha, look.noise];
            let abs = Rectangle::new(dst.loc + rect.loc, rect.size);
            self.draw_quad(Pass::Backdrop, abs, &mut pc);
        }
        Ok(())
    }

    /// Ends the frame and submits it; idempotent (used by `finish` and `Drop`).
    fn finish_internal(&mut self) -> Result<SyncPoint, VulkanError> {
        if self.finished {
            return Ok(SyncPoint::signaled());
        }
        self.finished = true;

        let cb_render = self.cb_render();
        let cb_acquire = self.cb_acquire();
        let device = self.renderer.device.clone();
        let dev = &device.device;
        let queue_family = device.queue_family;

        let release = match &self.target.backing {
            // Hand the dma-buf back to the foreign queue family (the display engine, or whoever
            // else reads it) in the `GENERAL` layout the next acquire expects.
            TargetBacking::Dmabuf { image, .. } => image_barrier(
                image.image,
                vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL,
                vk::ImageLayout::GENERAL,
                queue_family,
                vk::QUEUE_FAMILY_FOREIGN_EXT,
                vk::PipelineStageFlags2::COLOR_ATTACHMENT_OUTPUT,
                vk::AccessFlags2::COLOR_ATTACHMENT_WRITE,
                vk::PipelineStageFlags2::NONE,
                vk::AccessFlags2::NONE,
            ),
            TargetBacking::Texture(texture) => offscreen_release_barrier(texture.0.image),
        };
        // SAFETY: both command buffers are recording; `cb_render` is inside a rendering instance.
        unsafe {
            dev.cmd_end_rendering(cb_render);
            cmd_image_barrier(dev, cb_render, release);
            for texture in &self.foreign {
                cmd_image_barrier(dev, cb_render, texture_release_barrier(texture.0.image, queue_family));
            }
        }
        let timestamps = self.timestamps.take().map(|mut timestamps| {
            timestamps.end(self.renderer, cb_render);
            timestamps
        });
        // SAFETY: as above; no rendering instance is open any more.
        unsafe {
            dev.end_command_buffer(cb_render)?;
            dev.end_command_buffer(cb_acquire)?;
        }

        let fence = self.renderer.slots[self.slot].fence;
        let submitted = Instant::now();
        let value = self.renderer.submit(&[cb_acquire, cb_render], fence)?;
        self.renderer.times.submit += submitted.elapsed();
        self.renderer.slots[self.slot].value = value;
        if let Some(timestamps) = timestamps {
            self.renderer.frame_timing_submitted(self.slot, timestamps, value);
        }
        if let Some(texture) = self.target.texture() {
            // From this submit on the texture rests in `SHADER_READ_ONLY_OPTIMAL` with content:
            // it may be sampled and read back, and the next frame into it keeps what it has.
            texture.mark_initialized();
        }
        // The next frame looks for a free slot from here on, round the whole (maybe grown) ring.
        self.renderer.next_slot = (self.slot + 1) % self.renderer.slots.len();

        // The textures may be released now; their GPU objects are retired after `value`.
        let used = std::mem::take(&mut self.used_textures);
        let foreign = std::mem::take(&mut self.foreign);
        drop(used);
        drop(foreign);

        // Without an exported fence the frame has been waited for: nothing left to wait on.
        let exporting = Instant::now();
        let exported = self.renderer.export_fence(fence, value)?;
        self.renderer.times.export += exporting.elapsed();
        self.renderer.times.frame += self.begun.elapsed();
        Ok(match exported {
            Some(fd) => SyncPoint::from(super::sync::VulkanFence::new(fd)),
            None => SyncPoint::signaled(),
        })
    }
}

impl VulkanFrame<'_, '_> {
    /// Sets the image description of the source of the *next* `render_texture_*`,
    /// `draw_solid` or `clear` call. That call consumes it and resets the description to sRGB
    /// SDR ([`ImageDescription::SDR_SRGB`]), because Smithay draws every element with exactly
    /// one call and elements that carry no description (solid colours, the cursor memory
    /// buffer, shm textures) are sRGB SDR. Elements wrapped by the backend call this right
    /// before drawing.
    /// Clips the next draw to a rounded rectangle (see [`CornerClip`]); cleared afterwards,
    /// like [`VulkanFrame::set_source_color`].
    pub fn set_corner_clip(&mut self, clip: Option<CornerClip>) {
        self.corner_clip = clip;
    }

    /// Draws everything until the next call as an animated element: through `xf`'s opacity, and with
    /// the pending corner clip and shadows scaled by it (the destination rectangles are the
    /// caller's to map). `None` ends it. Unlike the source description and the clip it is not
    /// consumed by a draw.
    pub fn set_xf(&mut self, xf: Option<Xf>) {
        self.xf = xf;
    }

    pub fn set_source_color(&mut self, description: ImageDescription) {
        self.source_color = description;
    }

    /// Final display resolve only. The next draw consumes the multiplier.
    pub fn set_presentation_brightness(&mut self, value: f32) {
        self.set_presentation(value, crate::color::math::NO_TINT);
    }

    /// Final display resolve only: the next draw is the composed picture, shown `brightness`
    /// times as bright with its channels multiplied by `tint` ([`crate::color::math::presentation`]).
    pub fn set_presentation(&mut self, brightness: f32, tint: [f32; 3]) {
        self.presentation = Some((brightness, tint));
    }

    /// The image description the next draw will be tagged with.
    pub fn source_color(&self) -> ImageDescription {
        self.source_color
    }

    /// Draws `shadow` over the clamped damage rectangles of `dst` (see [`ShadowParams`]), one
    /// quad per rectangle like [`Frame::draw_solid`]. The colour is converted from the pending
    /// source description, as a solid's is. A pending corner clip is dropped: the shader reads
    /// the clip's slots as the shadow's box, and a shadow is cut by where it is drawn instead.
    pub fn draw_shadow(
        &mut self,
        dst: Rectangle<i32, Physical>,
        damage: &[Rectangle<i32, Physical>],
        shadow: &ShadowParams,
    ) {
        let conversion = self.take_conversion();
        let _ = self.take_clip();
        // Through an animation's map the box, its corners and its blur scale with the window.
        let mut shadow = *shadow;
        if let Some(xf) = self.xf {
            let scale = xf.mean_scale();
            shadow.rect = xf.map_rect(shadow.rect);
            shadow.radii = shadow.radii.map(|radius| radius * scale);
            shadow.hole = shadow.hole.map(|(hole, radius)| (xf.map_rect(hole), radius * scale));
            shadow.sigma *= scale;
            shadow.color = shadow.color * xf.alpha;
        }
        let shadow = &shadow;
        if damage.is_empty() || shadow.color.a() <= 0.0 {
            return;
        }
        self.bind_pipeline(self.pipelines.shadow_blend);
        let mut pc = PushConstants::new();
        pc.color = shadow.color.components();
        pc.set_conversion(&conversion);
        pc.corner_rect = [
            shadow.rect.loc.x as f32,
            shadow.rect.loc.y as f32,
            shadow.rect.size.w as f32,
            shadow.rect.size.h as f32,
        ];
        pc.corner_radii = shadow.radii;
        let (hole, hole_radius) = match shadow.hole {
            Some((hole, radius)) => (
                [hole.loc.x as f32, hole.loc.y as f32, hole.size.w as f32, hole.size.h as f32],
                radius,
            ),
            None => ([0.0; 4], 0.0),
        };
        pc.uv_mat = hole;
        pc.uv_off = [shadow.sigma, hole_radius, 1.0, 0.0];
        for rect in damage {
            let rect = clamp_damage(*rect, dst.size);
            let abs = Rectangle::new(dst.loc + rect.loc, rect.size);
            self.draw_quad(Pass::Shadow, abs, &mut pc);
        }
    }
}

impl Frame for VulkanFrame<'_, '_> {
    type Error = VulkanError;
    type TextureId = VulkanTexture;

    fn context_id(&self) -> ContextId<VulkanTexture> {
        self.renderer.context_id.clone()
    }

    fn clear(&mut self, color: Color32F, at: &[Rectangle<i32, Physical>]) -> Result<(), VulkanError> {
        let conversion = self.take_conversion();
        // The background is never rounded; drop a clip left over from a cancelled draw.
        let _ = self.take_clip();
        if at.is_empty() {
            return Ok(());
        }
        let dest = Rectangle::from_size(self.output_size);
        self.draw_solid_internal(dest, at, color, false, &conversion, None, Pass::Clear);
        Ok(())
    }

    fn draw_solid(
        &mut self,
        dst: Rectangle<i32, Physical>,
        damage: &[Rectangle<i32, Physical>],
        color: Color32F,
    ) -> Result<(), VulkanError> {
        let conversion = self.take_conversion();
        let clip = self.take_clip();
        let color = color * self.xf_alpha();
        self.draw_solid_internal(dst, damage, color, !color.is_opaque(), &conversion, clip, Pass::Solid);
        Ok(())
    }

    fn render_texture_from_to(
        &mut self,
        texture: &VulkanTexture,
        src: Rectangle<f64, BufferCoord>,
        dest: Rectangle<i32, Physical>,
        damage: &[Rectangle<i32, Physical>],
        opaque_regions: &[Rectangle<i32, Physical>],
        src_transform: Transform,
        alpha: f32,
    ) -> Result<(), VulkanError> {
        let conversion = self.take_conversion();
        let clip = self.take_clip();
        let alpha = alpha * self.xf_alpha();
        let tex_size = texture.size();
        if src.size.is_empty() || tex_size.is_empty() || damage.is_empty() {
            return Ok(());
        }
        if !std::sync::Arc::ptr_eq(&texture.0.device, &self.renderer.device) {
            return Err(VulkanError::Other("texture belongs to a different Vulkan device".into()));
        }
        if self.target.texture().is_some_and(|target| target.same_image(texture)) {
            // The image is a colour attachment in this frame: sampling it would be a feedback
            // loop with undefined results.
            return Err(VulkanError::Other("cannot sample the texture the frame renders into".into()));
        }
        if texture.0.kind == TextureKind::Offscreen && !texture.is_initialized() {
            // Nothing has rendered into it yet: no content, and still in `UNDEFINED`, a
            // layout it cannot be sampled in.
            return Ok(());
        }

        let mut tex_mat = math::build_texture_mat(src, dest, tex_size, src_transform);
        if texture.0.y_inverted {
            tex_mat = math::flip_v() * tex_mat;
        }

        self.acquire_foreign(texture);
        let sampler = self
            .renderer
            .samplers
            .get(self.renderer.min_filter, self.renderer.mag_filter);
        let set_layout = self.renderer.pipelines.set_layout;
        let layout = texture.sample_layout();
        let descriptor = self.renderer.slots[self.slot].descriptors.alloc(
            &self.renderer.device.device,
            set_layout,
            texture.0.view,
            sampler,
            layout,
        )?;
        self.used_textures.push(texture.clone());

        // Split the damage into opaque and non-opaque parts (blending off for the former),
        // exactly like the GL renderer. Purely an optimisation: both paths are pixel-identical
        // for opaque content.
        let mut non_opaque = std::mem::take(&mut self.renderer.scratch_non_opaque);
        let mut opaque = std::mem::take(&mut self.renderer.scratch_opaque);
        non_opaque.clear();
        opaque.clear();
        // A clipped draw always blends (see `draw_solid_internal`), so none of its damage
        // may take the opaque path.
        let is_implicit_opaque = !texture.0.has_alpha && alpha == 1f32 && clip.is_none();
        if clip.is_some() {
            non_opaque.extend_from_slice(damage);
        } else if is_implicit_opaque {
            opaque.extend_from_slice(damage);
        } else if alpha != 1f32 || opaque_regions.is_empty() {
            non_opaque.extend_from_slice(damage);
        } else {
            non_opaque.extend_from_slice(damage);
            opaque.extend_from_slice(damage);
            non_opaque = Rectangle::subtract_rects_many_in_place(non_opaque, opaque_regions.iter().copied());
            opaque = Rectangle::subtract_rects_many_in_place(opaque, non_opaque.iter().copied());
        }

        if !non_opaque.is_empty() {
            self.draw_texture_rects(
                self.pipelines.texture_blend,
                descriptor,
                dest,
                tex_mat,
                &non_opaque,
                alpha,
                &conversion,
                clip,
            );
        }
        if !opaque.is_empty() {
            self.draw_texture_rects(
                self.pipelines.texture_opaque,
                descriptor,
                dest,
                tex_mat,
                &opaque,
                alpha,
                &conversion,
                None,
            );
        }

        self.renderer.scratch_non_opaque = non_opaque;
        self.renderer.scratch_opaque = opaque;
        Ok(())
    }

    fn transformation(&self) -> Transform {
        self.transform
    }

    fn output_size(&self) -> Size<i32, Physical> {
        self.output_size
    }

    fn wait(&mut self, sync: &SyncPoint) -> Result<(), VulkanError> {
        self.renderer.wait_sync(sync)
    }

    fn finish(mut self) -> Result<SyncPoint, VulkanError> {
        self.finish_internal()
    }
}

impl Drop for VulkanFrame<'_, '_> {
    fn drop(&mut self) {
        if self.finished {
            return;
        }
        match self.finish_internal() {
            Ok(sync) => {
                let _ = sync.wait();
            }
            Err(err) => tracing::warn!(?err, "failed to finish frame on drop"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_hole_hides_the_shadow_under_its_card_only() {
        let hole = [10.0, 10.0, 100.0, 50.0];
        assert_eq!(outside_hole((60.0, 35.0), hole, 8.0), 0.0, "under the card");
        assert_eq!(outside_hole((5.0, 35.0), hole, 8.0), 1.0, "beside it");
        assert_eq!(outside_hole((10.0, 35.0), hole, 8.0), 0.5, "on its edge, antialiased");
        // A rounded corner leaves its outer wedge to the shadow.
        assert_eq!(outside_hole((11.0, 11.0), hole, 8.0), 1.0);
        assert_eq!(outside_hole((11.0, 11.0), hole, 0.0), 0.0, "a square card covers its corner");
        assert_eq!(outside_hole((60.0, 35.0), [0.0; 4], 8.0), 1.0, "no hole");
    }

    #[test]
    fn render_times_add_up() {
        let one = RenderTimes {
            frames: 1,
            blocked: 1,
            submit: Duration::from_micros(30),
            slot_wait: Duration::from_micros(200),
            frame: Duration::from_micros(100),
            ..RenderTimes::default()
        };
        let mut total = RenderTimes::default();
        total.add(&one);
        total.add(&one);
        assert_eq!(total.frames, 2);
        assert_eq!(total.blocked, 2);
        assert_eq!(total.submit, Duration::from_micros(60));
        assert_eq!(total.slot_wait, Duration::from_micros(400));
        assert_eq!(total.frame, Duration::from_micros(200));
        assert_eq!(total.import, Duration::ZERO);
    }

    #[test]
    fn the_shadow_model_is_full_inside_half_on_an_edge_and_gone_past_three_sigma() {
        // A 200 x 100 box with corners of 8, blurred by 12.
        let rect = [100.0, 100.0, 200.0, 100.0];
        let radii = [8.0; 4];
        let at = |x: f32, y: f32| shadow_coverage((x, y), rect, radii, 12.0);
        assert!(at(200.0, 150.0) > 0.99, "centre {}", at(200.0, 150.0));
        // Halfway along an edge, on it: half covered (the erf's error is below 5e-4).
        assert!((at(100.0, 150.0) - 0.5).abs() < 0.01, "edge {}", at(100.0, 150.0));
        assert!((at(200.0, 200.0) - 0.5).abs() < 0.01, "edge {}", at(200.0, 200.0));
        // 3σ out the tail is below 0.2 %; and it falls all the way.
        assert!(at(64.0, 150.0) < 0.002, "3σ out {}", at(64.0, 150.0));
        assert!(at(64.0, 150.0) < at(88.0, 150.0) && at(88.0, 150.0) < at(100.0, 150.0));
        // A corner is rounder than a square box's: less covered on its diagonal.
        let square = shadow_coverage((100.0, 100.0), rect, [0.0; 4], 12.0);
        assert!(at(100.0, 100.0) < square, "{} vs {square}", at(100.0, 100.0));
        // No blur at all is the box's coverage, floored at half a pixel.
        let sharp = |x: f32| shadow_coverage((x, 150.0), rect, [0.0; 4], 0.0);
        assert!(sharp(101.5) > 0.99 && sharp(98.5) < 0.01);
        assert_eq!(ShadowParams::reach(12.0), 36);
        assert_eq!(ShadowParams::reach(0.0), 2);
    }

    #[test]
    fn offscreen_barriers_leave_the_texture_where_the_next_use_expects_it() {
        let image = vk::Image::null();
        let first = offscreen_acquire_barrier(image, false);
        let release = offscreen_release_barrier(image);
        let again = offscreen_acquire_barrier(image, true);
        // Nothing to keep before the first frame; afterwards the texture rests in the layout
        // it is sampled and read back in, and the next frame starts from there, keeping it.
        assert_eq!(first.old_layout, vk::ImageLayout::UNDEFINED);
        assert_eq!(release.old_layout, first.new_layout);
        assert_eq!(release.new_layout, vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL);
        assert_eq!(again.old_layout, release.new_layout);
        assert_eq!(again.new_layout, vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL);
        // The release's second scope overlaps the next acquire's first scope: a dependency
        // chain orders the next frame's writes after this frame's, not only after sampling.
        assert!(release.dst_stage_mask.intersects(again.src_stage_mask));
        // Sampling and transfers after the release see the rendered pixels.
        assert!(release.dst_stage_mask.contains(vk::PipelineStageFlags2::FRAGMENT_SHADER));
        assert!(release.dst_access_mask.contains(vk::AccessFlags2::SHADER_SAMPLED_READ));
        assert!(release.dst_access_mask.contains(vk::AccessFlags2::TRANSFER_READ));
        // The texture never leaves our queue.
        for barrier in [first, release, again] {
            assert_eq!(barrier.src_queue_family_index, vk::QUEUE_FAMILY_IGNORED);
            assert_eq!(barrier.dst_queue_family_index, vk::QUEUE_FAMILY_IGNORED);
        }
    }
}
