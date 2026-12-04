//! Graphics pipelines, the shared pipeline layout, samplers and per-frame descriptor pools.
//!
//! Every draw is a unit quad generated from `gl_VertexIndex` (4 vertices, triangle strip) and
//! placed by push constants, so there is no vertex input state at all. Pipelines are created
//! lazily per colour-attachment format because dynamic rendering bakes the attachment format
//! into the pipeline.

use std::collections::HashMap;
use std::io::Cursor;
use std::path::{Path, PathBuf};

use ash::vk;
use smithay::backend::renderer::TextureFilter;

use super::{Device, VulkanError};
use crate::color::math::Conversion;

const QUAD_VERT: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/quad.vert.spv"));
const TEXTURE_FRAG: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/texture.frag.spv"));
const SOLID_FRAG: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/solid.frag.spv"));
const SHADOW_FRAG: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/shadow.frag.spv"));
const BLUR_DOWN_FRAG: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/blur_down.frag.spv"));
const BLUR_UP_FRAG: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/blur_up.frag.spv"));
const BACKDROP_FRAG: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/backdrop.frag.spv"));

/// Push constants shared by all shaders (see `shaders/push_constants.glsl`).
///
/// Layout (240 bytes, std430-compatible, all `f32`):
/// * `mvp`: column-major `mat4` mapping the unit quad to clip space;
/// * `uv_mat`: column-major 2x2 matrix `(m00, m10, m01, m11)` applied to the unit quad;
/// * `uv_off`: `xy` = UV offset, `z` = alpha multiplier, `w` = 1.0 to apply the debug tint; the
///   shadow pipeline reads `x` as the blur's sigma instead (`y` reserved, 0);
/// * `color`: premultiplied solid colour (solid and shadow pipelines only);
/// * `color_params`: `(src_tf, dst_tf, src_scale, dst_scale)` of the colour conversion; a
///   power curve of the output travels as `DST_POWER_BASE` plus its exponent in `dst_tf`
///   (`shaders/color.glsl`, mirroring [`crate::color::math`]);
/// * `color_params2`: `(src_power, identity flag, clamp flag, roll-off flag)`; with the
///   identity flag set the shaders do no colour arithmetic at all, with the clamp flag set they
///   clamp the source to `[0, 1]` before decoding (bounded curves), with the roll-off flag set
///   they apply [`Conversion::tone`] after decoding;
/// * `color_matrix`: the row-major 3x3 source-to-output primaries matrix, one row per `vec4`;
///   the rows' `w` carry the roll-off's parameters, `(lref, knee, s_peak)` of
///   [`crate::color::math::Rolloff`] (0 without one). Those four slots were spare; the block
///   stays 240 bytes, inside the 256 the target device offers, so nothing else may use them.
///
/// Some pipelines read the block differently (it stays 240 bytes; none needs a second push
/// range): the shadow pipeline as above; the backdrop composite (`shaders/backdrop.frag`) takes
/// `color` = (brightness, contrast, vibrancy, vibrancy darkness) and `uv_off.w` = the grain
/// amplitude instead of the debug tint; the blur passes (`shaders/blur_down.frag`, `blur_up.frag`)
/// take `color.x` = the offset and `color.zw` = the source level's valid size, with no colour
/// conversion.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct PushConstants {
    pub mvp: [f32; 16],
    pub uv_mat: [f32; 4],
    pub uv_off: [f32; 4],
    pub color: [f32; 4],
    pub color_params: [f32; 4],
    pub color_params2: [f32; 4],
    pub color_matrix: [[f32; 4]; 3],
    /// Origin and size of the quad being drawn, in the frame's physical space (the vertex
    /// shader turns it into the fragment position the rounded-corner clip needs).
    pub quad_rect: [f32; 4],
    /// Origin and size of the rounded rectangle to clip the draw to (the shadow pipeline: the
    /// box that casts the shadow).
    pub corner_rect: [f32; 4],
    /// Corner radii in pixels: top-left, top-right, bottom-right, bottom-left. All zero
    /// means no clipping.
    pub corner_radii: [f32; 4],
}

impl PushConstants {
    /// Byte size of the push constant block.
    pub const SIZE: u32 = std::mem::size_of::<PushConstants>() as u32;

    /// Zero-initialised constants with an identity `mvp` and an identity colour conversion.
    pub fn new() -> Self {
        let mut pc = PushConstants {
            mvp: [
                1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0,
            ],
            uv_mat: [1.0, 0.0, 0.0, 1.0],
            uv_off: [0.0, 0.0, 1.0, 0.0],
            color: [0.0; 4],
            color_params: [0.0; 4],
            color_params2: [0.0; 4],
            color_matrix: [[0.0; 4]; 3],
            quad_rect: [0.0; 4],
            corner_rect: [0.0; 4],
            corner_radii: [0.0; 4],
        };
        pc.set_conversion(&Conversion::IDENTITY);
        pc
    }

    /// Fills the colour conversion constants from `conversion`.
    pub fn set_conversion(&mut self, conversion: &Conversion) {
        self.color_params = [
            conversion.src_tf.as_f32(),
            conversion.dst_code(),
            conversion.src_scale,
            conversion.dst_scale,
        ];
        self.color_params2 = [
            conversion.src_power,
            if conversion.identity { 1.0 } else { 0.0 },
            if conversion.src_clamp { 1.0 } else { 0.0 },
            if conversion.tone.is_some() { 1.0 } else { 0.0 },
        ];
        let (lref, knee, s_peak) = conversion.tone.map_or((0.0, 0.0, 0.0), |t| (t.lref, t.knee, t.s_peak));
        let m = &conversion.matrix;
        self.color_matrix = [
            [m[0], m[1], m[2], lref],
            [m[3], m[4], m[5], knee],
            [m[6], m[7], m[8], s_peak],
        ];
    }

    /// The raw bytes for `vkCmdPushConstants`.
    pub fn as_bytes(&self) -> &[u8] {
        // SAFETY: `PushConstants` is `repr(C)` and consists solely of `f32` fields, so it has
        // no padding and every byte is initialised.
        unsafe { std::slice::from_raw_parts((self as *const PushConstants).cast::<u8>(), std::mem::size_of::<PushConstants>()) }
    }
}

impl Default for PushConstants {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::color::math::{Rolloff, TfId};

    #[test]
    fn the_cache_file_is_named_after_the_device_and_the_driver() {
        let mut properties = vk::PhysicalDeviceProperties {
            vendor_id: 0x10de,
            device_id: 0x2b85,
            driver_version: 0x0099_8000,
            ..Default::default()
        };
        properties.pipeline_cache_uuid[0] = 0xab;
        properties.pipeline_cache_uuid[15] = 0x01;
        assert_eq!(
            cache_file_name(&properties),
            "pipelines-10de-2b85-00998000-ab000000000000000000000000000001.bin"
        );
    }

    #[test]
    fn a_saved_cache_is_replaced_whole() {
        let dir = std::env::temp_dir().join(format!("skarn-pipeline-cache-test-{}", std::process::id()));
        let path = dir.join("nested").join("cache.bin");
        write_atomically(&path, b"first").unwrap();
        write_atomically(&path, b"second, longer").unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"second, longer");
        // No temporary file is left behind.
        let leftovers = std::fs::read_dir(path.parent().unwrap()).unwrap().count();
        assert_eq!(leftovers, 1);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn push_constants_are_240_bytes_of_f32() {
        assert_eq!(PushConstants::SIZE, 240);
        assert_eq!(std::mem::align_of::<PushConstants>(), 4);
        let pc = PushConstants::new();
        assert_eq!(pc.as_bytes().len(), 240);
        // Identity by default: flag set, curves `Identity`, unit scales, identity matrix.
        assert_eq!(pc.color_params2[1], 1.0);
        assert_eq!(pc.color_params, [0.0, 0.0, 1.0, 1.0]);
        assert_eq!(pc.color_matrix[0], [1.0, 0.0, 0.0, 0.0]);
        assert_eq!(pc.color_matrix[1], [0.0, 1.0, 0.0, 0.0]);
        assert_eq!(pc.color_matrix[2], [0.0, 0.0, 1.0, 0.0]);
    }

    #[test]
    fn set_conversion_lays_out_rows_and_ids() {
        let conversion = Conversion {
            src_tf: TfId::Gamma22,
            src_power: 2.2,
            src_clamp: true,
            src_scale: 203.0,
            matrix: [1.0, 2.0, 3.0, 4.0, 5.0, 6.0, 7.0, 8.0, 9.0],
            dst_tf: TfId::Pq,
            dst_scale: 1.0 / 10000.0,
            dst_power: 2.2,
            identity: false,
            tone: None,
        };
        let mut pc = PushConstants::new();
        pc.set_conversion(&conversion);
        assert_eq!(pc.color_params, [2.0, 6.0, 203.0, 1.0 / 10000.0]);
        assert_eq!(pc.color_params2, [2.2, 0.0, 1.0, 0.0]);
        assert_eq!(pc.color_matrix[1], [4.0, 5.0, 6.0, 0.0]);
        // A power curve of the output: the base plus its exponent where the identifier goes.
        pc.set_conversion(&Conversion {
            dst_tf: TfId::Power,
            dst_power: 2.4,
            ..conversion
        });
        assert_eq!(pc.color_params[1], crate::color::math::DST_POWER_BASE + 2.4);
        // Every identifier is below the base, so the two cannot be mistaken for each other.
        assert!(TfId::Power.as_f32() < crate::color::math::DST_POWER_BASE - 1.0);
        // The block ends with the matrix rows: byte offset 144 holds row 0.
        let bytes = pc.as_bytes();
        let row0 = f32::from_ne_bytes([bytes[144], bytes[145], bytes[146], bytes[147]]);
        assert_eq!(row0, 1.0);
        // The identity conversion sets the identity flag and clears the clamp flag.
        pc.set_conversion(&Conversion::IDENTITY);
        assert_eq!(pc.color_params2, [1.0, 1.0, 0.0, 0.0]);
    }

    #[test]
    fn set_conversion_packs_the_roll_off_into_the_spare_slots() {
        let tone = Rolloff::new(203.0, 1015.0, 0.9).unwrap();
        let conversion = Conversion {
            src_tf: TfId::Pq,
            src_power: 1.0,
            src_clamp: false,
            src_scale: 10000.0,
            matrix: [1.0, 2.0, 3.0, 4.0, 5.0, 6.0, 7.0, 8.0, 9.0],
            dst_tf: TfId::Gamma22,
            dst_scale: 1.0 / 203.0,
            dst_power: 2.2,
            identity: false,
            tone: Some(tone),
        };
        let mut pc = PushConstants::new();
        pc.set_conversion(&conversion);
        assert_eq!(pc.color_params2, [1.0, 0.0, 0.0, 1.0]);
        assert_eq!(pc.color_matrix[0], [1.0, 2.0, 3.0, 203.0]);
        assert_eq!(pc.color_matrix[1], [4.0, 5.0, 6.0, 0.9]);
        assert_eq!(pc.color_matrix[2], [7.0, 8.0, 9.0, tone.s_peak]);
        // In the bytes: color_params2.w at 140, the rows' w at 156, 172 and 188.
        let bytes = pc.as_bytes();
        assert_eq!(bytes.len(), 240);
        let at = |o: usize| f32::from_ne_bytes([bytes[o], bytes[o + 1], bytes[o + 2], bytes[o + 3]]);
        assert_eq!([at(140), at(156), at(172), at(188)], [1.0, 203.0, 0.9, tone.s_peak]);
        // Without a roll-off every slot is back to 0.
        pc.set_conversion(&Conversion {
            tone: None,
            ..conversion
        });
        assert_eq!(pc.color_params2[3], 0.0);
        assert_eq!(
            [pc.color_matrix[0][3], pc.color_matrix[1][3], pc.color_matrix[2][3]],
            [0.0; 3]
        );
    }

    /// `build.rs` watches every `shaders/*.glsl`, but a mistyped `#include` would only fail when
    /// `glslc` runs, and a build that falls back to the prebuilt SPIR-V never runs it. So every
    /// `#include "x"` in `shaders/` must name an existing `.glsl` file there (a `.glsl` so the
    /// build script's glob watches it).
    #[test]
    fn every_shader_include_names_an_existing_glsl_file() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("shaders");
        let mut includes = 0;
        for entry in std::fs::read_dir(&dir).unwrap() {
            let path = entry.unwrap().path();
            if !path.is_file() {
                continue;
            }
            let source = std::fs::read_to_string(&path).unwrap();
            for (n, line) in source.lines().enumerate() {
                let Some(rest) = line.trim_start().strip_prefix("#include") else {
                    continue;
                };
                let at = format!("{}:{}", path.display(), n + 1);
                let name = rest
                    .trim()
                    .strip_prefix('"')
                    .and_then(|r| r.split_once('"'))
                    .map(|(name, _)| name)
                    .unwrap_or_else(|| panic!("{at}: expected #include \"file\", got {line:?}"));
                assert!(name.ends_with(".glsl"), "{at}: {name:?} is not a .glsl file, so build.rs does not watch it");
                assert!(dir.join(name).is_file(), "{at}: {name:?} does not exist in shaders/");
                includes += 1;
            }
        }
        // The shaders do include files; finding none means the scan itself is broken.
        assert!(includes > 0, "found no #include in {}", dir.display());
    }
}

/// The pipelines for one colour attachment format.
#[derive(Debug, Clone, Copy)]
pub struct Pipelines {
    /// Textured quad with premultiplied blending.
    pub texture_blend: vk::Pipeline,
    /// Textured quad, blending disabled (opaque regions).
    pub texture_opaque: vk::Pipeline,
    /// Solid colour with premultiplied blending.
    pub solid_blend: vk::Pipeline,
    /// Solid colour, blending disabled (clear / opaque fills).
    pub solid_opaque: vk::Pipeline,
    /// The drop shadow of a rounded box (`shaders/shadow.frag`), always blended: it is never
    /// opaque.
    pub shadow_blend: vk::Pipeline,
    /// The composite of a blurred backdrop (`shaders/backdrop.frag`) with premultiplied blending
    /// (a fading or rounded backdrop).
    pub backdrop_blend: vk::Pipeline,
    /// The same composite, blending disabled (an opaque, square one).
    pub backdrop_opaque: vk::Pipeline,
}

/// The passes of the blur chain, for the one format they render into ([`BLUR_FORMAT`]).
#[derive(Debug, Clone, Copy)]
pub struct BlurPipelines {
    /// `shaders/blur_down.frag`, blending disabled.
    pub down: vk::Pipeline,
    /// `shaders/blur_up.frag`, blending disabled.
    pub up: vk::Pipeline,
}

/// The format of every level of the blur chain (`blur::WORKING_FORMAT`, `Abgr16161616f`).
pub const BLUR_FORMAT: vk::Format = vk::Format::R16G16B16A16_SFLOAT;

/// Owns the pipeline layout, shader modules and the per-format pipelines.
pub struct PipelineCache {
    /// Descriptor set layout: one combined image sampler at binding 0.
    pub set_layout: vk::DescriptorSetLayout,
    /// The pipeline layout shared by every pipeline.
    pub layout: vk::PipelineLayout,
    vert: vk::ShaderModule,
    texture_frag: vk::ShaderModule,
    solid_frag: vk::ShaderModule,
    shadow_frag: vk::ShaderModule,
    blur_down_frag: vk::ShaderModule,
    blur_up_frag: vk::ShaderModule,
    backdrop_frag: vk::ShaderModule,
    pipelines: HashMap<vk::Format, Pipelines>,
    /// Created on the first blur: no other pipeline renders into FP16 without blending.
    blur: Option<BlurPipelines>,
    /// The driver's cache of compiled pipelines, kept on disk between runs ([`DiskCache`]).
    cache: Option<DiskCache>,
}

/// A `VkPipelineCache` and the file it is kept in. A pipeline creation that finds its shaders in
/// the cache skips the compile, which is most of the hitch the first frame of a format has (the
/// pipelines of an FP16 target, the blur's pair); the file is written again whenever pipelines
/// were created, so the next start finds them.
struct DiskCache {
    cache: vk::PipelineCache,
    path: PathBuf,
    /// The size of the data last written, to write only when the cache grew.
    written: usize,
}

/// The file name of the cache of a device: the driver validates the data it is handed (its own
/// header carries the same ids), the name keeps different GPUs and drivers apart.
fn cache_file_name(properties: &vk::PhysicalDeviceProperties) -> String {
    let uuid: String = properties.pipeline_cache_uuid.iter().map(|byte| format!("{byte:02x}")).collect();
    format!(
        "pipelines-{:04x}-{:04x}-{:08x}-{uuid}.bin",
        properties.vendor_id, properties.device_id, properties.driver_version
    )
}

/// The directory the pipeline cache lives in: `$SKARN_PIPELINE_CACHE_DIR`, else `skarn` in the
/// user's cache directory (`$XDG_CACHE_HOME`, `~/.cache`). `None` when `SKARN_PIPELINE_CACHE=off`
/// or there is no such directory.
fn cache_dir() -> Option<PathBuf> {
    if std::env::var("SKARN_PIPELINE_CACHE").is_ok_and(|value| matches!(value.as_str(), "off" | "0" | "false")) {
        return None;
    }
    if let Some(dir) = std::env::var_os("SKARN_PIPELINE_CACHE_DIR") {
        return Some(PathBuf::from(dir));
    }
    dirs::cache_dir().map(|dir| dir.join("skarn"))
}

/// Writes `data` to `path` through a temporary file, so a reader never sees half of it.
fn write_atomically(path: &Path, data: &[u8]) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let temporary = path.with_extension(format!("tmp{}", std::process::id()));
    std::fs::write(&temporary, data)?;
    std::fs::rename(&temporary, path).inspect_err(|_| {
        let _ = std::fs::remove_file(&temporary);
    })
}

fn shader_module(device: &ash::Device, spv: &[u8]) -> Result<vk::ShaderModule, VulkanError> {
    let code = ash::util::read_spv(&mut Cursor::new(spv))
        .map_err(|err| VulkanError::Other(format!("invalid SPIR-V: {err}")))?;
    let info = vk::ShaderModuleCreateInfo::default().code(&code);
    // SAFETY: `code` is valid SPIR-V produced by glslc at build time.
    Ok(unsafe { device.create_shader_module(&info, None) }?)
}

impl PipelineCache {
    /// Creates the layouts and shader modules.
    pub fn new(device: &ash::Device) -> Result<Self, VulkanError> {
        let bindings = [vk::DescriptorSetLayoutBinding::default()
            .binding(0)
            .descriptor_type(vk::DescriptorType::COMBINED_IMAGE_SAMPLER)
            .descriptor_count(1)
            .stage_flags(vk::ShaderStageFlags::FRAGMENT)];
        let set_layout_info = vk::DescriptorSetLayoutCreateInfo::default().bindings(&bindings);
        // SAFETY: valid create info.
        let set_layout = unsafe { device.create_descriptor_set_layout(&set_layout_info, None) }?;

        let ranges = [vk::PushConstantRange::default()
            .stage_flags(vk::ShaderStageFlags::VERTEX | vk::ShaderStageFlags::FRAGMENT)
            .offset(0)
            .size(PushConstants::SIZE)];
        let set_layouts = [set_layout];
        let layout_info = vk::PipelineLayoutCreateInfo::default()
            .set_layouts(&set_layouts)
            .push_constant_ranges(&ranges);
        // SAFETY: valid create info.
        let layout = match unsafe { device.create_pipeline_layout(&layout_info, None) } {
            Ok(layout) => layout,
            Err(err) => {
                // SAFETY: just created, unused.
                unsafe { device.destroy_descriptor_set_layout(set_layout, None) };
                return Err(err.into());
            }
        };

        let mut modules = Vec::new();
        for spv in [
            QUAD_VERT,
            TEXTURE_FRAG,
            SOLID_FRAG,
            SHADOW_FRAG,
            BLUR_DOWN_FRAG,
            BLUR_UP_FRAG,
            BACKDROP_FRAG,
        ] {
            match shader_module(device, spv) {
                Ok(m) => modules.push(m),
                Err(err) => {
                    // SAFETY: none of these objects are in use yet.
                    unsafe {
                        for m in modules {
                            device.destroy_shader_module(m, None);
                        }
                        device.destroy_pipeline_layout(layout, None);
                        device.destroy_descriptor_set_layout(set_layout, None);
                    }
                    return Err(err);
                }
            }
        }

        Ok(PipelineCache {
            set_layout,
            layout,
            vert: modules[0],
            texture_frag: modules[1],
            solid_frag: modules[2],
            shadow_frag: modules[3],
            blur_down_frag: modules[4],
            blur_up_frag: modules[5],
            backdrop_frag: modules[6],
            pipelines: HashMap::new(),
            blur: None,
            cache: None,
        })
    }

    /// Opens the pipeline cache, with what an earlier run saved: in `$XDG_CACHE_HOME/skarn` unless
    /// `SKARN_PIPELINE_CACHE=off`. Pipelines are created without a cache if that fails.
    pub fn open_cache(&mut self, device: &Device) {
        if let Some(dir) = cache_dir() {
            self.open_cache_in(device, &dir);
        }
    }

    /// [`Self::open_cache`] in `dir`.
    pub fn open_cache_in(&mut self, device: &Device, dir: &Path) {
        // SAFETY: the physical device belongs to the live instance.
        let properties = unsafe { device.instance.get_physical_device_properties(device.physical) };
        let path = dir.join(cache_file_name(&properties));
        let initial = std::fs::read(&path).unwrap_or_default();
        let create = |data: &[u8]| {
            let info = vk::PipelineCacheCreateInfo::default().initial_data(data);
            // SAFETY: valid create info; the driver checks the header of what it is given.
            unsafe { device.device.create_pipeline_cache(&info, None) }
        };
        let cache = match create(&initial) {
            Ok(cache) => cache,
            Err(err) => {
                tracing::debug!(?err, "pipeline cache data refused, starting empty");
                match create(&[]) {
                    Ok(cache) => cache,
                    Err(err) => {
                        tracing::warn!(?err, "cannot create a pipeline cache");
                        return;
                    }
                }
            }
        };
        tracing::debug!(path = %path.display(), bytes = initial.len(), "pipeline cache opened");
        self.cache = Some(DiskCache {
            cache,
            path,
            written: initial.len(),
        });
    }

    /// The cache pipelines are created with.
    fn vk_cache(&self) -> vk::PipelineCache {
        self.cache.as_ref().map_or(vk::PipelineCache::null(), |disk| disk.cache)
    }

    /// Writes the cache to its file if pipelines were created since it was last written.
    fn save_cache(&mut self, device: &ash::Device) {
        let Some(disk) = self.cache.as_mut() else { return };
        // SAFETY: valid cache.
        let Ok(data) = (unsafe { device.get_pipeline_cache_data(disk.cache) }) else { return };
        if data.len() == disk.written {
            return;
        }
        match write_atomically(&disk.path, &data) {
            Ok(()) => {
                tracing::debug!(path = %disk.path.display(), bytes = data.len(), "pipeline cache saved");
                disk.written = data.len();
            }
            Err(err) => tracing::debug!(?err, path = %disk.path.display(), "cannot save the pipeline cache"),
        }
    }

    /// Returns (creating on first use) the pipelines for a colour attachment format.
    pub fn get(&mut self, device: &ash::Device, format: vk::Format) -> Result<Pipelines, VulkanError> {
        if let Some(p) = self.pipelines.get(&format) {
            return Ok(*p);
        }
        let created = self.create_all(device, format)?;
        self.pipelines.insert(format, created);
        self.save_cache(device);
        Ok(created)
    }

    /// Returns (creating on first use) the blur chain's pipelines.
    pub fn get_blur(&mut self, device: &ash::Device) -> Result<BlurPipelines, VulkanError> {
        if let Some(blur) = self.blur {
            return Ok(blur);
        }
        let down = self.create_one(device, BLUR_FORMAT, self.blur_down_frag, false)?;
        let up = match self.create_one(device, BLUR_FORMAT, self.blur_up_frag, false) {
            Ok(up) => up,
            Err(err) => {
                // SAFETY: freshly created and unused.
                unsafe { device.destroy_pipeline(down, None) };
                return Err(err);
            }
        };
        let blur = BlurPipelines { down, up };
        self.blur = Some(blur);
        self.save_cache(device);
        Ok(blur)
    }

    fn create_all(&self, device: &ash::Device, format: vk::Format) -> Result<Pipelines, VulkanError> {
        let mut made: Vec<vk::Pipeline> = Vec::new();
        for (frag, blend) in [
            (self.texture_frag, true),
            (self.texture_frag, false),
            (self.solid_frag, true),
            (self.solid_frag, false),
            (self.shadow_frag, true),
            (self.backdrop_frag, true),
            (self.backdrop_frag, false),
        ] {
            match self.create_one(device, format, frag, blend) {
                Ok(p) => made.push(p),
                Err(err) => {
                    // SAFETY: freshly created and unused.
                    unsafe {
                        for p in made {
                            device.destroy_pipeline(p, None);
                        }
                    }
                    return Err(err);
                }
            }
        }
        Ok(Pipelines {
            texture_blend: made[0],
            texture_opaque: made[1],
            solid_blend: made[2],
            solid_opaque: made[3],
            shadow_blend: made[4],
            backdrop_blend: made[5],
            backdrop_opaque: made[6],
        })
    }

    fn create_one(
        &self,
        device: &ash::Device,
        format: vk::Format,
        frag: vk::ShaderModule,
        blend: bool,
    ) -> Result<vk::Pipeline, VulkanError> {
        let stages = [
            vk::PipelineShaderStageCreateInfo::default()
                .stage(vk::ShaderStageFlags::VERTEX)
                .module(self.vert)
                .name(c"main"),
            vk::PipelineShaderStageCreateInfo::default()
                .stage(vk::ShaderStageFlags::FRAGMENT)
                .module(frag)
                .name(c"main"),
        ];
        let vertex_input = vk::PipelineVertexInputStateCreateInfo::default();
        let input_assembly =
            vk::PipelineInputAssemblyStateCreateInfo::default().topology(vk::PrimitiveTopology::TRIANGLE_STRIP);
        let viewport_state = vk::PipelineViewportStateCreateInfo::default()
            .viewport_count(1)
            .scissor_count(1);
        let rasterization = vk::PipelineRasterizationStateCreateInfo::default()
            .polygon_mode(vk::PolygonMode::FILL)
            .cull_mode(vk::CullModeFlags::NONE)
            .front_face(vk::FrontFace::COUNTER_CLOCKWISE)
            .line_width(1.0);
        let multisample =
            vk::PipelineMultisampleStateCreateInfo::default().rasterization_samples(vk::SampleCountFlags::TYPE_1);
        let attachment = vk::PipelineColorBlendAttachmentState::default()
            .blend_enable(blend)
            .src_color_blend_factor(vk::BlendFactor::ONE)
            .dst_color_blend_factor(vk::BlendFactor::ONE_MINUS_SRC_ALPHA)
            .color_blend_op(vk::BlendOp::ADD)
            .src_alpha_blend_factor(vk::BlendFactor::ONE)
            .dst_alpha_blend_factor(vk::BlendFactor::ONE_MINUS_SRC_ALPHA)
            .alpha_blend_op(vk::BlendOp::ADD)
            .color_write_mask(vk::ColorComponentFlags::RGBA);
        let attachments = [attachment];
        let color_blend = vk::PipelineColorBlendStateCreateInfo::default().attachments(&attachments);
        let dynamic_states = [vk::DynamicState::VIEWPORT, vk::DynamicState::SCISSOR];
        let dynamic = vk::PipelineDynamicStateCreateInfo::default().dynamic_states(&dynamic_states);
        let formats = [format];
        let mut rendering = vk::PipelineRenderingCreateInfo::default().color_attachment_formats(&formats);
        let info = vk::GraphicsPipelineCreateInfo::default()
            .stages(&stages)
            .vertex_input_state(&vertex_input)
            .input_assembly_state(&input_assembly)
            .viewport_state(&viewport_state)
            .rasterization_state(&rasterization)
            .multisample_state(&multisample)
            .color_blend_state(&color_blend)
            .dynamic_state(&dynamic)
            .layout(self.layout)
            .push_next(&mut rendering);
        // SAFETY: every referenced struct outlives the call.
        match unsafe { device.create_graphics_pipelines(self.vk_cache(), &[info], None) } {
            Ok(pipelines) => Ok(pipelines[0]),
            Err((pipelines, err)) => {
                // SAFETY: partially created pipelines are unused.
                unsafe {
                    for p in pipelines {
                        if p != vk::Pipeline::null() {
                            device.destroy_pipeline(p, None);
                        }
                    }
                }
                Err(err.into())
            }
        }
    }

    /// Destroys everything. The device must be idle.
    pub unsafe fn destroy(&mut self, device: &ash::Device) {
        for (_, p) in self.pipelines.drain() {
            device.destroy_pipeline(p.texture_blend, None);
            device.destroy_pipeline(p.texture_opaque, None);
            device.destroy_pipeline(p.solid_blend, None);
            device.destroy_pipeline(p.solid_opaque, None);
            device.destroy_pipeline(p.shadow_blend, None);
            device.destroy_pipeline(p.backdrop_blend, None);
            device.destroy_pipeline(p.backdrop_opaque, None);
        }
        if let Some(blur) = self.blur.take() {
            device.destroy_pipeline(blur.down, None);
            device.destroy_pipeline(blur.up, None);
        }
        if let Some(disk) = self.cache.take() {
            device.destroy_pipeline_cache(disk.cache, None);
        }
        device.destroy_shader_module(self.vert, None);
        device.destroy_shader_module(self.texture_frag, None);
        device.destroy_shader_module(self.solid_frag, None);
        device.destroy_shader_module(self.shadow_frag, None);
        device.destroy_shader_module(self.blur_down_frag, None);
        device.destroy_shader_module(self.blur_up_frag, None);
        device.destroy_shader_module(self.backdrop_frag, None);
        device.destroy_pipeline_layout(self.layout, None);
        device.destroy_descriptor_set_layout(self.set_layout, None);
    }
}

/// The four samplers covering every (minification, magnification) filter combination.
pub struct Samplers {
    samplers: [vk::Sampler; 4],
}

fn vk_filter(filter: TextureFilter) -> vk::Filter {
    match filter {
        TextureFilter::Linear => vk::Filter::LINEAR,
        TextureFilter::Nearest => vk::Filter::NEAREST,
    }
}

impl Samplers {
    /// Creates the samplers (clamp to edge, no mipmaps).
    pub fn new(device: &ash::Device) -> Result<Self, VulkanError> {
        let filters = [TextureFilter::Linear, TextureFilter::Nearest];
        let mut samplers = [vk::Sampler::null(); 4];
        for (i, slot) in samplers.iter_mut().enumerate() {
            let min = filters[i / 2];
            let mag = filters[i % 2];
            let info = vk::SamplerCreateInfo::default()
                .mag_filter(vk_filter(mag))
                .min_filter(vk_filter(min))
                .mipmap_mode(vk::SamplerMipmapMode::NEAREST)
                .address_mode_u(vk::SamplerAddressMode::CLAMP_TO_EDGE)
                .address_mode_v(vk::SamplerAddressMode::CLAMP_TO_EDGE)
                .address_mode_w(vk::SamplerAddressMode::CLAMP_TO_EDGE)
                .min_lod(0.0)
                .max_lod(0.0)
                .unnormalized_coordinates(false);
            // SAFETY: valid create info.
            match unsafe { device.create_sampler(&info, None) } {
                Ok(s) => *slot = s,
                Err(err) => {
                    // SAFETY: the samplers created so far are unused.
                    unsafe {
                        for s in samplers {
                            if s != vk::Sampler::null() {
                                device.destroy_sampler(s, None);
                            }
                        }
                    }
                    return Err(err.into());
                }
            }
        }
        Ok(Samplers { samplers })
    }

    /// The sampler for the given minification (downscale) and magnification (upscale) filters.
    pub fn get(&self, min: TextureFilter, mag: TextureFilter) -> vk::Sampler {
        let idx = |f: TextureFilter| match f {
            TextureFilter::Linear => 0,
            TextureFilter::Nearest => 1,
        };
        self.samplers[idx(min) * 2 + idx(mag)]
    }

    /// Destroys the samplers. The device must be idle.
    pub unsafe fn destroy(&mut self, device: &ash::Device) {
        for s in self.samplers {
            device.destroy_sampler(s, None);
        }
    }
}

const SETS_PER_POOL: u32 = 256;

/// A growable set of descriptor pools, reset wholesale when its frame slot is reused.
pub struct DescriptorArena {
    pools: Vec<vk::DescriptorPool>,
    current: usize,
    /// Pools made so far (a frame that needs more sets than ever before makes one).
    created: u64,
}

impl DescriptorArena {
    /// Creates an empty arena (pools are created on demand).
    pub fn new() -> Self {
        DescriptorArena {
            pools: Vec::new(),
            current: 0,
            created: 0,
        }
    }

    fn create_pool(device: &ash::Device) -> Result<vk::DescriptorPool, VulkanError> {
        let sizes = [vk::DescriptorPoolSize {
            ty: vk::DescriptorType::COMBINED_IMAGE_SAMPLER,
            descriptor_count: SETS_PER_POOL,
        }];
        let info = vk::DescriptorPoolCreateInfo::default()
            .max_sets(SETS_PER_POOL)
            .pool_sizes(&sizes);
        // SAFETY: valid create info.
        Ok(unsafe { device.create_descriptor_pool(&info, None) }?)
    }

    /// How many pools were made.
    pub fn pools_created(&self) -> u64 {
        self.created
    }

    /// Allocates a descriptor set bound to `view`/`sampler` in `layout`.
    pub fn alloc(
        &mut self,
        device: &ash::Device,
        set_layout: vk::DescriptorSetLayout,
        view: vk::ImageView,
        sampler: vk::Sampler,
        layout: vk::ImageLayout,
    ) -> Result<vk::DescriptorSet, VulkanError> {
        if self.pools.is_empty() {
            self.pools.push(Self::create_pool(device)?);
            self.created += 1;
            self.current = 0;
        }
        let set = loop {
            let pool = self.pools[self.current];
            let layouts = [set_layout];
            let info = vk::DescriptorSetAllocateInfo::default()
                .descriptor_pool(pool)
                .set_layouts(&layouts);
            // SAFETY: valid pool and layout.
            match unsafe { device.allocate_descriptor_sets(&info) } {
                Ok(sets) => break sets[0],
                Err(vk::Result::ERROR_OUT_OF_POOL_MEMORY) | Err(vk::Result::ERROR_FRAGMENTED_POOL) => {
                    if self.current + 1 < self.pools.len() {
                        self.current += 1;
                    } else {
                        self.pools.push(Self::create_pool(device)?);
                        self.created += 1;
                        self.current = self.pools.len() - 1;
                    }
                }
                Err(err) => return Err(err.into()),
            }
        };
        let image_info = [vk::DescriptorImageInfo {
            sampler,
            image_view: view,
            image_layout: layout,
        }];
        let write = vk::WriteDescriptorSet::default()
            .dst_set(set)
            .dst_binding(0)
            .descriptor_type(vk::DescriptorType::COMBINED_IMAGE_SAMPLER)
            .image_info(&image_info);
        // SAFETY: the set was just allocated and is not in use.
        unsafe { device.update_descriptor_sets(&[write], &[]) };
        Ok(set)
    }

    /// Resets every pool. The GPU must be done with the sets.
    pub unsafe fn reset(&mut self, device: &ash::Device) {
        for pool in &self.pools {
            let _ = device.reset_descriptor_pool(*pool, vk::DescriptorPoolResetFlags::empty());
        }
        self.current = 0;
    }

    /// Destroys every pool. The device must be idle.
    pub unsafe fn destroy(&mut self, device: &ash::Device) {
        for pool in self.pools.drain(..) {
            device.destroy_descriptor_pool(pool, None);
        }
    }
}

impl Default for DescriptorArena {
    fn default() -> Self {
        Self::new()
    }
}
