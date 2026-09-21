//! Pixel format tables and the format/modifier capability queries done once at start-up
//! (dma-buf imports, render targets, uploads and offscreen textures).
//!
//! DRM fourccs describe little-endian packed pixels; Vulkan's non-`PACK` formats are byte
//! ordered and `PACK32` formats are host-endian words. On the little-endian hosts we target the
//! mapping below is exact. Alpha-less (`X`) fourccs share the `VkFormat` of their `A` sibling
//! and are viewed with an `a = ONE` component swizzle.

use std::collections::HashMap;

use ash::vk;
use smithay::backend::allocator::{format::FormatSet, Format, Fourcc, Modifier};

use super::device::Device;

/// A supported fourcc and how it is expressed in Vulkan.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FormatEntry {
    /// The DRM fourcc.
    pub fourcc: Fourcc,
    /// The Vulkan format used for images and views of this fourcc.
    pub vk: vk::Format,
    /// Whether the fourcc carries an alpha channel (`X` formats do not).
    pub has_alpha: bool,
    /// Bytes per pixel.
    pub bpp: usize,
}

const fn entry(fourcc: Fourcc, vk: vk::Format, has_alpha: bool, bpp: usize) -> FormatEntry {
    FormatEntry {
        fourcc,
        vk,
        has_alpha,
        bpp,
    }
}

/// Every fourcc the renderer knows how to import, upload or render into.
pub const FORMAT_TABLE: &[FormatEntry] = &[
    entry(Fourcc::Argb8888, vk::Format::B8G8R8A8_UNORM, true, 4),
    entry(Fourcc::Xrgb8888, vk::Format::B8G8R8A8_UNORM, false, 4),
    entry(Fourcc::Abgr8888, vk::Format::R8G8B8A8_UNORM, true, 4),
    entry(Fourcc::Xbgr8888, vk::Format::R8G8B8A8_UNORM, false, 4),
    entry(Fourcc::Argb2101010, vk::Format::A2R10G10B10_UNORM_PACK32, true, 4),
    entry(Fourcc::Xrgb2101010, vk::Format::A2R10G10B10_UNORM_PACK32, false, 4),
    entry(Fourcc::Abgr2101010, vk::Format::A2B10G10R10_UNORM_PACK32, true, 4),
    entry(Fourcc::Xbgr2101010, vk::Format::A2B10G10R10_UNORM_PACK32, false, 4),
    entry(Fourcc::Abgr16161616f, vk::Format::R16G16B16A16_SFLOAT, true, 8),
    entry(Fourcc::Xbgr16161616f, vk::Format::R16G16B16A16_SFLOAT, false, 8),
];

/// The formats advertised for `wl_shm` (the mandatory pair plus the ABGR pair).
pub const SHM_FOURCCS: &[Fourcc] = &[
    Fourcc::Argb8888,
    Fourcc::Xrgb8888,
    Fourcc::Abgr8888,
    Fourcc::Xbgr8888,
];

/// Looks up the table entry for a fourcc.
pub fn format_entry(fourcc: Fourcc) -> Option<FormatEntry> {
    FORMAT_TABLE.iter().copied().find(|e| e.fourcc == fourcc)
}

/// The component swizzle for an image view: `X` formats read alpha as one.
pub fn component_mapping(has_alpha: bool) -> vk::ComponentMapping {
    vk::ComponentMapping {
        r: vk::ComponentSwizzle::IDENTITY,
        g: vk::ComponentSwizzle::IDENTITY,
        b: vk::ComponentSwizzle::IDENTITY,
        a: if has_alpha {
            vk::ComponentSwizzle::IDENTITY
        } else {
            vk::ComponentSwizzle::ONE
        },
    }
}

/// NVIDIA's GBM reports `Modifier::Invalid` for linear allocations; Vulkan needs an explicit
/// modifier, and the only layout an implicit-modifier RGB buffer can sensibly have is linear.
pub fn effective_modifier(modifier: Modifier) -> Modifier {
    if modifier == Modifier::Invalid {
        Modifier::Linear
    } else {
        modifier
    }
}

/// Image usage used for sampled dma-buf imports (client buffers).
pub const TEXTURE_USAGE: vk::ImageUsageFlags =
    vk::ImageUsageFlags::from_raw(vk::ImageUsageFlags::SAMPLED.as_raw() | vk::ImageUsageFlags::TRANSFER_SRC.as_raw());

/// Image usage used for render-target dma-buf imports (scanout buffers).
pub const TARGET_USAGE: vk::ImageUsageFlags = vk::ImageUsageFlags::from_raw(
    vk::ImageUsageFlags::COLOR_ATTACHMENT.as_raw() | vk::ImageUsageFlags::TRANSFER_SRC.as_raw(),
);

/// Image usage used for uploaded (`ImportMem`) textures.
pub const UPLOAD_USAGE: vk::ImageUsageFlags = vk::ImageUsageFlags::from_raw(
    vk::ImageUsageFlags::SAMPLED.as_raw()
        | vk::ImageUsageFlags::TRANSFER_DST.as_raw()
        | vk::ImageUsageFlags::TRANSFER_SRC.as_raw(),
);

/// Image usage used for offscreen (`Offscreen<VulkanTexture>`) textures: rendered into,
/// sampled, read back and written by transfers.
pub const OFFSCREEN_USAGE: vk::ImageUsageFlags = vk::ImageUsageFlags::from_raw(
    vk::ImageUsageFlags::COLOR_ATTACHMENT.as_raw()
        | vk::ImageUsageFlags::SAMPLED.as_raw()
        | vk::ImageUsageFlags::TRANSFER_SRC.as_raw()
        | vk::ImageUsageFlags::TRANSFER_DST.as_raw(),
);

/// The optimal-tiling format features [`OFFSCREEN_USAGE`] needs, blending included.
const OFFSCREEN_FEATURES: vk::FormatFeatureFlags = vk::FormatFeatureFlags::from_raw(
    vk::FormatFeatureFlags::COLOR_ATTACHMENT.as_raw()
        | vk::FormatFeatureFlags::COLOR_ATTACHMENT_BLEND.as_raw()
        | vk::FormatFeatureFlags::SAMPLED_IMAGE.as_raw()
        | vk::FormatFeatureFlags::TRANSFER_SRC.as_raw()
        | vk::FormatFeatureFlags::TRANSFER_DST.as_raw(),
);

/// Everything the physical device told us about format support.
#[derive(Debug, Default)]
pub struct FormatSupport {
    /// `(fourcc, modifier)` pairs importable as sampled textures.
    pub dmabuf_formats: FormatSet,
    /// `(fourcc, modifier)` pairs importable as colour attachments.
    pub render_formats: FormatSet,
    /// Fourccs usable for optimal-tiling uploads (`ImportMem`).
    pub mem_formats: Vec<Fourcc>,
    /// Fourccs usable for optimal-tiling offscreen textures (`Offscreen<VulkanTexture>`). Only
    /// fourccs with alpha: a colour attachment view cannot carry the `a = ONE` swizzle an `X`
    /// fourcc is sampled with, and one view serves both uses.
    pub offscreen_formats: Vec<Fourcc>,
    /// Memory-plane count per `(VkFormat, modifier)`.
    pub plane_count: HashMap<(vk::Format, u64), u32>,
    /// `(VkFormat, modifier)` pairs whose dma-buf import requires a dedicated allocation
    /// (we always use dedicated allocations; this is informational).
    pub dedicated_only: HashMap<(vk::Format, u64), bool>,
}

impl FormatSupport {
    /// Queries the device for every entry of [`FORMAT_TABLE`].
    pub fn query(device: &Device) -> FormatSupport {
        let mut support = FormatSupport::default();
        let mut dmabuf = Vec::new();
        let mut render = Vec::new();

        for entry in FORMAT_TABLE {
            // Optimal tiling (uploads).
            // SAFETY: valid physical device handle.
            let props = unsafe {
                device
                    .instance
                    .get_physical_device_format_properties(device.physical, entry.vk)
            };
            let upload_features = vk::FormatFeatureFlags::SAMPLED_IMAGE | vk::FormatFeatureFlags::TRANSFER_DST;
            if props.optimal_tiling_features.contains(upload_features) {
                support.mem_formats.push(entry.fourcc);
            }
            // Optimal tiling (offscreen render targets).
            if entry.has_alpha && props.optimal_tiling_features.contains(OFFSCREEN_FEATURES) {
                support.offscreen_formats.push(entry.fourcc);
            }

            for m in device.drm_format_modifiers(entry.vk) {
                let key = (entry.vk, m.drm_format_modifier);
                support.plane_count.insert(key, m.drm_format_modifier_plane_count);
                let feats = m.drm_format_modifier_tiling_features;
                let format = Format {
                    code: entry.fourcc,
                    modifier: Modifier::from(m.drm_format_modifier),
                };

                if feats.contains(vk::FormatFeatureFlags::SAMPLED_IMAGE) {
                    if let Some(ext) = device.query_dmabuf_image_support(entry.vk, m.drm_format_modifier, TEXTURE_USAGE)
                    {
                        support
                            .dedicated_only
                            .insert(key, ext.contains(vk::ExternalMemoryFeatureFlags::DEDICATED_ONLY));
                        dmabuf.push(format);
                    }
                }

                // NVIDIA reports COLOR_ATTACHMENT_BLEND without COLOR_ATTACHMENT for LINEAR;
                // per the spec the blend bit is a superset, so accept either.
                if feats.intersects(vk::FormatFeatureFlags::COLOR_ATTACHMENT | vk::FormatFeatureFlags::COLOR_ATTACHMENT_BLEND)
                {
                    if let Some(ext) = device.query_dmabuf_image_support(entry.vk, m.drm_format_modifier, TARGET_USAGE) {
                        support
                            .dedicated_only
                            .entry(key)
                            .or_insert_with(|| ext.contains(vk::ExternalMemoryFeatureFlags::DEDICATED_ONLY));
                        render.push(format);
                    }
                }
            }
        }

        support.dmabuf_formats = dmabuf.into_iter().collect();
        support.render_formats = render.into_iter().collect();
        support
    }

    /// Whether a dma-buf with this fourcc/modifier can be imported as a texture.
    pub fn supports_texture(&self, format: Format) -> bool {
        self.dmabuf_formats.contains(&Format {
            code: format.code,
            modifier: effective_modifier(format.modifier),
        })
    }

    /// Whether a dma-buf with this fourcc/modifier can be imported as a render target.
    pub fn supports_target(&self, format: Format) -> bool {
        self.render_formats.contains(&Format {
            code: format.code,
            modifier: effective_modifier(format.modifier),
        })
    }

    /// Memory-plane count for a format/modifier, if known.
    pub fn planes(&self, vk: vk::Format, modifier: Modifier) -> Option<u32> {
        self.plane_count
            .get(&(vk, u64::from(effective_modifier(modifier))))
            .copied()
    }
}
