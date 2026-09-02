//! Skarn's Vulkan renderer.
//!
//! This module implements Smithay 0.7's renderer trait family on top of ash 0.38 so that
//! `DrmCompositor` can drive it for KMS output while every buffer stays a dma-buf:
//!
//! * [`VulkanRenderer`] owns the Vulkan device, queue, pipelines and caches.
//! * [`VulkanTexture`] is a sampled image (an imported client dma-buf or an uploaded shm buffer).
//! * [`VulkanTarget`] is a render target bound from a dma-buf (`Bind<Dmabuf>`), i.e. a
//!   GBM-allocated scanout buffer imported as a colour attachment.
//! * [`VulkanFrame`] records one frame into a command buffer with dynamic rendering.
//! * [`VulkanFence`] wraps an exported `sync_file` so `DrmCompositor` can pass the render
//!   fence to the atomic commit as `IN_FENCE_FD` without any CPU wait.
//!
//! See `docs/ARCHITECTURE.md` for the design; the trait shapes below are the 0.7 contract.
//!
//! NOTE: this file is currently a compile-only stub; every method body is `todo!()` and is
//! being replaced by the real implementation.

#![allow(unused_variables, dead_code)]

pub mod selftest;

use std::fmt;

use smithay::backend::allocator::{
    dmabuf::Dmabuf,
    format::FormatSet,
    Buffer as _, Format,
    Fourcc,
};
use smithay::backend::drm::DrmNode;
use smithay::backend::renderer::{
    sync::{Fence, Interrupted, SyncPoint},
    Bind, Color32F, ContextId, DebugFlags, ExportMem, Frame, ImportDma, ImportDmaWl, ImportMem,
    ImportMemWl, Renderer, RendererSuper, Texture, TextureFilter, TextureMapping,
};
use smithay::reexports::wayland_server::protocol::{wl_buffer, wl_shm};
use smithay::utils::{Buffer as BufferCoord, Physical, Rectangle, Size, Transform};
use smithay::wayland::compositor::SurfaceData;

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
    #[error("unsupported format/modifier {0:?}")]
    UnsupportedModifier(Format),
    #[error("multi-plane dma-bufs are not supported yet ({0} planes)")]
    MultiPlane(usize),
    #[error("no suitable memory type")]
    NoMemoryType,
    #[error("dma-buf import failed: {0}")]
    DmabufImport(String),
    #[error("shm buffer access failed: {0}")]
    BufferAccess(#[from] smithay::wayland::shm::BufferAccessError),
    #[error("unexpected buffer type")]
    UnexpectedBufferType,
    #[error("sync wait interrupted")]
    SyncInterrupted,
    #[error("texture mapping failed: {0}")]
    Mapping(String),
    #[error("{0}")]
    Other(String),
}

/// A sampled Vulkan image (client dma-buf import or uploaded memory).
#[derive(Clone)]
pub struct VulkanTexture(std::sync::Arc<()>);

impl fmt::Debug for VulkanTexture {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("VulkanTexture").finish_non_exhaustive()
    }
}

impl Texture for VulkanTexture {
    fn width(&self) -> u32 {
        todo!()
    }
    fn height(&self) -> u32 {
        todo!()
    }
    fn format(&self) -> Option<Fourcc> {
        todo!()
    }
}

/// A render target: a dma-buf imported as a colour attachment.
pub struct VulkanTarget<'buffer> {
    dmabuf: &'buffer Dmabuf,
}

impl fmt::Debug for VulkanTarget<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("VulkanTarget").finish_non_exhaustive()
    }
}

impl Texture for VulkanTarget<'_> {
    fn width(&self) -> u32 {
        self.dmabuf.width()
    }
    fn height(&self) -> u32 {
        self.dmabuf.height()
    }
    fn format(&self) -> Option<Fourcc> {
        Some(self.dmabuf.format().code)
    }
}

/// A host-visible copy of a texture or framebuffer region (`ExportMem`).
#[derive(Debug)]
pub struct VulkanTextureMapping {
    size: Size<i32, BufferCoord>,
    format: Fourcc,
}

impl Texture for VulkanTextureMapping {
    fn width(&self) -> u32 {
        self.size.w as u32
    }
    fn height(&self) -> u32 {
        self.size.h as u32
    }
    fn format(&self) -> Option<Fourcc> {
        Some(self.format)
    }
}

impl TextureMapping for VulkanTextureMapping {
    fn flipped(&self) -> bool {
        false
    }
}

/// A render-completion fence backed by an exported `sync_file` fd.
#[derive(Debug)]
pub struct VulkanFence {
    fd: std::os::fd::OwnedFd,
}

impl Fence for VulkanFence {
    fn is_signaled(&self) -> bool {
        todo!()
    }
    fn wait(&self) -> Result<(), Interrupted> {
        todo!()
    }
    fn is_exportable(&self) -> bool {
        true
    }
    fn export(&self) -> Option<std::os::fd::OwnedFd> {
        self.fd.try_clone().ok()
    }
}

/// The renderer: one per GPU.
pub struct VulkanRenderer {
    context_id: ContextId<VulkanTexture>,
    debug_flags: DebugFlags,
}

impl fmt::Debug for VulkanRenderer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("VulkanRenderer").finish_non_exhaustive()
    }
}

impl VulkanRenderer {
    /// Creates a renderer on the physical device whose DRM primary or render node matches `node`.
    pub fn new(node: &DrmNode) -> Result<Self, VulkanError> {
        todo!()
    }

    /// Creates a renderer on the first suitable physical device (used by the self test).
    pub fn new_for_any_device() -> Result<Self, VulkanError> {
        todo!()
    }

    /// The DRM render node of the underlying physical device, if it exposes one.
    pub fn render_node(&self) -> Option<DrmNode> {
        todo!()
    }

    /// Formats (fourcc + modifier) this renderer can render into (`COLOR_ATTACHMENT`).
    pub fn render_formats(&self) -> FormatSet {
        todo!()
    }
}

/// One frame being recorded into a command buffer.
pub struct VulkanFrame<'frame, 'buffer> {
    renderer: &'frame mut VulkanRenderer,
    target: &'frame mut VulkanTarget<'buffer>,
    output_size: Size<i32, Physical>,
    transform: Transform,
}

impl fmt::Debug for VulkanFrame<'_, '_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("VulkanFrame").finish_non_exhaustive()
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
        todo!()
    }
    fn upscale_filter(&mut self, filter: TextureFilter) -> Result<(), VulkanError> {
        todo!()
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
        todo!()
    }
    fn wait(&mut self, sync: &SyncPoint) -> Result<(), VulkanError> {
        todo!()
    }
    fn cleanup_texture_cache(&mut self) -> Result<(), VulkanError> {
        todo!()
    }
}

impl Frame for VulkanFrame<'_, '_> {
    type Error = VulkanError;
    type TextureId = VulkanTexture;

    fn context_id(&self) -> ContextId<VulkanTexture> {
        self.renderer.context_id.clone()
    }
    fn clear(&mut self, color: Color32F, at: &[Rectangle<i32, Physical>]) -> Result<(), VulkanError> {
        todo!()
    }
    fn draw_solid(
        &mut self,
        dst: Rectangle<i32, Physical>,
        damage: &[Rectangle<i32, Physical>],
        color: Color32F,
    ) -> Result<(), VulkanError> {
        todo!()
    }
    fn render_texture_from_to(
        &mut self,
        texture: &VulkanTexture,
        src: Rectangle<f64, BufferCoord>,
        dst: Rectangle<i32, Physical>,
        damage: &[Rectangle<i32, Physical>],
        opaque_regions: &[Rectangle<i32, Physical>],
        src_transform: Transform,
        alpha: f32,
    ) -> Result<(), VulkanError> {
        todo!()
    }
    fn transformation(&self) -> Transform {
        self.transform
    }
    fn wait(&mut self, sync: &SyncPoint) -> Result<(), VulkanError> {
        todo!()
    }
    fn finish(self) -> Result<SyncPoint, VulkanError> {
        todo!()
    }
}

impl Bind<Dmabuf> for VulkanRenderer {
    fn bind<'a>(&mut self, target: &'a mut Dmabuf) -> Result<VulkanTarget<'a>, VulkanError> {
        todo!()
    }
    fn supported_formats(&self) -> Option<FormatSet> {
        Some(self.render_formats())
    }
}

impl ImportMem for VulkanRenderer {
    fn import_memory(
        &mut self,
        data: &[u8],
        format: Fourcc,
        size: Size<i32, BufferCoord>,
        flipped: bool,
    ) -> Result<VulkanTexture, VulkanError> {
        todo!()
    }
    fn update_memory(
        &mut self,
        texture: &VulkanTexture,
        data: &[u8],
        region: Rectangle<i32, BufferCoord>,
    ) -> Result<(), VulkanError> {
        todo!()
    }
    fn mem_formats(&self) -> Box<dyn Iterator<Item = Fourcc>> {
        todo!()
    }
}

impl ImportMemWl for VulkanRenderer {
    fn import_shm_buffer(
        &mut self,
        buffer: &wl_buffer::WlBuffer,
        surface: Option<&SurfaceData>,
        damage: &[Rectangle<i32, BufferCoord>],
    ) -> Result<VulkanTexture, VulkanError> {
        todo!()
    }
    fn shm_formats(&self) -> Box<dyn Iterator<Item = wl_shm::Format>> {
        todo!()
    }
}

impl ImportDma for VulkanRenderer {
    fn dmabuf_formats(&self) -> FormatSet {
        todo!()
    }
    fn has_dmabuf_format(&self, format: Format) -> bool {
        self.dmabuf_formats().contains(&format)
    }
    fn import_dmabuf(
        &mut self,
        dmabuf: &Dmabuf,
        damage: Option<&[Rectangle<i32, BufferCoord>]>,
    ) -> Result<VulkanTexture, VulkanError> {
        todo!()
    }
}

impl ImportDmaWl for VulkanRenderer {}

impl ExportMem for VulkanRenderer {
    type TextureMapping = VulkanTextureMapping;

    fn copy_framebuffer(
        &mut self,
        target: &VulkanTarget<'_>,
        region: Rectangle<i32, BufferCoord>,
        format: Fourcc,
    ) -> Result<VulkanTextureMapping, VulkanError> {
        todo!()
    }
    fn copy_texture(
        &mut self,
        texture: &VulkanTexture,
        region: Rectangle<i32, BufferCoord>,
        format: Fourcc,
    ) -> Result<VulkanTextureMapping, VulkanError> {
        todo!()
    }
    fn can_read_texture(&mut self, texture: &VulkanTexture) -> Result<bool, VulkanError> {
        Ok(true)
    }
    fn map_texture<'a>(&mut self, texture_mapping: &'a VulkanTextureMapping) -> Result<&'a [u8], VulkanError> {
        todo!()
    }
}
