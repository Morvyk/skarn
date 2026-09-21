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
    /// The fence of a one-shot submit (an asynchronous readback). Exporting it as a
    /// `sync_file` resets it, but it may only be destroyed once that submit has completed.
    Fence(vk::Fence),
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
            Retire::Fence(fence) => device.destroy_fence(fence, None),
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
    /// Created by `Offscreen<VulkanTexture>` and rendered into through `Bind<VulkanTexture>`:
    /// device-local, optimal tiling, owned by our queue. Layout `UNDEFINED` until a frame has
    /// rendered into it, `SHADER_READ_ONLY_OPTIMAL` between uses (`COLOR_ATTACHMENT_OPTIMAL`
    /// only while a frame records into it).
    Offscreen,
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
    /// `UNDEFINED`) has been recorded. Offscreen textures: whether a frame rendering into them
    /// has been submitted, i.e. whether they hold content and rest in
    /// `SHADER_READ_ONLY_OPTIMAL`.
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

/// A sampled Vulkan image (client dma-buf import, uploaded memory or offscreen render
/// target).
///
/// Cloning is cheap (reference counted); the GPU objects are released after the last clone
/// is dropped and the GPU has finished using them. Clones share the image, so rendering into
/// an offscreen texture through one clone changes what every clone samples.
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
            TextureKind::Uploaded | TextureKind::Offscreen => vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
        }
    }

    /// Marks the uploaded or offscreen texture as initialised, returning the previous state.
    pub(super) fn mark_initialized(&self) -> bool {
        self.0.initialized.swap(true, Ordering::AcqRel)
    }

    /// Whether the texture's upload has been recorded, or a frame rendering into it
    /// submitted, at least once.
    pub(super) fn is_initialized(&self) -> bool {
        self.0.initialized.load(Ordering::Acquire)
    }

    /// Whether both handles refer to the same image.
    pub(super) fn same_image(&self, other: &VulkanTexture) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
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

/// What a [`VulkanTarget`] renders into.
pub(super) enum TargetBacking<'buffer> {
    /// A dma-buf imported as a colour attachment (`Bind<Dmabuf>`): owned by the foreign queue
    /// family between frames, like a client dma-buf.
    Dmabuf {
        /// The bind-time borrow of the dma-buf.
        dmabuf: &'buffer Dmabuf,
        /// The cached import.
        image: Arc<TargetImage>,
    },
    /// An offscreen texture (`Bind<VulkanTexture>`): owned by our queue throughout.
    Texture(&'buffer VulkanTexture),
}

/// A render target: a dma-buf imported as a colour attachment, or an offscreen texture.
///
/// Holds the bind-time borrow of the dma-buf plus a handle to the cached import, or the borrow
/// of the texture; dropping it frees nothing (the cache entry lives until the dma-buf is gone,
/// the texture until its last handle is dropped).
pub struct VulkanTarget<'buffer> {
    pub(super) backing: TargetBacking<'buffer>,
}

impl fmt::Debug for VulkanTarget<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.backing {
            TargetBacking::Dmabuf { dmabuf, image } => f
                .debug_struct("VulkanTarget")
                .field("dmabuf", dmabuf)
                .field("image", image)
                .finish(),
            TargetBacking::Texture(texture) => f.debug_struct("VulkanTarget").field("texture", texture).finish(),
        }
    }
}

impl<'buffer> VulkanTarget<'buffer> {
    /// A target rendering into a dma-buf through its cached import.
    pub(super) fn from_dmabuf(dmabuf: &'buffer Dmabuf, image: Arc<TargetImage>) -> Self {
        VulkanTarget {
            backing: TargetBacking::Dmabuf { dmabuf, image },
        }
    }

    /// A target rendering into an offscreen texture.
    pub(super) fn from_texture(texture: &'buffer VulkanTexture) -> Self {
        VulkanTarget {
            backing: TargetBacking::Texture(texture),
        }
    }
}

impl VulkanTarget<'_> {
    /// The dma-buf this target renders into (`None` for an offscreen texture).
    pub fn dmabuf(&self) -> Option<&Dmabuf> {
        match &self.backing {
            TargetBacking::Dmabuf { dmabuf, .. } => Some(dmabuf),
            TargetBacking::Texture(_) => None,
        }
    }

    /// The offscreen texture this target renders into (`None` for a dma-buf).
    pub(super) fn texture(&self) -> Option<&VulkanTexture> {
        match &self.backing {
            TargetBacking::Dmabuf { .. } => None,
            TargetBacking::Texture(texture) => Some(texture),
        }
    }

    /// The colour attachment view of the image (identity swizzle for both backings).
    pub(super) fn view(&self) -> vk::ImageView {
        match &self.backing {
            TargetBacking::Dmabuf { image, .. } => image.view,
            TargetBacking::Texture(texture) => texture.0.view,
        }
    }

    /// The image's Vulkan format (selects the pipelines).
    pub(super) fn vk_format(&self) -> vk::Format {
        match &self.backing {
            TargetBacking::Dmabuf { image, .. } => image.vk_format,
            TargetBacking::Texture(texture) => texture.0.vk_format,
        }
    }

    /// The size of the image as a render area.
    pub(super) fn extent(&self) -> vk::Extent2D {
        vk::Extent2D {
            width: self.width(),
            height: self.height(),
        }
    }
}

impl Texture for VulkanTarget<'_> {
    fn width(&self) -> u32 {
        self.size().w as u32
    }
    fn height(&self) -> u32 {
        self.size().h as u32
    }
    fn size(&self) -> Size<i32, BufferCoord> {
        match &self.backing {
            TargetBacking::Dmabuf { dmabuf, .. } => dmabuf.size(),
            TargetBacking::Texture(texture) => texture.0.size,
        }
    }
    fn format(&self) -> Option<Fourcc> {
        match &self.backing {
            TargetBacking::Dmabuf { dmabuf, .. } => Some(dmabuf.format().code),
            TargetBacking::Texture(texture) => Some(texture.0.fourcc),
        }
    }
}
