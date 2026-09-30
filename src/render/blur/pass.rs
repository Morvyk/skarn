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
//! * Every level the chain writes is **discarded and rewritten over its valid size**: its acquire barrier goes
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
//!
//! # Timing
//!
//! With `SKARN_EFFECTS_TIMING=1` every chain is bracketed by two GPU timestamps ([`ChainTimer`]);
//! the figures are read back once the timeline has passed the chain's submit, never by waiting,
//! and a chain whose query slot is still unread is simply not timed. Without the variable no query
//! pool is ever created and [`VulkanRenderer::blur_chain`] does one `bool` test more.

use ash::vk;
use smithay::backend::renderer::TextureFilter;
use smithay::utils::{Physical, Size};

use super::plan::{BlurPlan, Pass, PassKind};
use super::BlurImages;
use crate::render::frame::{self, image_barrier, Pass as StatPass};
use crate::render::pipeline::{PushConstants, BLUR_FORMAT};
use crate::render::{Device, VulkanError, VulkanRenderer};

/// The `mvp` that maps the unit quad onto the whole render target: `(0, 0)` to the top-left
/// corner, `(1, 1)` to the bottom-right (Vulkan's clip space has y down).
const FULL_TARGET: [f32; 16] = [
    2.0, 0.0, 0.0, 0.0, // column 0
    0.0, 2.0, 0.0, 0.0, // column 1
    0.0, 0.0, 1.0, 0.0, // column 2
    -1.0, -1.0, 0.0, 1.0, // column 3
];

/// The size of a pass's render area: the valid size of the level it writes. The taps clamp to the
/// valid rectangle, so nothing beyond it is ever read, and nothing is written there.
fn written_extent(valid: (u32, u32)) -> vk::Extent2D {
    vk::Extent2D {
        width: valid.0,
        height: valid.1,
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

/// How many chains may be waiting for their timestamps to be read at once.
const TIMING_RING: usize = 16;

/// Which of a ring of query-slot pairs are waiting for the GPU: the bookkeeping of [`ChainTimer`],
/// free of Vulkan so that it can be tested.
#[derive(Debug, Default)]
struct TimingRing {
    /// The timeline value the slot's chain signals; `None` when the slot is free.
    waiting: [Option<u64>; TIMING_RING],
    next: usize,
}

impl TimingRing {
    /// A free slot for a chain about to be recorded, or `None` when the next one in line still
    /// holds figures nobody read (the chain goes untimed rather than wait). Until
    /// [`TimingRing::submitted`] says otherwise the slot waits for a value that never comes.
    fn claim(&mut self) -> Option<usize> {
        let slot = self.next;
        if self.waiting[slot].is_some() {
            return None;
        }
        self.waiting[slot] = Some(u64::MAX);
        self.next = (slot + 1) % TIMING_RING;
        Some(slot)
    }

    /// The chain of `slot` was submitted and signals `value`.
    fn submitted(&mut self, slot: usize, value: u64) {
        self.waiting[slot] = Some(value);
    }

    /// The chain of `slot` was never submitted.
    fn release(&mut self, slot: usize) {
        self.waiting[slot] = None;
    }

    /// The slots whose chains the timeline (at `completed`) has passed, oldest first, freed.
    fn finished(&mut self, completed: u64) -> Vec<usize> {
        let mut done: Vec<(u64, usize)> = (0..TIMING_RING)
            .filter_map(|slot| self.waiting[slot].filter(|value| *value <= completed).map(|value| (value, slot)))
            .collect();
        done.sort_unstable();
        for (_, slot) in &done {
            self.waiting[*slot] = None;
        }
        done.into_iter().map(|(_, slot)| slot).collect()
    }
}

/// GPU timestamps around the blur chains (`SKARN_EFFECTS_TIMING=1`, contract §9.2). Off by
/// default, in which case nothing of it ever touches Vulkan.
#[derive(Debug)]
pub(crate) struct ChainTimer {
    enabled: bool,
    /// The pool of `2 * TIMING_RING` timestamps, created on the first timed chain.
    pool: vk::QueryPool,
    /// Nanoseconds per timestamp tick.
    period: f32,
    /// The bits of a timestamp that mean something.
    mask: u64,
    /// The device cannot time (said once).
    unsupported: bool,
    ring: TimingRing,
    /// Query pools created: what "off costs nothing" counts.
    created: u32,
}

impl ChainTimer {
    pub(crate) fn new(enabled: bool) -> ChainTimer {
        ChainTimer {
            enabled,
            pool: vk::QueryPool::null(),
            period: 0.0,
            mask: u64::MAX,
            unsupported: false,
            ring: TimingRing::default(),
            created: 0,
        }
    }

    /// Makes the pool the first time it is needed; `false` when the device cannot time chains.
    fn ready(&mut self, device: &Device) -> bool {
        if self.pool != vk::QueryPool::null() {
            return true;
        }
        if self.unsupported {
            return false;
        }
        // SAFETY: the instance and the physical device are alive as long as `device` is.
        let bits = unsafe {
            device
                .instance
                .get_physical_device_queue_family_properties(device.physical)
                .get(device.queue_family as usize)
                .map_or(0, |family| family.timestamp_valid_bits)
        };
        if bits == 0 || device.limits.timestamp_period <= 0.0 || device.limits.timestamp_compute_and_graphics == 0 {
            tracing::warn!(target: "skarn::effects", "SKARN_EFFECTS_TIMING=1, but this queue cannot write timestamps");
            self.unsupported = true;
            return false;
        }
        let info = vk::QueryPoolCreateInfo::default()
            .query_type(vk::QueryType::TIMESTAMP)
            .query_count(2 * TIMING_RING as u32);
        // SAFETY: valid create info.
        match unsafe { device.device.create_query_pool(&info, None) } {
            Ok(pool) => {
                self.pool = pool;
                self.created += 1;
                self.period = device.limits.timestamp_period;
                self.mask = if bits >= 64 { u64::MAX } else { (1u64 << bits) - 1 };
                true
            }
            Err(err) => {
                tracing::warn!(target: "skarn::effects", ?err, "cannot create the timestamp pool, chains go untimed");
                self.unsupported = true;
                false
            }
        }
    }

    /// How many query pools were ever created (none, with timing off).
    #[cfg(test)]
    pub(crate) fn created(&self) -> u32 {
        self.created
    }

    /// Destroys the pool. The device must be idle.
    ///
    /// # Safety
    ///
    /// No submitted command buffer may still use the pool.
    pub(crate) unsafe fn destroy(&mut self, device: &ash::Device) {
        if self.pool != vk::QueryPool::null() {
            device.destroy_query_pool(self.pool, None);
            self.pool = vk::QueryPool::null();
        }
    }
}

impl VulkanRenderer {
    /// Runs the blur chain over `images`: down passes into levels `1 ..= plan.levels`, then up
    /// passes back to level 1, which ends up holding `B` (what [`BlurImages::backdrop`] returns).
    ///
    /// `valid` is the size of the region `S` holds, in physical pixels (at most the images'
    /// size): every tap clamps to it and its level-by-level halving (`ceil(n / 2^i)`), so the
    /// edge of the region repeats instead of reading what lies beyond. Nothing outside `valid`
    /// is read, so the rest of `S` (a pooled image larger than the region) may hold anything.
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
        let timed = self.begin_chain_timing(cb_render);
        if let Err(err) = self.record_chain(slot, images, &passes, valid, blur) {
            if let Some(query) = timed {
                self.chain_timer.ring.release(query);
            }
            // Abandon the half-recorded buffers (`prepare_slot` begins them anew next time).
            // SAFETY: the slot's previous submit has completed and nothing was submitted.
            unsafe {
                let _ = dev.reset_command_buffer(cb_acquire, vk::CommandBufferResetFlags::empty());
                let _ = dev.reset_command_buffer(cb_render, vk::CommandBufferResetFlags::empty());
            }
            return Err(err);
        }
        if let Some(query) = timed {
            self.end_chain_timing(cb_render, query);
        }
        // SAFETY: both buffers are recording and no rendering instance is open.
        unsafe {
            dev.end_command_buffer(cb_render)?;
            dev.end_command_buffer(cb_acquire)?;
        }
        let fence = self.slots[slot].fence;
        let value = match self.submit(&[cb_acquire, cb_render], fence) {
            Ok(value) => value,
            Err(err) => {
                if let Some(query) = timed {
                    self.chain_timer.ring.release(query);
                }
                return Err(err);
            }
        };
        if let Some(query) = timed {
            self.chain_timer.ring.submitted(query, value);
        }
        self.slots[slot].value = value;
        self.next_slot = (slot + 1) % self.slots.len();
        // From this submit on the levels hold content and rest in `SHADER_READ_ONLY_OPTIMAL`.
        for level in 1..=plan.levels {
            images.level(level).mark_initialized();
        }
        Ok(())
    }

    /// Writes the first timestamp of a chain into `cb` and returns the query pair it uses; `None`
    /// (and no Vulkan call at all) when timing is off, the device cannot time, or the ring of
    /// unread figures is full.
    fn begin_chain_timing(&mut self, cb: vk::CommandBuffer) -> Option<usize> {
        if !self.chain_timer.enabled || !self.chain_timer.ready(&self.device) {
            return None;
        }
        let query = self.chain_timer.ring.claim()?;
        let first = (2 * query) as u32;
        // SAFETY: `cb` is recording outside a rendering instance and the pool is ours; the pair is
        // free (its last figures were read), so resetting it cannot race a pending read.
        unsafe {
            let dev = &self.device.device;
            dev.cmd_reset_query_pool(cb, self.chain_timer.pool, first, 2);
            dev.cmd_write_timestamp2(cb, vk::PipelineStageFlags2::ALL_COMMANDS, self.chain_timer.pool, first);
        }
        Some(query)
    }

    /// The last timestamp of the chain whose first one [`Self::begin_chain_timing`] wrote.
    fn end_chain_timing(&mut self, cb: vk::CommandBuffer, query: usize) {
        // SAFETY: as in `begin_chain_timing`; no rendering instance is open.
        unsafe {
            self.device.device.cmd_write_timestamp2(
                cb,
                vk::PipelineStageFlags2::ALL_COMMANDS,
                self.chain_timer.pool,
                (2 * query + 1) as u32,
            );
        }
    }

    /// The GPU time, in nanoseconds, of every timed chain the GPU has finished since the last
    /// call, oldest first. Never waits: a chain still running is read next time. Empty, and no
    /// Vulkan call, while timing is off.
    pub fn take_chain_timings(&mut self) -> Vec<u64> {
        if !self.chain_timer.enabled || self.chain_timer.pool == vk::QueryPool::null() {
            return Vec::new();
        }
        let Ok(completed) = self.completed_value() else {
            return Vec::new();
        };
        let mut times = Vec::new();
        for query in self.chain_timer.ring.finished(completed) {
            let mut ticks = [0u64; 2];
            // SAFETY: the pair was written by a submit the timeline has passed, so both results
            // are available and the call does not wait.
            let read = unsafe {
                self.device.device.get_query_pool_results(
                    self.chain_timer.pool,
                    (2 * query) as u32,
                    &mut ticks,
                    vk::QueryResultFlags::TYPE_64,
                )
            };
            if read.is_ok() {
                let span = ticks[1].wrapping_sub(ticks[0]) & self.chain_timer.mask;
                times.push((span as f64 * f64::from(self.chain_timer.period)) as u64);
            }
        }
        times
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
            let extent = written_extent(dst_valid);
            let descriptor =
                self.slots[slot]
                    .descriptors
                    .alloc(&dev, set_layout, src.0.view, sampler, src.sample_layout())?;

            let mut pc = PushConstants::new();
            pc.mvp = FULL_TARGET;
            pc.quad_rect = [0.0, 0.0, extent.width as f32, extent.height as f32];
            pc.color = [pass.offset, 0.0, src_valid.0 as f32, src_valid.1 as f32];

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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_ring_hands_out_each_slot_until_the_figures_are_read() {
        let mut ring = TimingRing::default();
        let slots: Vec<usize> = (0..TIMING_RING).map(|_| ring.claim().expect("a free slot")).collect();
        assert_eq!(slots, (0..TIMING_RING).collect::<Vec<_>>());
        assert_eq!(ring.claim(), None, "a full ring leaves the chain untimed instead of waiting");
        // Submitted out of slot order, read oldest first.
        ring.submitted(3, 10);
        ring.submitted(1, 12);
        ring.submitted(2, 30);
        assert_eq!(ring.finished(11), [3]);
        assert!(ring.finished(11).is_empty(), "read once");
        assert_eq!(ring.finished(12), [1]);
        // The next in line is slot 0 again, which still waits for a submit that never came.
        assert_eq!(ring.claim(), None);
        ring.release(0);
        assert_eq!(ring.claim(), Some(0));
    }

    #[test]
    fn a_chain_not_yet_submitted_is_not_finished_and_a_released_one_is_free() {
        let mut ring = TimingRing::default();
        let slot = ring.claim().unwrap();
        assert!(ring.finished(u64::MAX - 1).is_empty());
        ring.release(slot);
        assert_eq!(ring.waiting[slot], None);
    }

    #[test]
    fn a_timer_that_is_off_creates_nothing() {
        let timer = ChainTimer::new(false);
        assert_eq!(timer.created(), 0);
        assert_eq!(timer.pool, vk::QueryPool::null());
    }
}
