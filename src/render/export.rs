//! GPU-to-host readback (`ExportMem`), used by the self test and screencopy-style consumers.
//!
//! A copy records a one-shot command buffer (`vkCmdCopyImageToBuffer` into a host-visible
//! buffer) and submits it on the timeline; [`VulkanTextureMapping`] remembers the timeline
//! value and maps the memory lazily on first access, waiting for the copy if it has not
//! completed yet. [`VulkanRenderer::copy_texture_async`] is the same copy for callers that
//! must never wait (captures into shm buffers): it also hands back an exported `sync_file`,
//! and once that is readable mapping the copy no longer waits.
//!
//! Anything the renderer holds can be read back: dma-bufs (client textures and bound targets,
//! acquired from the foreign queue family for the copy, which waits on the GPU for every
//! earlier submit first) and optimal-tiling textures of our own queue (uploaded ones, and
//! offscreen ones whether bound as a target or not, moved to `TRANSFER_SRC_OPTIMAL` for the
//! copy and back).

use std::cell::OnceCell;
use std::fmt;
use std::os::fd::OwnedFd;
use std::sync::atomic::Ordering;
use std::sync::mpsc::Sender;
use std::sync::Arc;

use ash::vk;
use smithay::backend::allocator::Fourcc;
use smithay::backend::renderer::{ExportMem, Texture, TextureMapping};
use smithay::utils::{Buffer as BufferCoord, Rectangle, Size};

use super::device::Device;
use super::format::format_entry;
use super::frame::{cmd_image_barrier, image_barrier, texture_acquire_barrier, texture_release_barrier};
use super::texture::{retire, Retire, TargetBacking, TextureKind, VulkanTarget, VulkanTexture};
use super::{VulkanError, VulkanRenderer};

/// A host-visible copy of a texture or framebuffer region.
pub struct VulkanTextureMapping {
    device: Arc<Device>,
    retire: Sender<Retire>,
    buffer: vk::Buffer,
    memory: vk::DeviceMemory,
    size: Size<i32, BufferCoord>,
    format: Fourcc,
    bpp: usize,
    /// Timeline value of the copy submission.
    value: u64,
    mapped: OnceCell<*const u8>,
}

impl fmt::Debug for VulkanTextureMapping {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("VulkanTextureMapping")
            .field("size", &self.size)
            .field("format", &self.format)
            .field("value", &self.value)
            .finish()
    }
}

impl VulkanTextureMapping {
    fn byte_len(&self) -> usize {
        self.size.w as usize * self.size.h as usize * self.bpp
    }
}

impl Drop for VulkanTextureMapping {
    fn drop(&mut self) {
        if self.mapped.get().is_some() {
            // SAFETY: mapped by `map_texture`; unmapping before the memory is freed.
            unsafe { self.device.device.unmap_memory(self.memory) };
        }
        retire(
            &self.device,
            &self.retire,
            Retire::Buffer {
                buffer: self.buffer,
                memory: self.memory,
            },
        );
    }
}

impl Texture for VulkanTextureMapping {
    fn width(&self) -> u32 {
        self.size.w as u32
    }
    fn height(&self) -> u32 {
        self.size.h as u32
    }
    fn size(&self) -> Size<i32, BufferCoord> {
        self.size
    }
    fn format(&self) -> Option<Fourcc> {
        Some(self.format)
    }
}

impl TextureMapping for VulkanTextureMapping {
    fn flipped(&self) -> bool {
        // Rows are returned in memory order, i.e. top-down.
        false
    }
}

/// Where a readback copies from.
enum CopySource {
    /// A dma-buf (texture or target) owned by the foreign queue family in `GENERAL`
    /// (`UNDEFINED` when it has never been acquired before).
    Foreign { first_use: bool },
    /// An optimal-tiling image of our queue (an uploaded or offscreen texture, the latter
    /// possibly bound as a target) resting in `SHADER_READ_ONLY_OPTIMAL`.
    Optimal,
}

/// The stages of a dma-buf readback that wait for every earlier submit
/// ([`VulkanRenderer::submit_after_earlier`]): the copy's.
///
/// When a frame renders into a dma-buf and a copy reads it back, the frame's release to the
/// foreign queue family is followed by the copy's acquire from it on our own queue, with
/// nothing on a foreign side in between to order the two: without the wait the copy could read
/// pixels the frame is still writing (synchronisation validation reports a read after write).
/// The wait covers every earlier submit rather than the last one that used this image because
/// a dma-buf can be imported more than once (as a target and as a texture), each import its
/// own image over the same memory. It is a GPU-side wait only, and only readbacks of dma-bufs
/// have it: the display path never reads back.
const FOREIGN_COPY_WAIT: vk::PipelineStageFlags2 = vk::PipelineStageFlags2::TRANSFER;

/// Acquire barrier for a dma-buf about to be read back (foreign -> ours, ends in `GENERAL`):
/// [`texture_acquire_barrier`] with the wait for earlier submits ([`FOREIGN_COPY_WAIT`]) as
/// its first scope, so that the ownership transfer and the layout it starts from are those
/// the earlier submits left behind.
fn readback_acquire_barrier(image: vk::Image, queue_family: u32, first_use: bool) -> vk::ImageMemoryBarrier2<'static> {
    texture_acquire_barrier(image, queue_family, first_use).src_stage_mask(FOREIGN_COPY_WAIT)
}

/// An asynchronous readback ([`VulkanRenderer::copy_texture_async`]) in flight.
#[derive(Debug)]
pub struct PendingReadback {
    /// The copy. [`ExportMem::map_texture`] returns its bytes without waiting once `fence` is
    /// readable (or at once when there is no fence).
    pub mapping: VulkanTextureMapping,
    /// A `sync_file` that becomes readable when the copy has completed; `None` when it had
    /// completed by the time the call returned.
    pub fence: Option<OwnedFd>,
}

impl VulkanRenderer {
    /// Records and submits the copy of `region` of an image into a new host-visible buffer.
    /// `fence` (may be null) is signalled by the same submit as the returned mapping's
    /// timeline value.
    #[allow(clippy::too_many_arguments)]
    fn copy_image_region(
        &mut self,
        image: vk::Image,
        image_size: Size<i32, BufferCoord>,
        image_format: vk::Format,
        source: CopySource,
        region: Rectangle<i32, BufferCoord>,
        format: Fourcc,
        fence: vk::Fence,
    ) -> Result<VulkanTextureMapping, VulkanError> {
        let entry = format_entry(format).ok_or(VulkanError::UnsupportedFormat(format))?;
        if entry.vk != image_format {
            // Format conversion during readback is not supported.
            return Err(VulkanError::UnsupportedFormat(format));
        }
        let bounds = Rectangle::from_size(image_size);
        if region.size.w <= 0 || region.size.h <= 0 || !bounds.contains_rect(region) {
            return Err(VulkanError::Other(format!(
                "readback region {region:?} outside of image {image_size:?}"
            )));
        }

        self.flush_uploads()?;

        let len = region.size.w as usize * region.size.h as usize * entry.bpp;
        let (buffer, memory) = self.create_host_buffer(len as vk::DeviceSize, vk::BufferUsageFlags::TRANSFER_DST)?;
        let dev = self.device.device.clone();
        let queue_family = self.device.queue_family;

        let cb = match self.allocate_command_buffer() {
            Ok(cb) => cb,
            Err(err) => {
                // SAFETY: never used by the GPU.
                unsafe {
                    dev.destroy_buffer(buffer, None);
                    dev.free_memory(memory, None);
                }
                return Err(err);
            }
        };

        // SAFETY: freshly allocated command buffer; all handles are valid.
        let recorded: Result<(), vk::Result> = unsafe {
            (|| {
                dev.begin_command_buffer(
                    cb,
                    &vk::CommandBufferBeginInfo::default().flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT),
                )?;
                let copy_layout = match source {
                    CopySource::Foreign { first_use } => {
                        cmd_image_barrier(&dev, cb, readback_acquire_barrier(image, queue_family, first_use));
                        vk::ImageLayout::GENERAL
                    }
                    CopySource::Optimal => {
                        cmd_image_barrier(
                            &dev,
                            cb,
                            image_barrier(
                                image,
                                vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
                                vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
                                vk::QUEUE_FAMILY_IGNORED,
                                vk::QUEUE_FAMILY_IGNORED,
                                vk::PipelineStageFlags2::ALL_COMMANDS,
                                vk::AccessFlags2::MEMORY_READ | vk::AccessFlags2::MEMORY_WRITE,
                                vk::PipelineStageFlags2::TRANSFER,
                                vk::AccessFlags2::TRANSFER_READ,
                            ),
                        );
                        vk::ImageLayout::TRANSFER_SRC_OPTIMAL
                    }
                };
                let copy = vk::BufferImageCopy::default()
                    .buffer_offset(0)
                    .buffer_row_length(0)
                    .buffer_image_height(0)
                    .image_subresource(vk::ImageSubresourceLayers {
                        aspect_mask: vk::ImageAspectFlags::COLOR,
                        mip_level: 0,
                        base_array_layer: 0,
                        layer_count: 1,
                    })
                    .image_offset(vk::Offset3D {
                        x: region.loc.x,
                        y: region.loc.y,
                        z: 0,
                    })
                    .image_extent(vk::Extent3D {
                        width: region.size.w as u32,
                        height: region.size.h as u32,
                        depth: 1,
                    });
                dev.cmd_copy_image_to_buffer(cb, image, copy_layout, buffer, &[copy]);
                match source {
                    CopySource::Foreign { .. } => {
                        cmd_image_barrier(&dev, cb, texture_release_barrier(image, queue_family));
                    }
                    CopySource::Optimal => {
                        cmd_image_barrier(
                            &dev,
                            cb,
                            image_barrier(
                                image,
                                vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
                                vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
                                vk::QUEUE_FAMILY_IGNORED,
                                vk::QUEUE_FAMILY_IGNORED,
                                vk::PipelineStageFlags2::TRANSFER,
                                vk::AccessFlags2::TRANSFER_READ,
                                vk::PipelineStageFlags2::ALL_COMMANDS,
                                vk::AccessFlags2::MEMORY_READ,
                            ),
                        );
                    }
                }
                // Make the copy visible to the host.
                let host_barrier = vk::MemoryBarrier2::default()
                    .src_stage_mask(vk::PipelineStageFlags2::TRANSFER)
                    .src_access_mask(vk::AccessFlags2::TRANSFER_WRITE)
                    .dst_stage_mask(vk::PipelineStageFlags2::HOST)
                    .dst_access_mask(vk::AccessFlags2::HOST_READ);
                let barriers = [host_barrier];
                dev.cmd_pipeline_barrier2(cb, &vk::DependencyInfo::default().memory_barriers(&barriers));
                dev.end_command_buffer(cb)
            })()
        };

        let after_earlier = match source {
            CopySource::Foreign { .. } => FOREIGN_COPY_WAIT,
            // Ordered after earlier renders into it by its layout barriers alone.
            CopySource::Optimal => vk::PipelineStageFlags2::NONE,
        };
        let submitted = match recorded {
            Ok(()) => self.submit_after_earlier(&[cb], fence, after_earlier),
            Err(err) => Err(err.into()),
        };
        match submitted {
            Ok(value) => {
                self.retire_queue.push((value, Retire::CommandBuffer(cb)));
                Ok(VulkanTextureMapping {
                    device: self.device.clone(),
                    retire: self.retire_tx.clone(),
                    buffer,
                    memory,
                    size: region.size,
                    format,
                    bpp: entry.bpp,
                    value,
                    mapped: OnceCell::new(),
                })
            }
            Err(err) => {
                let value = self.last_submitted;
                self.retire_queue.push((value, Retire::CommandBuffer(cb)));
                self.retire_queue.push((value, Retire::Buffer { buffer, memory }));
                Err(err)
            }
        }
    }

    /// [`ExportMem::copy_texture`] with the copy submitted with `fence` (may be null).
    fn copy_texture_region(
        &mut self,
        texture: &VulkanTexture,
        region: Rectangle<i32, BufferCoord>,
        format: Fourcc,
        fence: vk::Fence,
    ) -> Result<VulkanTextureMapping, VulkanError> {
        let source = match texture.0.kind {
            TextureKind::Dmabuf => CopySource::Foreign {
                first_use: texture.0.first_use.load(Ordering::Acquire),
            },
            TextureKind::Uploaded | TextureKind::Offscreen => {
                // Neither uploaded nor rendered into yet: still in `UNDEFINED`.
                if !texture.is_initialized() {
                    return Err(VulkanError::Other("texture has no content yet".into()));
                }
                CopySource::Optimal
            }
        };
        let result = self.copy_image_region(
            texture.0.image,
            texture.0.size,
            texture.0.vk_format,
            source,
            region,
            format,
            fence,
        );
        if result.is_ok() && texture.0.kind == TextureKind::Dmabuf {
            texture.0.first_use.store(false, Ordering::Release);
        }
        result
    }

    /// Reads `region` of `texture` back like [`ExportMem::copy_texture`], without ever waiting
    /// on the CPU: the copy is submitted with a fence of its own, exported as a `sync_file`
    /// that becomes readable once the copy has completed. The caller watches that fd (in the
    /// event loop) and maps the copy when it is readable; [`ExportMem::map_texture`] then
    /// returns at once, because the fence signals from the same submit as the timeline value
    /// it waits for. Mapping earlier works too, but blocks until the copy is done.
    ///
    /// The copy is ordered after every frame submitted into the texture before it (by the
    /// texture's layout barriers, or for a dma-buf by a GPU wait for earlier submits), so a
    /// render into a staging texture can be read back right after it was submitted.
    ///
    /// `format` must have the texture's byte layout: nothing is converted. An `X` fourcc
    /// reads its `A` sibling (`Xrgb8888` from `Argb8888`, `Xbgr8888` from `Abgr8888`): the
    /// bytes are copied as they are, the texture's alpha ending up in the padding byte, which
    /// is what an shm buffer of either fourcc wants from a staging texture of the `A` one.
    pub fn copy_texture_async(
        &mut self,
        texture: &VulkanTexture,
        region: Rectangle<i32, BufferCoord>,
        format: Fourcc,
    ) -> Result<PendingReadback, VulkanError> {
        let fence = self.create_fence()?;
        let mapping = match self.copy_texture_region(texture, region, format, fence) {
            Ok(mapping) => mapping,
            Err(err) => {
                // Never submitted, or the submit failed: nothing will signal the fence.
                self.retire_queue.push((self.last_submitted, Retire::Fence(fence)));
                return Err(err);
            }
        };
        // Retired with the copy: a fence must not be destroyed while its submit is pending.
        self.retire_queue.push((mapping.value, Retire::Fence(fence)));
        let fence = self.export_fence(fence, mapping.value)?;
        Ok(PendingReadback { mapping, fence })
    }
}

impl VulkanTextureMapping {
    /// The timeline value of the copy's submit, which [`ExportMem::map_texture`] waits for.
    pub(super) fn timeline_value(&self) -> u64 {
        self.value
    }
}

impl ExportMem for VulkanRenderer {
    type TextureMapping = VulkanTextureMapping;

    fn copy_framebuffer(
        &mut self,
        target: &VulkanTarget<'_>,
        region: Rectangle<i32, BufferCoord>,
        format: Fourcc,
    ) -> Result<VulkanTextureMapping, VulkanError> {
        let image = match &target.backing {
            TargetBacking::Dmabuf { image, .. } => image,
            // An offscreen target is its texture: same image, same layouts.
            TargetBacking::Texture(texture) => return self.copy_texture(texture, region, format),
        };
        // The copy's acquire barrier performs the image's first layout transition; only once
        // it was actually recorded and submitted may later acquires start from `GENERAL`.
        let first_use = image.first_use.load(Ordering::Acquire);
        let result = self.copy_image_region(
            image.image,
            image.size,
            image.vk_format,
            CopySource::Foreign { first_use },
            region,
            format,
            vk::Fence::null(),
        );
        if result.is_ok() {
            image.first_use.store(false, Ordering::Release);
        }
        result
    }

    fn copy_texture(
        &mut self,
        texture: &VulkanTexture,
        region: Rectangle<i32, BufferCoord>,
        format: Fourcc,
    ) -> Result<VulkanTextureMapping, VulkanError> {
        self.copy_texture_region(texture, region, format, vk::Fence::null())
    }

    fn can_read_texture(&mut self, _texture: &VulkanTexture) -> Result<bool, VulkanError> {
        Ok(true)
    }

    fn map_texture<'a>(&mut self, mapping: &'a VulkanTextureMapping) -> Result<&'a [u8], VulkanError> {
        self.wait_timeline(mapping.value)?;
        let len = mapping.byte_len();
        if let Some(ptr) = mapping.mapped.get() {
            // SAFETY: mapped host-coherent memory of `len` bytes, valid while the mapping lives.
            return Ok(unsafe { std::slice::from_raw_parts(*ptr, len) });
        }
        // SAFETY: host-visible memory of at least `len` bytes; the copy has completed.
        let ptr = unsafe {
            self.device
                .device
                .map_memory(mapping.memory, 0, len as vk::DeviceSize, vk::MemoryMapFlags::empty())
        }
        .map_err(|err| VulkanError::Mapping(format!("vkMapMemory failed: {err:?}")))?
        .cast::<u8>()
        .cast_const();
        let ptr = *mapping.mapped.get_or_init(|| ptr);
        // SAFETY: as above.
        Ok(unsafe { std::slice::from_raw_parts(ptr, len) })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_dma_buf_readback_acquires_after_its_wait_for_earlier_submits() {
        let image = vk::Image::null();
        for first_use in [true, false] {
            let readback = readback_acquire_barrier(image, 0, first_use);
            let frame = texture_acquire_barrier(image, 0, first_use);
            // The wait's second scope and the acquire's first scope overlap: the ownership
            // transfer happens after everything submitted before the copy, a frame's release
            // of the same image included.
            assert!(readback.src_stage_mask.intersects(FOREIGN_COPY_WAIT));
            // The copy itself runs in the stages that wait, after the acquire.
            assert!(readback.dst_stage_mask.contains(FOREIGN_COPY_WAIT));
            assert!(readback.dst_access_mask.contains(vk::AccessFlags2::TRANSFER_READ));
            // Otherwise the same transfer as a frame's: from the foreign queue family into
            // `GENERAL`, out of `UNDEFINED` only the first time.
            assert_eq!(readback.old_layout, frame.old_layout);
            assert_eq!(readback.new_layout, vk::ImageLayout::GENERAL);
            assert_eq!(readback.src_queue_family_index, vk::QUEUE_FAMILY_FOREIGN_EXT);
            assert_eq!(readback.dst_queue_family_index, 0);
        }
    }
}
