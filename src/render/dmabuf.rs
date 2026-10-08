//! dma-buf import into `VkImage`s (the recipe proven by the `gbmprobe` experiment).
//!
//! Steps: create the image with `DRM_FORMAT_MODIFIER_EXT` tiling and the explicit per-plane
//! layout from the dma-buf, dup the plane fd, query its memory types, import it with a
//! dedicated allocation, bind, create the view. Multi-plane (YUV) buffers are rejected for now.

use std::os::fd::{AsRawFd, FromRawFd, IntoRawFd, OwnedFd};

use ash::vk;
use smithay::backend::allocator::{dmabuf::Dmabuf, Buffer as _, Modifier};

use super::device::Device;
use super::format::{component_mapping, effective_modifier, FormatEntry};
use super::VulkanError;

/// The Vulkan objects created for an imported dma-buf.
#[derive(Debug, Clone, Copy)]
pub struct ImportedImage {
    /// The image bound to the imported memory.
    pub image: vk::Image,
    /// The imported memory (dedicated allocation).
    pub memory: vk::DeviceMemory,
    /// A 2D colour view of the image.
    pub view: vk::ImageView,
}

/// Imports `dmabuf` as a 2D image with the given usage.
pub fn import_dmabuf(
    device: &Device,
    dmabuf: &Dmabuf,
    entry: FormatEntry,
    expected_planes: Option<u32>,
    usage: vk::ImageUsageFlags,
) -> Result<ImportedImage, VulkanError> {
    let planes = dmabuf.num_planes();
    if planes != 1 {
        return Err(VulkanError::MultiPlane(planes));
    }
    if let Some(expected) = expected_planes {
        if expected != 1 {
            return Err(VulkanError::MultiPlane(expected as usize));
        }
    }
    let modifier: u64 = effective_modifier(dmabuf.format().modifier).into();

    // Client-controlled dimensions reach us even when smithay already posted a protocol error
    // for them; never hand vkCreateImage an extent it is not required to reject.
    let size = dmabuf.size();
    let max_dim = device.limits.max_image_dimension2_d;
    if size.w <= 0 || size.h <= 0 || size.w as u64 > u64::from(max_dim) || size.h as u64 > u64::from(max_dim) {
        return Err(VulkanError::DmabufImport(format!(
            "invalid dma-buf size {}x{} (device limit {max_dim})",
            size.w, size.h
        )));
    }
    if effective_modifier(dmabuf.format().modifier) == Modifier::Linear {
        // Linear layouts can be checked for free; block-linear ones are validated by the driver
        // (VK_ERROR_INVALID_DRM_FORMAT_MODIFIER_PLANE_LAYOUT_EXT).
        let stride = u64::from(dmabuf.strides().next().unwrap_or(0));
        let offset = u64::from(dmabuf.offsets().next().unwrap_or(0));
        let row = size.w as u64 * entry.bpp as u64;
        let end = stride
            .checked_mul(size.h as u64 - 1)
            .and_then(|v| v.checked_add(offset))
            .and_then(|v| v.checked_add(row));
        if stride < row || end.is_none() {
            return Err(VulkanError::DmabufImport(format!(
                "invalid linear layout: stride {stride} offset {offset} for {}x{} ({} bytes per pixel)",
                size.w, size.h, entry.bpp
            )));
        }
    }

    let layouts: Vec<vk::SubresourceLayout> = dmabuf
        .offsets()
        .zip(dmabuf.strides())
        .map(|(offset, stride)| vk::SubresourceLayout {
            offset: u64::from(offset),
            size: 0,
            row_pitch: u64::from(stride),
            array_pitch: 0,
            depth_pitch: 0,
        })
        .collect();
    let mut modifier_info = vk::ImageDrmFormatModifierExplicitCreateInfoEXT::default()
        .drm_format_modifier(modifier)
        .plane_layouts(&layouts);
    let mut external_info =
        vk::ExternalMemoryImageCreateInfo::default().handle_types(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT);
    let image_info = vk::ImageCreateInfo::default()
        .image_type(vk::ImageType::TYPE_2D)
        .format(entry.vk)
        .extent(vk::Extent3D {
            width: dmabuf.width(),
            height: dmabuf.height(),
            depth: 1,
        })
        .mip_levels(1)
        .array_layers(1)
        .samples(vk::SampleCountFlags::TYPE_1)
        .tiling(vk::ImageTiling::DRM_FORMAT_MODIFIER_EXT)
        .usage(usage)
        .sharing_mode(vk::SharingMode::EXCLUSIVE)
        // Images created with external memory info must start in `UNDEFINED`
        // (VUID-VkImageCreateInfo-pNext-01443). The first acquire barrier transitions out of
        // `UNDEFINED` with the foreign queue family as source, which drivers treat as "written
        // externally, keep the content"; every later acquire starts from `GENERAL`.
        .initial_layout(vk::ImageLayout::UNDEFINED)
        .push_next(&mut modifier_info)
        .push_next(&mut external_info);

    let dev = &device.device;
    // SAFETY: valid create info; on every error path the created objects are destroyed.
    unsafe {
        let image = dev.create_image(&image_info, None).map_err(|err| {
            VulkanError::DmabufImport(format!("vkCreateImage failed for {:?}: {err:?}", dmabuf.format()))
        })?;
        device.note_created();

        let result = (|| -> Result<(vk::DeviceMemory, vk::ImageView), VulkanError> {
            let fd0 = dmabuf
                .handles()
                .next()
                .ok_or_else(|| VulkanError::DmabufImport("dma-buf has no plane fd".into()))?;
            let owned: OwnedFd = fd0
                .try_clone_to_owned()
                .map_err(|err| VulkanError::DmabufImport(format!("dup of plane fd failed: {err}")))?;

            let mut fd_props = vk::MemoryFdPropertiesKHR::default();
            device
                .ext_memory_fd
                .get_memory_fd_properties(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT, owned.as_raw_fd(), &mut fd_props)?;

            let mut dedicated_req = vk::MemoryDedicatedRequirements::default();
            let mut reqs2 = vk::MemoryRequirements2::default().push_next(&mut dedicated_req);
            dev.get_image_memory_requirements2(&vk::ImageMemoryRequirementsInfo2::default().image(image), &mut reqs2);
            let reqs = reqs2.memory_requirements;

            let type_bits = reqs.memory_type_bits & fd_props.memory_type_bits;
            let memory_type = device
                .find_memory_type(type_bits, vk::MemoryPropertyFlags::DEVICE_LOCAL)
                .or_else(|| device.find_memory_type(type_bits, vk::MemoryPropertyFlags::empty()))
                .ok_or(VulkanError::NoMemoryType)?;

            // Vulkan takes ownership of the fd on success; we must close it ourselves on failure.
            let raw_fd = owned.into_raw_fd();
            let mut import_info = vk::ImportMemoryFdInfoKHR::default()
                .handle_type(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT)
                .fd(raw_fd);
            let mut dedicated_info = vk::MemoryDedicatedAllocateInfo::default().image(image);
            let alloc_info = vk::MemoryAllocateInfo::default()
                .allocation_size(reqs.size)
                .memory_type_index(memory_type)
                .push_next(&mut import_info)
                .push_next(&mut dedicated_info);
            let memory = match dev.allocate_memory(&alloc_info, None) {
                Ok(memory) => memory,
                Err(err) => {
                    drop(OwnedFd::from_raw_fd(raw_fd));
                    return Err(VulkanError::DmabufImport(format!("vkAllocateMemory (import) failed: {err:?}")));
                }
            };

            if let Err(err) = dev.bind_image_memory(image, memory, 0) {
                dev.free_memory(memory, None);
                return Err(VulkanError::DmabufImport(format!("vkBindImageMemory failed: {err:?}")));
            }

            // Colour-attachment views must use the identity component mapping
            // (VUID-VkRenderingAttachmentInfo-imageView-06129); the alpha-as-one swizzle for
            // `X` formats is only applied to sampled views. KMS ignores the X channel anyway.
            let components = if usage.contains(vk::ImageUsageFlags::COLOR_ATTACHMENT) {
                vk::ComponentMapping::default()
            } else {
                component_mapping(entry.has_alpha)
            };
            let view_info = vk::ImageViewCreateInfo::default()
                .image(image)
                .view_type(vk::ImageViewType::TYPE_2D)
                .format(entry.vk)
                .components(components)
                .subresource_range(vk::ImageSubresourceRange {
                    aspect_mask: vk::ImageAspectFlags::COLOR,
                    base_mip_level: 0,
                    level_count: 1,
                    base_array_layer: 0,
                    layer_count: 1,
                });
            let view = match dev.create_image_view(&view_info, None) {
                Ok(view) => view,
                Err(err) => {
                    dev.free_memory(memory, None);
                    return Err(VulkanError::DmabufImport(format!("vkCreateImageView failed: {err:?}")));
                }
            };
            Ok((memory, view))
        })();

        match result {
            Ok((memory, view)) => Ok(ImportedImage { image, memory, view }),
            Err(err) => {
                dev.destroy_image(image, None);
                Err(err)
            }
        }
    }
}
