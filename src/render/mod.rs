//! Skarn's Vulkan renderer.
//!
//! This module implements Smithay 0.7's renderer trait family on top of ash 0.38 so that
//! `DrmCompositor` can drive it for KMS output while every buffer stays a dma-buf:
//!
//! * [`VulkanRenderer`] owns the Vulkan device, queue, pipelines and caches.
//! * [`VulkanTexture`] is a sampled image (an imported client dma-buf, an uploaded shm buffer,
//!   or an offscreen texture from `Offscreen<VulkanTexture>`).
//! * [`VulkanTarget`] is a render target bound from a dma-buf (`Bind<Dmabuf>`), i.e. a
//!   GBM-allocated scanout buffer imported as a colour attachment, or from an offscreen
//!   texture (`Bind<VulkanTexture>`), which later frames can sample.
//! * [`VulkanFrame`] records one frame into a command buffer with dynamic rendering.
//! * [`VulkanFence`] wraps an exported `sync_file` so `DrmCompositor` can pass the render
//!   fence to the atomic commit as `IN_FENCE_FD` without any CPU wait.
//!
//! Synchronisation model:
//!
//! * A single timeline semaphore is signalled with an increasing value by every submit.
//!   A frame records into a slot of a ring whose previous frame has completed; when every
//!   slot is still in flight the ring grows (from three up to sixteen slots) instead of
//!   blocking the CPU on the GPU. GPU objects are destroyed through a deferred queue once the
//!   timeline has passed the last submit that could have used them.
//! * Imported dma-bufs are owned by `VK_QUEUE_FAMILY_FOREIGN_EXT` between frames and
//!   acquired/released around every use, which is what makes the results visible to the
//!   display engine (NVIDIA has no implicit dma-buf synchronisation). A readback of a dma-buf
//!   also waits on the GPU for every earlier submit, which may have rendered into it: the
//!   barriers of a release to the foreign queue family and a later acquire from it do not
//!   order the two on their own.
//! * Uploaded and offscreen textures stay on our queue and rest in `SHADER_READ_ONLY_OPTIMAL`
//!   between uses; the layout transitions around an upload, a render into an offscreen
//!   texture or a readback are the only synchronisation they need.
//! * `Frame::finish` exports the frame's fence as a `SYNC_FD`; the export resets the
//!   `VkFence`, so only the fd and the timeline value are ever waited on.
//! * An asynchronous readback ([`VulkanRenderer::copy_texture_async`]) is submitted with a
//!   fence of its own, exported the same way for the event loop to watch. The fence signals
//!   from the same submit as the copy's timeline value, so mapping the copy once the fd is
//!   readable does not wait.
//!
//! Colour pipeline (`docs/HDR.md`):
//!
//! * [`VulkanRenderer::set_output_color`] tells the renderer how the render targets of the
//!   following frames are encoded (sRGB SDR by default, or PQ/BT.2020 for HDR outputs) and
//!   how SDR content is mapped into them (SDR white level and decoding curve).
//! * [`VulkanFrame::set_source_color`] tags the source of the *next* draw; anything not
//!   tagged is sRGB SDR (solid colours, the clear colour, shm and untagged client buffers).
//! * Every draw pushes a [`crate::color::math::Conversion`] (curves, scales, primaries
//!   matrix) to the fragment shaders, which decode, convert and re-encode per pixel in
//!   `shaders/color.glsl`. When source and output encodings agree the conversion is the
//!   identity and the shaders touch nothing, so SDR-on-SDR and PQ-on-PQ are bit-exact.
//! * FP16 (`Abgr16161616f`/`Xbgr16161616f`) targets and textures are first class; blending
//!   happens in the encoded space of the target, exactly like the 8-bit path.
//!
//! See `docs/ARCHITECTURE.md` for the design.

pub mod bench;
pub mod selftest;

pub mod blur;
mod device;
mod dmabuf;
mod export;
mod format;
mod frame;
mod gputime;
mod math;
mod offscreen;
mod pipeline;
mod sync;
mod texture;
mod upload;
mod xform;

use std::collections::HashMap;
use std::fmt;
use std::os::fd::{FromRawFd, IntoRawFd, OwnedFd};
use std::sync::atomic::AtomicBool;
use std::sync::mpsc::{Receiver, Sender};
use std::sync::Arc;

use ash::vk;
use smithay::backend::allocator::{
    dmabuf::{Dmabuf, WeakDmabuf},
    format::FormatSet,
    Buffer as _, Format, Fourcc,
};
use smithay::backend::drm::DrmNode;
use smithay::backend::renderer::{
    sync::SyncPoint, Bind, ContextId, DebugFlags, ImportDma, ImportDmaWl, Renderer, RendererSuper,
    TextureFilter,
};
use smithay::backend::SwapBuffersError;
use smithay::reexports::wayland_server::protocol::wl_shm;
use smithay::utils::{Physical, Rectangle, Size, Transform};

use crate::color::math::{self as color_math, Conversion};
use crate::color::{ImageDescription, OutputColorState};
use device::{Device, DeviceSelector};
use format::FormatSupport;
use pipeline::{DescriptorArena, PipelineCache, PushConstants, Samplers};
use texture::{Retire, TargetImage, TextureInner, TextureKind};
use upload::UploadBatch;

// Public API re-exports (the backend and shell modules compile against these names).
#[allow(unused_imports)]
pub use export::{PendingReadback, VulkanTextureMapping};
pub use frame::{
    outside_hole, shadow_coverage, CornerClip, PassStats, RenderStats, RenderTimes, ShadowParams, VulkanFrame,
};
pub use gputime::GpuTiming;
pub use sync::VulkanFence;
pub use texture::{VulkanTarget, VulkanTexture};
pub use xform::Xf;

/// Frame slots created with the renderer: the ring the display path has always had. An output
/// renders its next frame only after the previous one flipped, so with up to three outputs
/// the display path finds a free slot every time and never grows the ring.
const INITIAL_FRAME_SLOTS: usize = 3;

/// The most frame slots the ring grows to. Renders beyond the display path (captures,
/// thumbnails, readbacks) can put several frames in flight at once; only with this many in
/// flight does the next frame wait on the CPU for the oldest one. The ring never shrinks: a
/// slot is two command buffers, a fence and the descriptor pools it has needed so far.
const MAX_FRAME_SLOTS: usize = 16;

/// Errors produced by the Vulkan renderer.
#[derive(Debug, thiserror::Error)]
pub enum VulkanError {
    #[error("failed to load the Vulkan library: {0}")]
    Load(#[from] ash::LoadingError),
    #[error("Vulkan call failed: {0}")]
    Vk(#[from] ash::vk::Result),
    #[error("no Vulkan physical device matches DRM node {0:?}")]
    NoDeviceForNode(Option<DrmNode>),
    #[error("required Vulkan extension missing: {0}")]
    MissingExtension(&'static str),
    #[error("unsupported format {0:?}")]
    UnsupportedFormat(Fourcc),
    #[error("unsupported wl_shm format {0:?}")]
    UnsupportedShmFormat(wl_shm::Format),
    #[error("unsupported format/modifier {0:?}")]
    UnsupportedModifier(Format),
    #[error("multi-plane dma-bufs are not supported yet ({0} planes)")]
    MultiPlane(usize),
    #[error("no suitable memory type")]
    NoMemoryType,
    #[error("the device's push constant limit ({limit} bytes) is below the {needed} bytes the shaders need")]
    PushConstantsTooSmall { limit: u32, needed: u32 },
    #[error("dma-buf import failed: {0}")]
    DmabufImport(String),
    #[error("shm buffer access failed: {0}")]
    BufferAccess(#[from] smithay::wayland::shm::BufferAccessError),
    #[error("unexpected buffer type")]
    UnexpectedBufferType,
    #[error("unexpected buffer size: expected at least {expected} bytes, got {actual}")]
    UnexpectedSize { expected: usize, actual: usize },
    #[error("sync wait interrupted")]
    SyncInterrupted,
    #[error("texture mapping failed: {0}")]
    Mapping(String),
    #[error("{0}")]
    Other(String),
}

impl VulkanError {
    /// Whether the device is gone (`VK_ERROR_DEVICE_LOST`): nothing rendered on it works again.
    pub fn is_device_lost(&self) -> bool {
        matches!(self, VulkanError::Vk(vk::Result::ERROR_DEVICE_LOST))
    }
}

impl From<VulkanError> for SwapBuffersError {
    fn from(err: VulkanError) -> SwapBuffersError {
        match err {
            VulkanError::Vk(vk::Result::ERROR_DEVICE_LOST)
            | VulkanError::Load(_)
            | VulkanError::NoDeviceForNode(_)
            | VulkanError::MissingExtension(_) => SwapBuffersError::ContextLost(Box::new(err)),
            other => SwapBuffersError::TemporaryFailure(Box::new(other)),
        }
    }
}

/// One entry of the in-flight frame ring.
pub(crate) struct FrameSlot {
    /// Ownership-acquire barriers for the frame (submitted first).
    cb_acquire: vk::CommandBuffer,
    /// The rendering itself plus the release barriers.
    cb_render: vk::CommandBuffer,
    /// Exportable (`SYNC_FD`) fence signalled by the frame's submit.
    fence: vk::Fence,
    /// Timeline value of the slot's last submit (0 = never used).
    value: u64,
    /// Descriptor sets of the frame; reset when the slot is reused.
    descriptors: DescriptorArena,
}

/// The first slot, going round the ring from `start`, whose last submit (`values`, in ring
/// order) the timeline has passed; a slot that was never used (value 0) is always free.
fn pick_free_slot(values: impl Iterator<Item = u64>, completed: u64, start: usize) -> Option<usize> {
    let mut wrapped = None;
    for (index, value) in values.enumerate() {
        if value > completed {
            continue;
        }
        if index >= start {
            return Some(index);
        }
        wrapped.get_or_insert(index);
    }
    wrapped
}

/// The slot with the oldest submit, i.e. the first to complete: timeline values rise with
/// every submit and the queue signals them in order.
fn oldest_slot(values: impl Iterator<Item = u64>) -> usize {
    values
        .enumerate()
        .min_by_key(|&(_, value)| value)
        .map_or(0, |(index, _)| index)
}

/// The renderer: one per GPU.
pub struct VulkanRenderer {
    device: Arc<Device>,
    formats: FormatSupport,
    context_id: ContextId<VulkanTexture>,
    debug_flags: DebugFlags,
    min_filter: TextureFilter,
    mag_filter: TextureFilter,
    command_pool: vk::CommandPool,
    timeline: vk::Semaphore,
    /// The highest timeline value handed to a submit so far.
    last_submitted: u64,
    /// The frame ring: `INITIAL_FRAME_SLOTS` up to `MAX_FRAME_SLOTS` slots.
    slots: Vec<FrameSlot>,
    /// Where the search for a free slot starts: the one after the last frame's.
    next_slot: usize,
    pipelines: PipelineCache,
    samplers: Samplers,
    /// Binary semaphores (imported sync fds) the next submit must wait on.
    pending_waits: Vec<vk::Semaphore>,
    upload: Option<UploadBatch>,
    /// Persistently mapped memory the uploads are staged in.
    staging: Vec<upload::StagingChunk>,
    /// Upload command buffers (with the timeline value of their last submit) to record again.
    upload_cbs: Vec<(vk::CommandBuffer, u64)>,
    dmabuf_textures: HashMap<WeakDmabuf, VulkanTexture>,
    targets: HashMap<WeakDmabuf, Arc<TargetImage>>,
    retire_tx: Sender<Retire>,
    retire_rx: Receiver<Retire>,
    /// Objects waiting for the timeline to pass their value before destruction.
    retire_queue: Vec<(u64, Retire)>,
    scratch_non_opaque: Vec<Rectangle<i32, Physical>>,
    scratch_opaque: Vec<Rectangle<i32, Physical>>,
    /// How the render targets are encoded and how SDR content is mapped into them.
    output_color: OutputColorState,
    /// The conversion computed for the last source description drawn (with `output_color`).
    conversion_cache: Option<(ImageDescription, Conversion)>,
    /// What the frames since the last [`VulkanRenderer::take_stats`] drew.
    stats: RenderStats,
    /// Where the CPU time of the frames went since `take_times`.
    times: RenderTimes,
    /// How many times a frame or blur chain had to wait on the CPU for the GPU to free its slot
    /// (every slot of a full ring in flight): the no-stall promise of the blur, counted.
    blocked_waits: u64,
    /// GPU timestamps around the blur chains (`SKARN_EFFECTS_TIMING=1`; inert otherwise).
    chain_timer: blur::pass::ChainTimer,
    /// Timestamps around the frames (`skarn::gpu`); off unless asked for.
    gpu_timer: gputime::GpuTimer,
}

impl fmt::Debug for VulkanRenderer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("VulkanRenderer")
            .field("device", &self.device)
            .field("context_id", &self.context_id)
            .field("last_submitted", &self.last_submitted)
            .field("dmabuf_textures", &self.dmabuf_textures.len())
            .field("targets", &self.targets.len())
            .field("output_color", &self.output_color)
            .finish_non_exhaustive()
    }
}

impl VulkanRenderer {
    /// Creates a renderer on the physical device whose DRM primary or render node matches `node`.
    pub fn new(node: &DrmNode) -> Result<Self, VulkanError> {
        let device = Device::new(DeviceSelector::Node(node))?;
        Self::with_device(device)
    }

    /// Creates a renderer on the first suitable physical device (used by the self test).
    pub fn new_for_any_device() -> Result<Self, VulkanError> {
        let device = Device::new(DeviceSelector::Any)?;
        Self::with_device(device)
    }

    fn with_device(device: Arc<Device>) -> Result<Self, VulkanError> {
        let formats = FormatSupport::query(&device);
        tracing::info!(
            device = %device.name,
            dmabuf_formats = formats.dmabuf_formats.iter().count(),
            render_formats = formats.render_formats.iter().count(),
            mem_formats = ?formats.mem_formats,
            offscreen_formats = ?formats.offscreen_formats,
            "Vulkan format support"
        );
        for f in formats.render_formats.iter() {
            tracing::debug!(fourcc = ?f.code, modifier = ?f.modifier, "render format");
        }

        // The colour conversion parameters travel as push constants (Vulkan guarantees only
        // 128 bytes; the shaders need 240).
        let limit = device.limits.max_push_constants_size;
        if limit < PushConstants::SIZE {
            tracing::error!(
                device = %device.name,
                limit,
                needed = PushConstants::SIZE,
                "maxPushConstantsSize too small for the colour pipeline"
            );
            return Err(VulkanError::PushConstantsTooSmall {
                limit,
                needed: PushConstants::SIZE,
            });
        }

        let dev = &device.device;
        let mut pipelines = PipelineCache::new(dev)?;
        pipelines.open_cache(&device);
        let samplers = match Samplers::new(dev) {
            Ok(s) => s,
            Err(err) => {
                let mut pipelines = pipelines;
                // SAFETY: nothing uses the pipelines yet.
                unsafe { pipelines.destroy(dev) };
                return Err(err);
            }
        };

        let gpu_timing = GpuTiming::from_environment();
        let (retire_tx, retire_rx) = std::sync::mpsc::channel();
        let mut renderer = VulkanRenderer {
            device: device.clone(),
            formats,
            context_id: ContextId::new(),
            debug_flags: DebugFlags::empty(),
            min_filter: TextureFilter::Linear,
            mag_filter: TextureFilter::Linear,
            command_pool: vk::CommandPool::null(),
            timeline: vk::Semaphore::null(),
            last_submitted: 0,
            slots: Vec::new(),
            next_slot: 0,
            pipelines,
            samplers,
            pending_waits: Vec::new(),
            upload: None,
            staging: Vec::new(),
            upload_cbs: Vec::new(),
            dmabuf_textures: HashMap::new(),
            targets: HashMap::new(),
            retire_tx,
            retire_rx,
            retire_queue: Vec::new(),
            scratch_non_opaque: Vec::new(),
            scratch_opaque: Vec::new(),
            output_color: OutputColorState::SDR,
            conversion_cache: None,
            stats: RenderStats::default(),
            times: RenderTimes::default(),
            blocked_waits: 0,
            chain_timer: blur::pass::ChainTimer::new(
                crate::effects::stats::timing_enabled() || gpu_timing != GpuTiming::Off,
            ),
            gpu_timer: gputime::GpuTimer::new(gpu_timing),
        };
        // From here on `Drop` cleans up whatever has been created.

        let pool_info = vk::CommandPoolCreateInfo::default()
            .queue_family_index(device.queue_family)
            .flags(vk::CommandPoolCreateFlags::RESET_COMMAND_BUFFER);
        // SAFETY: valid create info.
        renderer.command_pool = unsafe { dev.create_command_pool(&pool_info, None) }?;

        let mut timeline_info = vk::SemaphoreTypeCreateInfo::default()
            .semaphore_type(vk::SemaphoreType::TIMELINE)
            .initial_value(0);
        let semaphore_info = vk::SemaphoreCreateInfo::default().push_next(&mut timeline_info);
        // SAFETY: valid create info.
        renderer.timeline = unsafe { dev.create_semaphore(&semaphore_info, None) }?;

        for _ in 0..INITIAL_FRAME_SLOTS {
            let slot = renderer.create_slot()?;
            renderer.slots.push(slot);
        }

        Ok(renderer)
    }

    /// Creates an unused frame slot: two command buffers from the pool and a fence that can be
    /// exported as a `SYNC_FD` when the device supports it.
    fn create_slot(&self) -> Result<FrameSlot, VulkanError> {
        let dev = &self.device.device;
        let cb_acquire = self.allocate_command_buffer()?;
        let cb_render = match self.allocate_command_buffer() {
            Ok(cb) => cb,
            Err(err) => {
                // SAFETY: never submitted.
                unsafe { dev.free_command_buffers(self.command_pool, &[cb_acquire]) };
                return Err(err);
            }
        };
        let fence = match self.create_fence() {
            Ok(fence) => fence,
            Err(err) => {
                // SAFETY: never submitted.
                unsafe { dev.free_command_buffers(self.command_pool, &[cb_acquire, cb_render]) };
                return Err(err);
            }
        };
        Ok(FrameSlot {
            cb_acquire,
            cb_render,
            fence,
            value: 0,
            descriptors: DescriptorArena::new(),
        })
    }

    /// Creates an unsignalled fence that can be exported as a `SYNC_FD` when the device
    /// supports it (see [`Self::export_fence`]).
    fn create_fence(&self) -> Result<vk::Fence, VulkanError> {
        let mut export_info =
            vk::ExportFenceCreateInfo::default().handle_types(vk::ExternalFenceHandleTypeFlags::SYNC_FD);
        let mut fence_info = vk::FenceCreateInfo::default();
        if self.device.fence_export_supported {
            fence_info = fence_info.push_next(&mut export_info);
        }
        // SAFETY: valid create info.
        self.device.note_created();
        Ok(unsafe { self.device.device.create_fence(&fence_info, None) }?)
    }

    /// Exports `fence`, signalled by the submit that signals timeline `value`, as a
    /// `sync_file`. The export resets the fence (copy transference), so from then on only the
    /// fd and the timeline value may be waited on.
    ///
    /// `None` means nothing is left to wait for: the fence had signalled before the export,
    /// or it could not be exported and this waited for the timeline instead. A submit is never
    /// handed out with neither a fence nor a completed wait.
    pub(crate) fn export_fence(&self, fence: vk::Fence, value: u64) -> Result<Option<OwnedFd>, VulkanError> {
        if self.device.fence_export_supported {
            let info = vk::FenceGetFdInfoKHR::default()
                .fence(fence)
                .handle_type(vk::ExternalFenceHandleTypeFlags::SYNC_FD);
            // SAFETY: the fence has a pending signal operation from the submit of `value`.
            match unsafe { self.device.ext_fence_fd.get_fence_fd(&info) } {
                Ok(raw) if raw >= 0 => {
                    // SAFETY: `vkGetFenceFdKHR` returns a new fd owned by us.
                    return Ok(Some(unsafe { OwnedFd::from_raw_fd(raw) }));
                }
                Ok(-1) => {
                    // The spec allows -1 for a SYNC_FD export of an already signaled fence:
                    // the GPU work is complete, nothing to wait for.
                    tracing::trace!("fence already signaled at export time");
                    return Ok(None);
                }
                Ok(raw) => {
                    tracing::warn!(raw, "vkGetFenceFdKHR returned an invalid fd; waiting on the CPU instead");
                }
                Err(err) => {
                    tracing::warn!(?err, "vkGetFenceFdKHR failed; waiting on the CPU instead");
                }
            }
        }
        self.wait_timeline(value)?;
        Ok(None)
    }

    /// The global queue priority the queue has (`default` when none was granted), for logs and the
    /// benchmark's header.
    pub fn global_priority(&self) -> &'static str {
        device::priority_name(self.device.global_priority)
    }

    /// The DRM render node of the underlying physical device, if it exposes one.
    pub fn render_node(&self) -> Option<DrmNode> {
        self.device.render_node
    }

    /// Formats (fourcc + modifier) this renderer can render into (`COLOR_ATTACHMENT`).
    pub fn render_formats(&self) -> FormatSet {
        self.formats.render_formats.clone()
    }

    /// DMA-BUF formats advertised to clients, with device-specific presentation workarounds.
    /// `ImportDma::dmabuf_formats` still describes every format the renderer can sample.
    pub fn client_dmabuf_formats(&self) -> FormatSet {
        let mut driver = vk::PhysicalDeviceDriverProperties::default();
        let mut properties = vk::PhysicalDeviceProperties2::default().push_next(&mut driver);
        // SAFETY: the physical device belongs to this live instance.
        unsafe {
            self.device.instance.get_physical_device_properties2(self.device.physical, &mut properties);
        }
        let formats = format::client_dmabuf_formats(&self.formats.dmabuf_formats, driver.driver_id);
        if formats.iter().count() != self.formats.dmabuf_formats.iter().count() {
            tracing::info!(
                device = %self.device.name,
                "withholding XR30/AR30 from client dmabuf feedback to avoid NVIDIA red/blue swaps"
            );
        }
        formats
    }

    /// The longest side of an image this renderer renders into, offscreen texture or imported
    /// dma-buf: the device's image and framebuffer limits (window captures stay within it).
    pub fn max_target_side(&self) -> i32 {
        let limits = &self.device.limits;
        let side = limits
            .max_image_dimension2_d
            .min(limits.max_framebuffer_width)
            .min(limits.max_framebuffer_height);
        i32::try_from(side).unwrap_or(i32::MAX)
    }

    /// What the frames drew since the last call (draws and the pixels their scissors covered, per
    /// pass), and starts counting anew. The backend takes it around one output's render, so the
    /// figures are that frame's: the measure of how much GPU work a frame cost.
    pub fn take_stats(&mut self) -> RenderStats {
        std::mem::take(&mut self.stats)
    }

    /// Where the frames' CPU time went since the last call (the stages of a frame, waits
    /// apart), and starts counting anew. The backend takes it around one output's render.
    pub fn take_times(&mut self) -> RenderTimes {
        std::mem::take(&mut self.times)
    }

    /// Sets how the render targets of the following frames are encoded (SDR sRGB passthrough
    /// or PQ/BT.2020) and how SDR sources are mapped into them. Applies to every `render()`
    /// until changed; the backend sets it before each `render_frame`. The default is
    /// [`OutputColorState::SDR`].
    pub fn set_output_color(&mut self, state: OutputColorState) {
        if state == self.output_color {
            return;
        }
        tracing::debug!(
            description = %state.description,
            sdr_white = state.sdr_white,
            sdr_transfer = ?state.sdr_transfer,
            "output colour state changed"
        );
        self.output_color = state;
        self.conversion_cache = None;
    }

    /// The current output colour state (see [`VulkanRenderer::set_output_color`]).
    pub fn output_color(&self) -> OutputColorState {
        self.output_color
    }

    /// The conversion from `source` to the current output encoding; the last result is cached
    /// because consecutive draws almost always share a description.
    pub(crate) fn conversion_for(&mut self, source: &ImageDescription) -> Conversion {
        if let Some((cached, conversion)) = &self.conversion_cache {
            if cached == source {
                return *conversion;
            }
        }
        let conversion = color_math::conversion(source, &self.output_color);
        self.conversion_cache = Some((*source, conversion));
        conversion
    }

    /// Tells whether the Vulkan device still exists once the renderer is gone: what was made
    /// on it (textures, exports) keeps it.
    #[cfg(test)]
    pub(crate) fn device_watch(&self) -> std::sync::Weak<dyn std::any::Any + Send + Sync> {
        let device: Arc<dyn std::any::Any + Send + Sync> = self.device.clone();
        Arc::downgrade(&device)
    }

    /// The name of the Vulkan physical device.
    pub fn device_name(&self) -> &str {
        &self.device.name
    }

    /// Allocates a primary command buffer from the renderer's pool.
    pub(crate) fn allocate_command_buffer(&self) -> Result<vk::CommandBuffer, VulkanError> {
        let info = vk::CommandBufferAllocateInfo::default()
            .command_pool(self.command_pool)
            .level(vk::CommandBufferLevel::PRIMARY)
            .command_buffer_count(1);
        // SAFETY: valid pool.
        self.device.note_created();
        let cbs = unsafe { self.device.device.allocate_command_buffers(&info) }?;
        Ok(cbs[0])
    }

    /// Blocks until the timeline semaphore reaches `value`.
    pub(crate) fn wait_timeline(&self, value: u64) -> Result<(), VulkanError> {
        if value == 0 {
            return Ok(());
        }
        let semaphores = [self.timeline];
        let values = [value];
        let info = vk::SemaphoreWaitInfo::default()
            .semaphores(&semaphores)
            .values(&values);
        loop {
            // SAFETY: valid timeline semaphore.
            match unsafe { self.device.device.wait_semaphores(&info, u64::MAX) } {
                Ok(()) => return Ok(()),
                Err(vk::Result::TIMEOUT) => continue,
                Err(err) => return Err(err.into()),
            }
        }
    }

    /// The last timeline value the GPU has completed.
    fn completed_value(&self) -> Result<u64, VulkanError> {
        // SAFETY: valid timeline semaphore.
        Ok(unsafe { self.device.device.get_semaphore_counter_value(self.timeline) }?)
    }

    /// Submits command buffers on the graphics queue, waiting on every pending imported fence
    /// and signalling the next timeline value (returned). `fence` may be null.
    pub(crate) fn submit(&mut self, command_buffers: &[vk::CommandBuffer], fence: vk::Fence) -> Result<u64, VulkanError> {
        self.submit_after_earlier(command_buffers, fence, vk::PipelineStageFlags2::NONE)
    }

    /// [`Self::submit`], with the `after_earlier` stages of the command buffers also waiting
    /// on the GPU until every earlier submit has completed (the timeline value of the last
    /// one). `NONE` waits for nothing, which is [`Self::submit`].
    ///
    /// Barriers alone cannot order a use of a dma-buf after an earlier submit that handed it
    /// to the foreign queue family: the release has an empty second scope, the acquire an
    /// empty first scope, and whatever sits between them is meant to be the foreign side's
    /// own synchronisation. When there is none, because the image never left our queue in
    /// between, this wait takes its place. An acquire recorded into the command buffers must
    /// name the same stages as its first scope, so the ownership transfer itself happens after
    /// the wait.
    pub(crate) fn submit_after_earlier(
        &mut self,
        command_buffers: &[vk::CommandBuffer],
        fence: vk::Fence,
        after_earlier: vk::PipelineStageFlags2,
    ) -> Result<u64, VulkanError> {
        let value = self.last_submitted + 1;
        let mut waits: Vec<vk::SemaphoreSubmitInfo> = self
            .pending_waits
            .iter()
            .map(|&semaphore| {
                vk::SemaphoreSubmitInfo::default()
                    .semaphore(semaphore)
                    .stage_mask(vk::PipelineStageFlags2::ALL_COMMANDS)
            })
            .collect();
        if !after_earlier.is_empty() && self.last_submitted > 0 {
            // A timeline semaphore may be waited on and signalled by one submit as long as the
            // signal is the higher value; the earlier submits on the queue signal this one.
            waits.push(
                vk::SemaphoreSubmitInfo::default()
                    .semaphore(self.timeline)
                    .value(self.last_submitted)
                    .stage_mask(after_earlier),
            );
        }
        let cbs: Vec<vk::CommandBufferSubmitInfo> = command_buffers
            .iter()
            .map(|&cb| vk::CommandBufferSubmitInfo::default().command_buffer(cb))
            .collect();
        let signals = [vk::SemaphoreSubmitInfo::default()
            .semaphore(self.timeline)
            .value(value)
            .stage_mask(vk::PipelineStageFlags2::ALL_COMMANDS)];
        let submit = vk::SubmitInfo2::default()
            .wait_semaphore_infos(&waits)
            .command_buffer_infos(&cbs)
            .signal_semaphore_infos(&signals);
        // SAFETY: every command buffer is in the executable state; the semaphores are valid.
        let result = unsafe { self.device.device.queue_submit2(self.device.queue, &[submit], fence) };
        match result {
            Ok(()) => {
                self.last_submitted = value;
                let retire_at = value;
                for semaphore in self.pending_waits.drain(..) {
                    self.retire_queue.push((retire_at, Retire::Semaphore(semaphore)));
                }
                Ok(value)
            }
            Err(err) => {
                tracing::error!(?err, "vkQueueSubmit2 failed");
                let retire_at = self.last_submitted;
                for semaphore in self.pending_waits.drain(..) {
                    self.retire_queue.push((retire_at, Retire::Semaphore(semaphore)));
                }
                Err(err.into())
            }
        }
    }

    /// Drops cache entries whose dma-buf is gone, moves dropped objects into the retire queue
    /// and destroys everything the GPU has finished with.
    pub(crate) fn housekeeping(&mut self) -> Result<(), VulkanError> {
        self.prune_caches();
        self.drain_garbage();
        self.poll_gpu_timing();
        self.collect_garbage()
    }

    fn prune_caches(&mut self) {
        self.dmabuf_textures.retain(|weak, _| !weak.is_gone());
        self.targets.retain(|weak, _| !weak.is_gone());
    }

    /// Moves objects dropped since the last call into the retire queue. Anything dropped can
    /// only have been used by submits up to `last_submitted`.
    fn drain_garbage(&mut self) {
        let value = self.last_submitted;
        while let Ok(item) = self.retire_rx.try_recv() {
            self.retire_queue.push((value, item));
        }
    }

    fn collect_garbage(&mut self) -> Result<(), VulkanError> {
        if self.retire_queue.is_empty() {
            return Ok(());
        }
        let completed = self.completed_value()?;
        let pool = self.command_pool;
        let dev = &self.device.device;
        self.retire_queue.retain_mut(|(value, item)| {
            if *value <= completed {
                let item = std::mem::replace(item, Retire::Semaphore(vk::Semaphore::null()));
                // SAFETY: the timeline passed the last submit that referenced the object.
                unsafe { item.destroy(dev, pool) };
                false
            } else {
                true
            }
        });
        Ok(())
    }

    /// The slot the next frame records into: the first one from `next_slot` on whose previous
    /// frame has completed, so with an idle GPU frames go round the ring as they always did.
    /// When every slot is still in flight the ring grows by one slot rather than waiting; only
    /// a full ring (or a slot that cannot be created) makes the frame wait for the oldest.
    pub(crate) fn acquire_slot(&mut self) -> Result<usize, VulkanError> {
        let completed = self.completed_value()?;
        if let Some(index) = pick_free_slot(self.slots.iter().map(|slot| slot.value), completed, self.next_slot) {
            return Ok(index);
        }
        if self.slots.len() < MAX_FRAME_SLOTS {
            match self.create_slot() {
                Ok(slot) => {
                    self.slots.push(slot);
                    tracing::debug!(slots = self.slots.len(), "every frame slot is in flight, grew the ring");
                    return Ok(self.slots.len() - 1);
                }
                Err(err) => tracing::warn!(?err, "failed to grow the frame slot ring, waiting for the oldest slot"),
            }
        } else {
            tracing::debug!(slots = self.slots.len(), "every frame slot is in flight, waiting for the oldest");
        }
        Ok(oldest_slot(self.slots.iter().map(|slot| slot.value)))
    }

    /// Vulkan objects (images, buffers, fences, semaphores, command buffers, descriptor pools)
    /// created since the renderer was: a frame in steady state creates none.
    pub fn objects_created(&self) -> u64 {
        self.device.created() + self.slots.iter().map(|slot| slot.descriptors.pools_created()).sum::<u64>()
    }

    /// The number of slots in the frame ring (the self test checks that it grows).
    fn frame_slots(&self) -> usize {
        self.slots.len()
    }

    /// How often recording had to wait for the GPU because the whole ring was in flight.
    fn blocked_waits(&self) -> u64 {
        self.blocked_waits
    }

    /// Waits for the slot's previous frame (already complete unless [`Self::acquire_slot`]
    /// found the ring full), resets its command buffers, fence and descriptor pools and
    /// starts recording.
    pub(crate) fn prepare_slot(&mut self, index: usize) -> Result<(), VulkanError> {
        let value = self.slots[index].value;
        let waiting = std::time::Instant::now();
        if value > 0 && value > self.completed_value()? {
            self.blocked_waits += 1;
            self.times.blocked += 1;
        }
        self.wait_timeline(value)?;
        self.times.slot_wait += waiting.elapsed();
        let slot = &mut self.slots[index];
        let dev = &self.device.device;
        // SAFETY: the slot's previous submit has completed (timeline wait above).
        unsafe {
            dev.reset_command_buffer(slot.cb_acquire, vk::CommandBufferResetFlags::empty())?;
            dev.reset_command_buffer(slot.cb_render, vk::CommandBufferResetFlags::empty())?;
            dev.reset_fences(&[slot.fence])?;
            slot.descriptors.reset(dev);
            let begin = vk::CommandBufferBeginInfo::default().flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT);
            dev.begin_command_buffer(slot.cb_acquire, &begin)?;
            dev.begin_command_buffer(slot.cb_render, &begin)?;
        }
        Ok(())
    }

    /// Makes the next submit wait for `sync` on the GPU when possible, on the CPU otherwise.
    pub(crate) fn wait_sync(&mut self, sync: &SyncPoint) -> Result<(), VulkanError> {
        if sync.is_reached() {
            return Ok(());
        }
        // Our own fences and any other exportable fence are sync_files: import them.
        let fd = if let Some(fence) = sync.get::<VulkanFence>() {
            fence.as_fd().try_clone_to_owned().ok()
        } else {
            sync.export()
        };
        if let Some(fd) = fd {
            if self.device.semaphore_import_supported {
                match self.import_sync_fd(fd) {
                    Ok(semaphore) => {
                        self.pending_waits.push(semaphore);
                        return Ok(());
                    }
                    Err(err) => tracing::warn!(?err, "importing sync_file into a semaphore failed, waiting on the CPU"),
                }
            }
        }
        let waiting = std::time::Instant::now();
        let waited = sync.wait().map_err(|_| VulkanError::SyncInterrupted);
        self.times.sync_wait += waiting.elapsed();
        waited
    }

    /// Imports a sync_file into a fresh binary semaphore (temporary import).
    fn import_sync_fd(&self, fd: OwnedFd) -> Result<vk::Semaphore, VulkanError> {
        let dev = &self.device.device;
        // SAFETY: valid create info; the semaphore is destroyed if the import fails.
        self.device.note_created();
        let semaphore = unsafe { dev.create_semaphore(&vk::SemaphoreCreateInfo::default(), None) }?;
        let raw = fd.into_raw_fd();
        let info = vk::ImportSemaphoreFdInfoKHR::default()
            .semaphore(semaphore)
            .flags(vk::SemaphoreImportFlags::TEMPORARY)
            .handle_type(vk::ExternalSemaphoreHandleTypeFlags::SYNC_FD)
            .fd(raw);
        // SAFETY: the fd is a sync_file we own; Vulkan takes ownership on success.
        match unsafe { self.device.ext_semaphore_fd.import_semaphore_fd(&info) } {
            Ok(()) => Ok(semaphore),
            Err(err) => {
                // SAFETY: import failed, so the fd is still ours and the semaphore unused.
                unsafe {
                    drop(OwnedFd::from_raw_fd(raw));
                    dev.destroy_semaphore(semaphore, None);
                }
                Err(err.into())
            }
        }
    }

    /// Looks up a cached dma-buf import, validating that the weak key still points at `dmabuf`.
    fn cached<T: Clone>(map: &mut HashMap<WeakDmabuf, T>, dmabuf: &Dmabuf) -> Option<T> {
        let weak = dmabuf.weak();
        if let Some((key, value)) = map.get_key_value(&weak) {
            if key.upgrade().is_some_and(|d| &d == dmabuf) {
                return Some(value.clone());
            }
            // Stale entry whose allocation address was reused: drop it (the GPU objects go
            // through the retire queue).
            map.remove(&weak);
        }
        None
    }
}

impl Drop for VulkanRenderer {
    fn drop(&mut self) {
        let dev = self.device.device.clone();
        let pool = self.command_pool;
        // SAFETY: the device is idle after `device_wait_idle`, so every object can be
        // destroyed; nothing else references the pool, slots or pipelines.
        unsafe {
            if let Err(err) = dev.device_wait_idle() {
                tracing::warn!(?err, "vkDeviceWaitIdle failed while dropping the renderer");
            }
            if let Some(batch) = self.upload.take() {
                dev.free_command_buffers(pool, &[batch.cb]);
                for (buffer, memory) in batch.staging {
                    dev.destroy_buffer(buffer, None);
                    dev.free_memory(memory, None);
                }
                drop(batch.textures);
            }
            for semaphore in self.pending_waits.drain(..) {
                dev.destroy_semaphore(semaphore, None);
            }
            for chunk in self.staging.drain(..) {
                chunk.destroy(&dev);
            }
            for (cb, _) in self.upload_cbs.drain(..) {
                dev.free_command_buffers(pool, &[cb]);
            }
            // Dropping the caches routes their objects through the channel.
            self.dmabuf_textures.clear();
            self.targets.clear();
            while let Ok(item) = self.retire_rx.try_recv() {
                item.destroy(&dev, pool);
            }
            for (_, item) in self.retire_queue.drain(..) {
                item.destroy(&dev, pool);
            }
            for slot in self.slots.drain(..) {
                let mut descriptors = slot.descriptors;
                descriptors.destroy(&dev);
                dev.destroy_fence(slot.fence, None);
                dev.free_command_buffers(pool, &[slot.cb_acquire, slot.cb_render]);
            }
            self.chain_timer.destroy(&dev);
            self.gpu_timer.destroy(&dev);
            self.pipelines.destroy(&dev);
            self.samplers.destroy(&dev);
            if self.timeline != vk::Semaphore::null() {
                dev.destroy_semaphore(self.timeline, None);
            }
            if pool != vk::CommandPool::null() {
                dev.destroy_command_pool(pool, None);
            }
        }
        // Textures still alive elsewhere now destroy their objects directly (the device is
        // idle and no further submits can happen); replace the receiver so their sends fail.
        let (_tx, rx) = std::sync::mpsc::channel();
        let old_rx = std::mem::replace(&mut self.retire_rx, rx);
        while let Ok(item) = old_rx.try_recv() {
            // SAFETY: device idle.
            unsafe { item.destroy(&dev, pool) };
        }
        drop(old_rx);
    }
}

impl RendererSuper for VulkanRenderer {
    type Error = VulkanError;
    type TextureId = VulkanTexture;
    type Framebuffer<'buffer> = VulkanTarget<'buffer>;
    type Frame<'frame, 'buffer>
        = VulkanFrame<'frame, 'buffer>
    where
        'buffer: 'frame,
        Self: 'frame;
}

impl Renderer for VulkanRenderer {
    fn context_id(&self) -> ContextId<VulkanTexture> {
        self.context_id.clone()
    }

    fn downscale_filter(&mut self, filter: TextureFilter) -> Result<(), VulkanError> {
        self.min_filter = filter;
        Ok(())
    }

    fn upscale_filter(&mut self, filter: TextureFilter) -> Result<(), VulkanError> {
        self.mag_filter = filter;
        Ok(())
    }

    fn set_debug_flags(&mut self, flags: DebugFlags) {
        self.debug_flags = flags;
    }

    fn debug_flags(&self) -> DebugFlags {
        self.debug_flags
    }

    fn render<'frame, 'buffer>(
        &'frame mut self,
        framebuffer: &'frame mut VulkanTarget<'buffer>,
        output_size: Size<i32, Physical>,
        dst_transform: Transform,
    ) -> Result<VulkanFrame<'frame, 'buffer>, VulkanError>
    where
        'buffer: 'frame,
    {
        VulkanFrame::begin(self, framebuffer, output_size, dst_transform)
    }

    fn wait(&mut self, sync: &SyncPoint) -> Result<(), VulkanError> {
        self.wait_sync(sync)
    }

    fn cleanup_texture_cache(&mut self) -> Result<(), VulkanError> {
        // Uploads recorded for a frame that ended up not being rendered must not pile up.
        self.flush_uploads()?;
        self.housekeeping()
    }
}

impl Bind<Dmabuf> for VulkanRenderer {
    fn bind<'a>(&mut self, target: &'a mut Dmabuf) -> Result<VulkanTarget<'a>, VulkanError> {
        if let Some(image) = Self::cached(&mut self.targets, target) {
            return Ok(VulkanTarget::from_dmabuf(target, image));
        }
        let format = target.format();
        if !self.formats.supports_target(format) {
            return Err(VulkanError::UnsupportedModifier(format));
        }
        let entry = format::format_entry(format.code).ok_or(VulkanError::UnsupportedFormat(format.code))?;
        let planes = self.formats.planes(entry.vk, format.modifier);
        let imported = dmabuf::import_dmabuf(&self.device, target, entry, planes, format::TARGET_USAGE)?;
        let image = Arc::new(TargetImage {
            device: self.device.clone(),
            retire: self.retire_tx.clone(),
            image: imported.image,
            memory: imported.memory,
            view: imported.view,
            vk_format: entry.vk,
            fourcc: format.code,
            size: target.size(),
            first_use: AtomicBool::new(true),
        });
        tracing::debug!(
            size = ?target.size(),
            fourcc = ?format.code,
            modifier = ?format.modifier,
            "imported dma-buf as render target"
        );
        self.targets.insert(target.weak(), image.clone());
        Ok(VulkanTarget::from_dmabuf(target, image))
    }

    fn supported_formats(&self) -> Option<FormatSet> {
        Some(self.render_formats())
    }
}

impl ImportDma for VulkanRenderer {
    fn dmabuf_formats(&self) -> FormatSet {
        self.formats.dmabuf_formats.clone()
    }

    fn has_dmabuf_format(&self, format: Format) -> bool {
        self.formats.supports_texture(format)
    }

    fn import_dmabuf(
        &mut self,
        dmabuf: &Dmabuf,
        _damage: Option<&[Rectangle<i32, smithay::utils::Buffer>]>,
    ) -> Result<VulkanTexture, VulkanError> {
        if let Some(texture) = Self::cached(&mut self.dmabuf_textures, dmabuf) {
            return Ok(texture);
        }
        let format = dmabuf.format();
        if !self.formats.supports_texture(format) {
            return Err(VulkanError::UnsupportedModifier(format));
        }
        let entry = format::format_entry(format.code).ok_or(VulkanError::UnsupportedFormat(format.code))?;
        let planes = self.formats.planes(entry.vk, format.modifier);
        let importing = std::time::Instant::now();
        let imported = dmabuf::import_dmabuf(&self.device, dmabuf, entry, planes, format::TEXTURE_USAGE)?;
        self.times.import += importing.elapsed();
        let texture = VulkanTexture(Arc::new(TextureInner {
            device: self.device.clone(),
            retire: self.retire_tx.clone(),
            image: imported.image,
            memory: imported.memory,
            view: imported.view,
            vk_format: entry.vk,
            fourcc: format.code,
            has_alpha: entry.has_alpha,
            y_inverted: dmabuf.y_inverted(),
            size: dmabuf.size(),
            bpp: entry.bpp,
            kind: TextureKind::Dmabuf,
            initialized: AtomicBool::new(true),
            first_use: AtomicBool::new(true),
        }));
        tracing::debug!(
            size = ?dmabuf.size(),
            fourcc = ?format.code,
            modifier = ?format.modifier,
            y_inverted = dmabuf.y_inverted(),
            "imported dma-buf as texture"
        );
        self.dmabuf_textures.insert(dmabuf.weak(), texture.clone());
        Ok(texture)
    }
}

impl ImportDmaWl for VulkanRenderer {}

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_send_sync<T: Send + Sync>() {}
    fn assert_send<T: Send>() {}

    #[test]
    fn error_and_texture_are_thread_safe() {
        assert_send_sync::<VulkanError>();
        assert_send_sync::<VulkanTexture>();
        assert_send_sync::<VulkanFence>();
        assert_send::<VulkanRenderer>();
    }

    fn free_slot(values: &[u64], completed: u64, start: usize) -> Option<usize> {
        pick_free_slot(values.iter().copied(), completed, start)
    }

    #[test]
    fn pick_free_slot_goes_round_the_ring_when_idle() {
        // A fresh ring, then one whose frames have all completed: the slot after the last
        // frame's, so an idle GPU sees the round robin of the fixed ring.
        assert_eq!(free_slot(&[0, 0, 0], 0, 0), Some(0));
        for start in 0..3 {
            assert_eq!(free_slot(&[7, 8, 9], 9, start), Some(start));
        }
        assert_eq!(free_slot(&[10, 8, 9, 0, 0], 10, 3), Some(3));
    }

    #[test]
    fn pick_free_slot_skips_frames_in_flight() {
        // Slots 0 and 1 are still in flight; slot 2 finished.
        assert_eq!(free_slot(&[7, 8, 5], 6, 0), Some(2));
        // Going round the ring: the search wraps to the start.
        assert_eq!(free_slot(&[5, 8, 7], 6, 1), Some(0));
        assert_eq!(free_slot(&[5, 4, 7], 6, 2), Some(0));
        // A value equal to the completed one is done.
        assert_eq!(free_slot(&[7, 6], 6, 0), Some(1));
        // A slot added by growing the ring is free until its first frame.
        assert_eq!(free_slot(&[7, 8, 9, 0], 6, 1), Some(3));
    }

    #[test]
    fn pick_free_slot_finds_nothing_with_every_slot_in_flight() {
        assert_eq!(free_slot(&[7, 8, 9], 6, 0), None);
        assert_eq!(free_slot(&[7, 8, 9], 6, 2), None);
        assert_eq!(free_slot(&[], 6, 0), None);
    }

    #[test]
    fn oldest_slot_is_the_lowest_timeline_value() {
        assert_eq!(oldest_slot([9, 7, 8].into_iter()), 1);
        assert_eq!(oldest_slot([20, 21, 22, 23, 16, 17, 18, 19].into_iter()), 4);
        assert_eq!(oldest_slot(std::iter::empty()), 0);
    }
}
