//! Offscreen textures (`Offscreen<VulkanTexture>` + `Bind<VulkanTexture>`): device-local,
//! optimal-tiling images the renderer draws into and samples from, for content that never
//! leaves the GPU (capture staging images, output mirrors, thumbnails).
//!
//! Unlike a dma-buf an offscreen image belongs to our queue for its whole life: no
//! queue-family transfers, no `GENERAL` layout, no import. It starts in `UNDEFINED` and rests
//! in `SHADER_READ_ONLY_OPTIMAL` once a frame has rendered into it. A frame moves it to
//! `COLOR_ATTACHMENT_OPTIMAL` and back (`frame.rs`), a readback to `TRANSFER_SRC_OPTIMAL` and
//! back (`export.rs`); every use is a submit on the one queue, so these barriers alone order
//! a render into the image before whatever samples or copies it next, without any CPU wait.

use std::sync::atomic::AtomicBool;
use std::sync::Arc;

use ash::vk;
use smithay::backend::allocator::Fourcc;
use smithay::backend::renderer::{Bind, Offscreen};
use smithay::utils::{Buffer as BufferCoord, Size};

use super::device::Device;
use super::dmabuf::ImportedImage;
use super::format::{self, FormatEntry, OFFSCREEN_USAGE};
use super::frame::COLOR_RANGE;
use super::texture::{TextureInner, TextureKind, VulkanTarget, VulkanTexture};
use super::{VulkanError, VulkanRenderer};

/// Creates an optimal-tiling image usable as colour attachment, sampled image and transfer
/// source/destination, bound to a dedicated device-local allocation, plus its view.
///
/// The view keeps the identity swizzle (a colour attachment view must), which is why only
/// fourccs with alpha can back an offscreen texture. The image starts in `UNDEFINED`.
pub fn create_offscreen_image(
    device: &Device,
    entry: FormatEntry,
    size: Size<i32, BufferCoord>,
) -> Result<ImportedImage, VulkanError> {
    let info = vk::ImageCreateInfo::default()
        .image_type(vk::ImageType::TYPE_2D)
        .format(entry.vk)
        .extent(vk::Extent3D {
            width: size.w as u32,
            height: size.h as u32,
            depth: 1,
        })
        .mip_levels(1)
        .array_layers(1)
        .samples(vk::SampleCountFlags::TYPE_1)
        .tiling(vk::ImageTiling::OPTIMAL)
        .usage(OFFSCREEN_USAGE)
        .sharing_mode(vk::SharingMode::EXCLUSIVE)
        .initial_layout(vk::ImageLayout::UNDEFINED);
    let dev = &device.device;
    // SAFETY: valid create info; every object is destroyed on the error paths.
    unsafe {
        let image = dev.create_image(&info, None)?;
        device.note_created();
        let reqs = dev.get_image_memory_requirements(image);
        let Some(memory_type) = device
            .find_memory_type(reqs.memory_type_bits, vk::MemoryPropertyFlags::DEVICE_LOCAL)
            .or_else(|| device.find_memory_type(reqs.memory_type_bits, vk::MemoryPropertyFlags::empty()))
        else {
            dev.destroy_image(image, None);
            return Err(VulkanError::NoMemoryType);
        };
        // A dedicated allocation per image: these are whole render targets, which drivers
        // place best on their own (compression, alignment), and the image's memory is freed
        // with it anyway.
        let mut dedicated = vk::MemoryDedicatedAllocateInfo::default().image(image);
        let alloc = vk::MemoryAllocateInfo::default()
            .allocation_size(reqs.size)
            .memory_type_index(memory_type)
            .push_next(&mut dedicated);
        let memory = match dev.allocate_memory(&alloc, None) {
            Ok(memory) => memory,
            Err(err) => {
                dev.destroy_image(image, None);
                return Err(err.into());
            }
        };
        if let Err(err) = dev.bind_image_memory(image, memory, 0) {
            dev.destroy_image(image, None);
            dev.free_memory(memory, None);
            return Err(err.into());
        }
        let view_info = vk::ImageViewCreateInfo::default()
            .image(image)
            .view_type(vk::ImageViewType::TYPE_2D)
            .format(entry.vk)
            .components(vk::ComponentMapping::default())
            .subresource_range(COLOR_RANGE);
        let view = match dev.create_image_view(&view_info, None) {
            Ok(view) => view,
            Err(err) => {
                dev.destroy_image(image, None);
                dev.free_memory(memory, None);
                return Err(err.into());
            }
        };
        Ok(ImportedImage { image, memory, view })
    }
}

impl VulkanRenderer {
    /// Fourccs [`Offscreen::create_buffer`] accepts (all with alpha).
    pub fn offscreen_formats(&self) -> &[Fourcc] {
        &self.formats.offscreen_formats
    }
}

impl Offscreen<VulkanTexture> for VulkanRenderer {
    /// Creates an offscreen texture without content: it samples as nothing (draws of it are
    /// skipped) and cannot be read back until a frame has rendered into it. It is top-down
    /// like every target, so it samples upright with `Transform::Normal`.
    ///
    /// Frames into it are encoded like frames into any target, per
    /// [`VulkanRenderer::set_output_color`]; drawing it untagged later treats it as sRGB SDR,
    /// so content rendered with another output colour state must be tagged when sampled.
    fn create_buffer(&mut self, format: Fourcc, size: Size<i32, BufferCoord>) -> Result<VulkanTexture, VulkanError> {
        if !self.formats.offscreen_formats.contains(&format) {
            return Err(VulkanError::UnsupportedFormat(format));
        }
        let entry = format::format_entry(format).ok_or(VulkanError::UnsupportedFormat(format))?;
        let limits = &self.device.limits;
        let max_w = limits.max_image_dimension2_d.min(limits.max_framebuffer_width);
        let max_h = limits.max_image_dimension2_d.min(limits.max_framebuffer_height);
        if size.w <= 0 || size.h <= 0 || size.w as u32 > max_w || size.h as u32 > max_h {
            return Err(VulkanError::Other(format!(
                "invalid offscreen texture size {size:?} (device limit {max_w}x{max_h})"
            )));
        }
        let image = create_offscreen_image(&self.device, entry, size)?;
        tracing::trace!(?size, fourcc = ?format, "created offscreen texture");
        Ok(VulkanTexture(Arc::new(TextureInner {
            device: self.device.clone(),
            retire: self.retire_tx.clone(),
            image: image.image,
            memory: image.memory,
            view: image.view,
            vk_format: entry.vk,
            fourcc: entry.fourcc,
            has_alpha: entry.has_alpha,
            y_inverted: false,
            size,
            bpp: entry.bpp,
            kind: TextureKind::Offscreen,
            initialized: AtomicBool::new(false),
            first_use: AtomicBool::new(false),
        })))
    }
}

impl Bind<VulkanTexture> for VulkanRenderer {
    /// Binds an offscreen texture (from [`Offscreen::create_buffer`]) as a render target.
    /// Imported and uploaded textures cannot be rendered into.
    fn bind<'a>(&mut self, target: &'a mut VulkanTexture) -> Result<VulkanTarget<'a>, VulkanError> {
        if target.0.kind != TextureKind::Offscreen {
            return Err(VulkanError::Other(format!(
                "only offscreen textures can be rendered into, not {:?} ones",
                target.0.kind
            )));
        }
        if !Arc::ptr_eq(&target.0.device, &self.device) {
            return Err(VulkanError::Other("texture belongs to a different Vulkan device".into()));
        }
        Ok(VulkanTarget::from_texture(target))
    }
}
