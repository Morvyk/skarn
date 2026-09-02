//! Texture and render-target handles plus the deferred-destruction channel.
//!
//! GPU objects are never destroyed synchronously: dropping the last handle sends the raw
//! Vulkan objects to the renderer, which destroys them once the timeline semaphore proves the
//! GPU has finished with every submission that could have used them.

use std::fmt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;
use std::sync::Arc;

use ash::vk;
use smithay::backend::allocator::{dmabuf::Dmabuf, Buffer as _, Fourcc};
use smithay::backend::renderer::Texture;
use smithay::utils::{Buffer as BufferCoord, Size};

use super::device::Device;

/// A GPU object whose destruction is deferred until the GPU is idle for it.
#[derive(Debug)]
pub enum Retire {
    /// An image with its memory and view.
    Image {
        /// The image.
        image: vk::Image,
        /// Its memory.
        memory: vk::DeviceMemory,
        /// Its view.
        view: vk::ImageView,
    },
    /// A buffer with its memory.
    Buffer {
        /// The buffer.
        buffer: vk::Buffer,
        /// Its memory.
        memory: vk::DeviceMemory,
    },
    /// A binary semaphore (imported sync fd).
    Semaphore(vk::Semaphore),
    /// A one-shot command buffer from the renderer's pool.
    CommandBuffer(vk::CommandBuffer),
}

impl Retire {
    /// Destroys the object. The caller guarantees the GPU no longer uses it.
    pub unsafe fn destroy(self, device: &ash::Device, pool: vk::CommandPool) {
        match self {
            Retire::Image { image, memory, view } => {
                device.destroy_image_view(view, None);
                device.destroy_image(image, None);
                device.free_memory(memory, None);
            }
            Retire::Buffer { buffer, memory } => {
                device.destroy_buffer(buffer, None);
                device.free_memory(memory, None);
            }
            Retire::Semaphore(semaphore) => device.destroy_semaphore(semaphore, None),
            Retire::CommandBuffer(cb) => device.free_command_buffers(pool, &[cb]),
        }
    }
}

/// Sends retired objects to the renderer, or destroys them directly if the renderer is gone
/// (after `VulkanRenderer::drop` the device is idle, so that is safe).
pub(super) fn retire(device: &Device, sender: &Sender<Retire>, item: Retire) {
    if let Err(std::sync::mpsc::SendError(item)) = sender.send(item) {
        match item {
            // Command buffers belong to the renderer's pool, which is gone with the renderer.
            Retire::CommandBuffer(_) => {}
            // SAFETY: the renderer (the receiver) waited for device idle before dropping.
            item => unsafe { item.destroy(&device.device, vk::CommandPool::null()) },
        }
    }
}

/// How a texture's memory was obtained.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TextureKind {
    /// Imported dma-buf: owned by `QUEUE_FAMILY_FOREIGN_EXT` between frames, layout `GENERAL`.
    Dmabuf,
    /// Uploaded from memory: owned by our queue, layout `SHADER_READ_ONLY_OPTIMAL` once
    /// initialised.
    Uploaded,
}

/// Shared state of a [`VulkanTexture`].
pub struct TextureInner {
    pub(super) device: Arc<Device>,
    pub(super) retire: Sender<Retire>,
    pub(super) image: vk::Image,
    pub(super) memory: vk::DeviceMemory,
    pub(super) view: vk::ImageView,
    pub(super) vk_format: vk::Format,
    pub(super) fourcc: Fourcc,
    pub(super) has_alpha: bool,
    pub(super) y_inverted: bool,
    pub(super) size: Size<i32, BufferCoord>,
    pub(super) bpp: usize,
    pub(super) kind: TextureKind,
    /// Uploaded textures: whether the first upload (and thus the layout transition out of
    /// `UNDEFINED`) has been recorded.
    pub(super) initialized: AtomicBool,
    /// Dma-buf textures: `true` until the first acquire barrier, which transitions out of the
    /// initial `UNDEFINED` layout (content-preserving for a foreign-queue acquire); later
    /// acquires start from `GENERAL`.
    pub(super) first_use: AtomicBool,
}

impl fmt::Debug for TextureInner {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TextureInner")
            .field("image", &self.image)
            .field("format", &self.fourcc)
            .field("size", &self.size)
            .field("kind", &self.kind)
            .field("y_inverted", &self.y_inverted)
            .finish()
    }
}

impl Drop for TextureInner {
    fn drop(&mut self) {
        retire(
            &self.device,
            &self.retire,
            Retire::Image {
                image: self.image,
                memory: self.memory,
                view: self.view,
            },
        );
    }
}

/// A sampled Vulkan image (client dma-buf import or uploaded memory).
///
/// Cloning is cheap (reference counted); the GPU objects are released after the last clone
/// is dropped and the GPU has finished using them.
#[derive(Clone)]
pub struct VulkanTexture(pub(super) Arc<TextureInner>);

impl fmt::Debug for VulkanTexture {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("VulkanTexture").field(&self.0).finish()
    }
}

impl VulkanTexture {
    /// The image layout the texture is in while our queue samples it.
    pub(super) fn sample_layout(&self) -> vk::ImageLayout {
        match self.0.kind {
            TextureKind::Dmabuf => vk::ImageLayout::GENERAL,
            TextureKind::Uploaded => vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
        }
    }

    /// Marks the uploaded texture as initialised, returning the previous state.
    pub(super) fn mark_initialized(&self) -> bool {
        self.0.initialized.swap(true, Ordering::AcqRel)
    }

    /// Whether the texture's upload has been recorded at least once.
    pub(super) fn is_initialized(&self) -> bool {
        self.0.initialized.load(Ordering::Acquire)
    }
}

impl Texture for VulkanTexture {
    fn width(&self) -> u32 {
        self.0.size.w as u32
    }
    fn height(&self) -> u32 {
        self.0.size.h as u32
    }
    fn size(&self) -> Size<i32, BufferCoord> {
        self.0.size
    }
    fn format(&self) -> Option<Fourcc> {
        Some(self.0.fourcc)
    }
}

/// A dma-buf imported as a colour attachment, cached by the renderer per dma-buf.
pub struct TargetImage {
    pub(super) device: Arc<Device>,
    pub(super) retire: Sender<Retire>,
    pub(super) image: vk::Image,
    pub(super) memory: vk::DeviceMemory,
    pub(super) view: vk::ImageView,
    pub(super) vk_format: vk::Format,
    pub(super) fourcc: Fourcc,
    pub(super) size: Size<i32, BufferCoord>,
    /// `true` until the first acquire barrier, which transitions out of the image's initial
    /// `UNDEFINED` layout (DrmCompositor redraws a never-rendered buffer fully: age 0); later
    /// acquires start from the `GENERAL` layout the release barrier leaves behind, so the
    /// content survives between frames.
    pub(super) first_use: AtomicBool,
}

impl fmt::Debug for TargetImage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TargetImage")
            .field("image", &self.image)
            .field("format", &self.fourcc)
            .field("size", &self.size)
            .finish()
    }
}

impl Drop for TargetImage {
    fn drop(&mut self) {
        retire(
            &self.device,
            &self.retire,
            Retire::Image {
                image: self.image,
                memory: self.memory,
                view: self.view,
            },
        );
    }
}

/// A render target: a dma-buf imported as a colour attachment.
///
/// Holds the bind-time borrow of the dma-buf plus a handle to the cached import; dropping it
/// frees nothing (the cache entry lives until the dma-buf is gone).
pub struct VulkanTarget<'buffer> {
    pub(super) dmabuf: &'buffer Dmabuf,
    pub(super) image: Arc<TargetImage>,
}

impl fmt::Debug for VulkanTarget<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("VulkanTarget")
            .field("dmabuf", &self.dmabuf)
            .field("image", &self.image)
            .finish()
    }
}

impl VulkanTarget<'_> {
    /// The dma-buf this target renders into.
    pub fn dmabuf(&self) -> &Dmabuf {
        self.dmabuf
    }
}

impl Texture for VulkanTarget<'_> {
    fn width(&self) -> u32 {
        self.dmabuf.width()
    }
    fn height(&self) -> u32 {
        self.dmabuf.height()
    }
    fn size(&self) -> Size<i32, BufferCoord> {
        self.dmabuf.size()
    }
    fn format(&self) -> Option<Fourcc> {
        Some(self.dmabuf.format().code)
    }
}
