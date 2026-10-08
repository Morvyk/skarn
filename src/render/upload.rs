//! Host-to-GPU uploads (`ImportMem` / `ImportMemWl`).
//!
//! Uploads are recorded into a pending "upload batch" command buffer that is submitted right
//! before the next frame (or before a readback). Every upload copies the affected rows into a
//! freshly allocated host-visible staging buffer, then `vkCmdCopyBufferToImage`s them with the
//! appropriate layout transitions. Staging buffers are retired once the batch has executed.
//!
//! `wl_shm` textures are cached per surface and per renderer context in the surface's
//! `data_map`, exactly like Smithay's GL renderer does, so subsequent commits only upload the
//! damaged rectangles.

use std::collections::HashMap;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};

use ash::vk;
use smithay::backend::allocator::Fourcc;
use smithay::backend::renderer::{ContextId, ImportMem, ImportMemWl, Texture};
use smithay::reexports::wayland_server::protocol::{wl_buffer, wl_shm};
use smithay::utils::{Buffer as BufferCoord, Rectangle, Size};
use smithay::wayland::compositor::SurfaceData;
use smithay::wayland::shm::{fourcc_to_shm_format, shm_format_to_fourcc, with_buffer_contents};

use super::device::memory_flags;
use super::format::{self, component_mapping, FormatEntry, UPLOAD_USAGE};
use super::frame::{cmd_image_barrier, image_barrier, COLOR_RANGE};
use super::texture::{Retire, TextureInner, TextureKind, VulkanTexture};
use super::{VulkanError, VulkanRenderer};

/// Uploads recorded since the last submit.
pub(super) struct UploadBatch {
    /// The command buffer in the recording state.
    pub cb: vk::CommandBuffer,
    /// Staging buffers referenced by `cb`.
    pub staging: Vec<(vk::Buffer, vk::DeviceMemory)>,
    /// Textures written by `cb`, kept alive until it is submitted.
    pub textures: Vec<VulkanTexture>,
    /// The bytes copied into `staging` so far: the batch is submitted before the next frame, so
    /// this is what the frame being prepared has copied ([`VulkanRenderer::pending_upload_bytes`]).
    pub bytes: usize,
    /// The staging chunks ([`StagingChunk`]) the batch has bytes in, by index in the renderer's.
    pub chunks: Vec<usize>,
}

/// How much staging memory a chunk holds, and how many chunks there can be: uploads of up to a
/// chunk are copied into persistently mapped memory, bigger ones (a 4K wallpaper) get a buffer of
/// their own, as before.
const STAGING_CHUNK: usize = 8 << 20;
const MAX_STAGING_CHUNKS: usize = 8;

/// A mapped pointer, which only the renderer's thread uses.
struct Mapped(*mut u8);

// SAFETY: the pointer is only dereferenced by the owner of the renderer, under `&mut`.
unsafe impl Send for Mapped {}

/// A buffer of host-visible memory that stays mapped, from which the uploads of a batch take their
/// staging bytes in turn, instead of every upload creating, mapping and freeing a buffer and its
/// memory (each a call into the driver that costs tens of microseconds). A chunk goes back to use
/// once the GPU has completed the submit that read from it.
pub(super) struct StagingChunk {
    buffer: vk::Buffer,
    memory: vk::DeviceMemory,
    ptr: Mapped,
    /// Bytes handed out since the chunk was last reset.
    used: usize,
    /// The timeline value of the submit that reads the chunk: `u64::MAX` while its batch is
    /// recording, 0 when it never was used.
    busy_until: u64,
}

impl StagingChunk {
    /// Destroys the chunk. The device must be idle.
    pub(super) unsafe fn destroy(self, device: &ash::Device) {
        device.destroy_buffer(self.buffer, None);
        device.free_memory(self.memory, None);
    }
}

/// Per-surface cache of the texture backing a `wl_shm` buffer, keyed by renderer context.
type ShmTextureCache = Mutex<HashMap<ContextId<VulkanTexture>, VulkanTexture>>;

/// The memory upload staging buffers are allocated from: the first host-visible, host-coherent
/// type, which on discrete GPUs is uncached, write-combined system memory. The CPU only writes
/// staging buffers, front to back, which write-combining makes fast, and the GPU reads them
/// without the snooping cached memory costs. Readbacks, which the CPU reads, want cached memory
/// instead (`export::READBACK_MEMORY`).
pub(super) const STAGING_MEMORY: [vk::MemoryPropertyFlags; 1] = [memory_flags(&[
    vk::MemoryPropertyFlags::HOST_VISIBLE,
    vk::MemoryPropertyFlags::HOST_COHERENT,
])];

/// A buffer in host-visible memory ([`VulkanRenderer::create_host_buffer`]).
pub(super) struct HostBuffer {
    pub buffer: vk::Buffer,
    pub memory: vk::DeviceMemory,
    /// The size of `memory`, which may exceed the buffer's.
    pub allocation: vk::DeviceSize,
    /// The properties of the memory type `memory` was allocated from.
    pub flags: vk::MemoryPropertyFlags,
}

impl VulkanRenderer {
    /// The format table entry for an uploadable fourcc.
    pub(super) fn upload_format(&self, fourcc: Fourcc) -> Result<FormatEntry, VulkanError> {
        format::format_entry(fourcc)
            .filter(|_| self.formats.mem_formats.contains(&fourcc))
            .ok_or(VulkanError::UnsupportedFormat(fourcc))
    }

    /// The recording upload command buffer, started on demand: one an earlier batch used and the
    /// GPU has finished with, else a new one.
    fn upload_command_buffer(&mut self) -> Result<vk::CommandBuffer, VulkanError> {
        if let Some(batch) = &self.upload {
            return Ok(batch.cb);
        }
        let completed = if self.upload_cbs.is_empty() { 0 } else { self.completed_value()? };
        let reusable = self.upload_cbs.iter().position(|&(_, value)| value <= completed);
        let begin = vk::CommandBufferBeginInfo::default().flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT);
        let cb = match reusable {
            Some(index) => {
                let (cb, _) = self.upload_cbs.swap_remove(index);
                // SAFETY: the submit that used it has completed (the timeline passed its value).
                let reset = unsafe { self.device.device.reset_command_buffer(cb, vk::CommandBufferResetFlags::empty()) };
                if let Err(err) = reset {
                    self.retire_queue.push((self.last_submitted, Retire::CommandBuffer(cb)));
                    return Err(err.into());
                }
                cb
            }
            None => self.allocate_command_buffer()?,
        };
        // SAFETY: `cb` is a primary command buffer in the initial state.
        if let Err(err) = unsafe { self.device.device.begin_command_buffer(cb, &begin) } {
            self.retire_queue.push((self.last_submitted, Retire::CommandBuffer(cb)));
            return Err(err.into());
        }
        self.upload = Some(UploadBatch {
            cb,
            staging: Vec::new(),
            textures: Vec::new(),
            bytes: 0,
            chunks: Vec::new(),
        });
        Ok(cb)
    }

    /// `bytes` of mapped staging memory for the batch being recorded: the buffer, the offset in it
    /// and the pointer to write through. `None` when the upload is too big for a chunk or all of
    /// them are busy (the caller makes a buffer of its own).
    fn staging_alloc(&mut self, bytes: usize) -> Result<Option<(vk::Buffer, usize, *mut u8)>, VulkanError> {
        if bytes == 0 || bytes > STAGING_CHUNK {
            return Ok(None);
        }
        let align = (self.device.limits.optimal_buffer_copy_offset_alignment as usize).max(16);
        let round = |n: usize| n.div_ceil(align) * align;
        let batch = self.upload.as_ref().expect("a batch is recording");
        // A chunk the batch already writes to.
        for &index in batch.chunks.iter().rev() {
            let chunk = &mut self.staging[index];
            let start = round(chunk.used);
            if start + bytes <= STAGING_CHUNK {
                chunk.used = start + bytes;
                // SAFETY: `start + bytes` is inside the chunk's mapping.
                return Ok(Some((chunk.buffer, start, unsafe { chunk.ptr.0.add(start) })));
            }
        }
        // One the GPU has finished with, or a new one.
        let completed = self.completed_value()?;
        let index = match self.staging.iter().position(|chunk| chunk.busy_until <= completed) {
            Some(index) => index,
            None if self.staging.len() < MAX_STAGING_CHUNKS => {
                let chunk = self.create_staging_chunk()?;
                self.staging.push(chunk);
                self.staging.len() - 1
            }
            None => return Ok(None),
        };
        let chunk = &mut self.staging[index];
        chunk.used = bytes;
        chunk.busy_until = u64::MAX;
        let (buffer, ptr) = (chunk.buffer, chunk.ptr.0);
        self.upload.as_mut().expect("a batch is recording").chunks.push(index);
        Ok(Some((buffer, 0, ptr)))
    }

    fn create_staging_chunk(&self) -> Result<StagingChunk, VulkanError> {
        let HostBuffer { buffer, memory, .. } = self.create_host_buffer(
            STAGING_CHUNK as vk::DeviceSize,
            vk::BufferUsageFlags::TRANSFER_SRC,
            &STAGING_MEMORY,
        )?;
        let dev = &self.device.device;
        // SAFETY: host-visible memory of at least `STAGING_CHUNK` bytes, mapped for good.
        match unsafe { dev.map_memory(memory, 0, STAGING_CHUNK as vk::DeviceSize, vk::MemoryMapFlags::empty()) } {
            Ok(ptr) => Ok(StagingChunk {
                buffer,
                memory,
                ptr: Mapped(ptr.cast::<u8>()),
                used: 0,
                busy_until: 0,
            }),
            Err(err) => {
                // SAFETY: never used.
                unsafe {
                    dev.destroy_buffer(buffer, None);
                    dev.free_memory(memory, None);
                }
                Err(err.into())
            }
        }
    }

    /// Submits the pending upload batch, if any.
    pub(super) fn flush_uploads(&mut self) -> Result<(), VulkanError> {
        let Some(batch) = self.upload.take() else {
            return Ok(());
        };
        // SAFETY: `batch.cb` is in the recording state.
        let ended = unsafe { self.device.device.end_command_buffer(batch.cb) };
        let submitted = match ended {
            Ok(()) => self.submit(&[batch.cb], vk::Fence::null()),
            Err(err) => Err(err.into()),
        };
        let value = match submitted {
            Ok(value) => value,
            Err(err) => {
                // Nothing reached the GPU: retire everything after the last successful submit.
                let value = self.last_submitted;
                self.retire_queue.push((value, Retire::CommandBuffer(batch.cb)));
                for &chunk in &batch.chunks {
                    self.staging[chunk].busy_until = value;
                }
                for (buffer, memory) in batch.staging {
                    self.retire_queue.push((value, Retire::Buffer { buffer, memory }));
                }
                drop(batch.textures);
                return Err(err);
            }
        };
        // The command buffer is recorded afresh by a later batch once the GPU is done with it.
        self.upload_cbs.push((batch.cb, value));
        for &chunk in &batch.chunks {
            self.staging[chunk].busy_until = value;
        }
        for (buffer, memory) in batch.staging {
            self.retire_queue.push((value, Retire::Buffer { buffer, memory }));
        }
        // Dropping the clones routes the textures' objects through the retire channel with a
        // value of at least `value`.
        drop(batch.textures);
        Ok(())
    }

    /// Creates a buffer usable as a transfer source or destination in host-visible memory of the
    /// first of `preferences` the device has (each must include `HOST_VISIBLE`).
    pub(super) fn create_host_buffer(
        &self,
        size: vk::DeviceSize,
        usage: vk::BufferUsageFlags,
        preferences: &[vk::MemoryPropertyFlags],
    ) -> Result<HostBuffer, VulkanError> {
        let dev = &self.device.device;
        let info = vk::BufferCreateInfo::default()
            .size(size)
            .usage(usage)
            .sharing_mode(vk::SharingMode::EXCLUSIVE);
        // SAFETY: valid create info; the buffer is destroyed on every error path.
        unsafe {
            let buffer = dev.create_buffer(&info, None)?;
            self.device.note_created();
            let reqs = dev.get_buffer_memory_requirements(buffer);
            let Some((memory_type, flags)) = self
                .device
                .find_preferred_memory_type(reqs.memory_type_bits, preferences)
            else {
                dev.destroy_buffer(buffer, None);
                return Err(VulkanError::NoMemoryType);
            };
            let alloc = vk::MemoryAllocateInfo::default()
                .allocation_size(reqs.size)
                .memory_type_index(memory_type);
            let memory = match dev.allocate_memory(&alloc, None) {
                Ok(memory) => memory,
                Err(err) => {
                    dev.destroy_buffer(buffer, None);
                    return Err(err.into());
                }
            };
            if let Err(err) = dev.bind_buffer_memory(buffer, memory, 0) {
                dev.destroy_buffer(buffer, None);
                dev.free_memory(memory, None);
                return Err(err.into());
            }
            Ok(HostBuffer {
                buffer,
                memory,
                allocation: reqs.size,
                flags,
            })
        }
    }

    /// Creates an empty optimal-tiling texture owned by our queue.
    pub(super) fn create_upload_texture(
        &self,
        entry: FormatEntry,
        size: Size<i32, BufferCoord>,
        y_inverted: bool,
    ) -> Result<VulkanTexture, VulkanError> {
        if size.w <= 0 || size.h <= 0 {
            return Err(VulkanError::Other(format!("invalid texture size {size:?}")));
        }
        let max = self.device.limits.max_image_dimension2_d;
        if size.w as u32 > max || size.h as u32 > max {
            return Err(VulkanError::Other(format!("texture size {size:?} exceeds the device limit {max}")));
        }
        let dev = &self.device.device;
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
            .usage(UPLOAD_USAGE)
            .sharing_mode(vk::SharingMode::EXCLUSIVE)
            .initial_layout(vk::ImageLayout::UNDEFINED);
        // SAFETY: valid create info; every object is destroyed on the error paths.
        unsafe {
            let image = dev.create_image(&info, None)?;
            self.device.note_created();
            let reqs = dev.get_image_memory_requirements(image);
            let Some(memory_type) = self
                .device
                .find_memory_type(reqs.memory_type_bits, vk::MemoryPropertyFlags::DEVICE_LOCAL)
                .or_else(|| self.device.find_memory_type(reqs.memory_type_bits, vk::MemoryPropertyFlags::empty()))
            else {
                dev.destroy_image(image, None);
                return Err(VulkanError::NoMemoryType);
            };
            let alloc = vk::MemoryAllocateInfo::default()
                .allocation_size(reqs.size)
                .memory_type_index(memory_type);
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
                .components(component_mapping(entry.has_alpha))
                .subresource_range(COLOR_RANGE);
            let view = match dev.create_image_view(&view_info, None) {
                Ok(view) => view,
                Err(err) => {
                    dev.destroy_image(image, None);
                    dev.free_memory(memory, None);
                    return Err(err.into());
                }
            };
            Ok(VulkanTexture(Arc::new(TextureInner {
                device: self.device.clone(),
                retire: self.retire_tx.clone(),
                image,
                memory,
                view,
                vk_format: entry.vk,
                fourcc: entry.fourcc,
                has_alpha: entry.has_alpha,
                y_inverted,
                size,
                bpp: entry.bpp,
                kind: TextureKind::Uploaded,
                initialized: AtomicBool::new(false),
                first_use: AtomicBool::new(false),
            })))
        }
    }

    /// Records the upload of `rects` (texture coordinates) from a pixel source with the given
    /// row stride into `texture`.
    ///
    /// # Safety
    /// `src` must be readable for every byte of every rectangle (`y * src_stride + x * bpp`)
    /// for the duration of the call.
    pub(super) unsafe fn upload_rects(
        &mut self,
        texture: &VulkanTexture,
        src: *const u8,
        src_stride: usize,
        rects: &[Rectangle<i32, BufferCoord>],
    ) -> Result<(), VulkanError> {
        if texture.0.kind != TextureKind::Uploaded {
            // Dma-buf and offscreen textures get their pixels from their buffer or a render.
            return Err(VulkanError::Other(
                "cannot upload into this texture: only uploaded textures accept uploads".into(),
            ));
        }
        let size = texture.size();
        let bpp = texture.0.bpp;
        let full = Rectangle::from_size(size);
        // Damage rectangles routinely overlap (several commits since the last import);
        // overlapping destination regions in one copy command are invalid, so keep only the
        // parts of each rectangle not already covered by an earlier one.
        let rects: Vec<Rectangle<i32, BufferCoord>> = rects
            .iter()
            .filter_map(|r| r.intersection(full))
            .filter(|r| r.size.w > 0 && r.size.h > 0)
            .fold(Vec::new(), |mut acc: Vec<Rectangle<i32, BufferCoord>>, r| {
                let pieces = Rectangle::subtract_rects_many_in_place(vec![r], acc.iter().copied());
                acc.extend(pieces.into_iter().filter(|p| p.size.w > 0 && p.size.h > 0));
                acc
            });
        let total: usize = rects
            .iter()
            .map(|r| r.size.w as usize * r.size.h as usize * bpp)
            .sum();
        let first_upload = !texture.mark_initialized();
        if rects.is_empty() && !first_upload {
            return Ok(());
        }

        let dev = self.device.device.clone();
        let cb = self.upload_command_buffer()?;
        // (buffer, offset of the first byte, the memory of a buffer of its own) of the bytes to copy.
        let mut staging: Option<(vk::Buffer, usize, Option<vk::DeviceMemory>)> = None;
        if total > 0 {
            let (buffer, base, mapped, memory) = match self.staging_alloc(total)? {
                Some((buffer, base, mapped)) => (buffer, base, mapped, None),
                None => {
                    let HostBuffer { buffer, memory, .. } = self.create_host_buffer(
                        total as vk::DeviceSize,
                        vk::BufferUsageFlags::TRANSFER_SRC,
                        &STAGING_MEMORY,
                    )?;
                    // SAFETY: host-visible memory of `total` bytes; unmapped before use by the GPU.
                    match dev.map_memory(memory, 0, total as vk::DeviceSize, vk::MemoryMapFlags::empty()) {
                        Ok(ptr) => (buffer, 0, ptr.cast::<u8>(), Some(memory)),
                        Err(err) => {
                            dev.destroy_buffer(buffer, None);
                            dev.free_memory(memory, None);
                            return Err(err.into());
                        }
                    }
                }
            };
            let mut offset = 0usize;
            for rect in &rects {
                let row_bytes = rect.size.w as usize * bpp;
                for row in 0..rect.size.h as usize {
                    let src_row = src.add((rect.loc.y as usize + row) * src_stride + rect.loc.x as usize * bpp);
                    std::ptr::copy_nonoverlapping(src_row, mapped.add(offset), row_bytes);
                    offset += row_bytes;
                }
            }
            if let Some(memory) = memory {
                dev.unmap_memory(memory);
            }
            staging = Some((buffer, base, memory));
        }

        let image = texture.0.image;
        let (old_layout, src_stage, src_access) = if first_upload {
            (vk::ImageLayout::UNDEFINED, vk::PipelineStageFlags2::NONE, vk::AccessFlags2::NONE)
        } else {
            (
                vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
                vk::PipelineStageFlags2::ALL_COMMANDS,
                vk::AccessFlags2::MEMORY_READ | vk::AccessFlags2::MEMORY_WRITE,
            )
        };
        cmd_image_barrier(
            &dev,
            cb,
            image_barrier(
                image,
                old_layout,
                vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                vk::QUEUE_FAMILY_IGNORED,
                vk::QUEUE_FAMILY_IGNORED,
                src_stage,
                src_access,
                vk::PipelineStageFlags2::TRANSFER,
                vk::AccessFlags2::TRANSFER_WRITE,
            ),
        );
        if let Some((buffer, base, _)) = staging {
            let mut offset = base as u64;
            let regions: Vec<vk::BufferImageCopy> = rects
                .iter()
                .map(|rect| {
                    let region = vk::BufferImageCopy::default()
                        .buffer_offset(offset)
                        .buffer_row_length(0)
                        .buffer_image_height(0)
                        .image_subresource(vk::ImageSubresourceLayers {
                            aspect_mask: vk::ImageAspectFlags::COLOR,
                            mip_level: 0,
                            base_array_layer: 0,
                            layer_count: 1,
                        })
                        .image_offset(vk::Offset3D {
                            x: rect.loc.x,
                            y: rect.loc.y,
                            z: 0,
                        })
                        .image_extent(vk::Extent3D {
                            width: rect.size.w as u32,
                            height: rect.size.h as u32,
                            depth: 1,
                        });
                    offset += (rect.size.w as usize * rect.size.h as usize * bpp) as u64;
                    region
                })
                .collect();
            dev.cmd_copy_buffer_to_image(cb, buffer, image, vk::ImageLayout::TRANSFER_DST_OPTIMAL, &regions);
        }
        cmd_image_barrier(
            &dev,
            cb,
            image_barrier(
                image,
                vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
                vk::QUEUE_FAMILY_IGNORED,
                vk::QUEUE_FAMILY_IGNORED,
                vk::PipelineStageFlags2::TRANSFER,
                vk::AccessFlags2::TRANSFER_WRITE,
                vk::PipelineStageFlags2::ALL_COMMANDS,
                vk::AccessFlags2::MEMORY_READ,
            ),
        );

        let batch = self.upload.as_mut().expect("upload batch exists after upload_command_buffer");
        if let Some((buffer, _, Some(memory))) = staging {
            batch.staging.push((buffer, memory));
        }
        batch.bytes += total;
        batch.textures.push(texture.clone());
        Ok(())
    }

    /// The bytes of pixels copied for upload since the last frame was submitted: the upload
    /// batch goes to the GPU right before the next frame, so a caller that spreads a large
    /// upload over frames (the kit's image store, 02 §5.2) keeps this under its budget.
    pub fn pending_upload_bytes(&self) -> usize {
        self.upload.as_ref().map_or(0, |batch| batch.bytes)
    }

    /// Submits the uploads recorded so far without waiting for them. A frame submits them
    /// first anyway; this is for a frame that renders nothing (no damage) while a large upload
    /// goes on band by band, whose next band would otherwise wait for a frame that renders.
    pub fn submit_uploads(&mut self) -> Result<(), VulkanError> {
        self.flush_uploads()
    }

    /// An empty texture of `size` pixels in `format`, to be filled with
    /// [`VulkanRenderer::update_memory_rows`] (02 §5.2): `import_memory` copies every row into a
    /// staging buffer at once, which for a 4K wallpaper is 33 MB on the calling thread in one
    /// frame. Its contents are undefined until every row was written: the caller draws it only
    /// then.
    pub fn create_memory_texture(
        &mut self,
        format: Fourcc,
        size: Size<i32, BufferCoord>,
    ) -> Result<VulkanTexture, VulkanError> {
        let entry = self.upload_format(format)?;
        self.create_upload_texture(entry, size, false)
    }

    /// Uploads rows `rows` of `texture` from `data`, the whole image with rows `stride` bytes
    /// apart (a stride wider than the texture's rows is allowed: the helpers' images may pad
    /// them). The first call on a texture made by [`VulkanRenderer::create_memory_texture`]
    /// initialises it; later calls keep what earlier ones wrote.
    pub fn update_memory_rows(
        &mut self,
        texture: &VulkanTexture,
        data: &[u8],
        stride: usize,
        rows: std::ops::Range<i32>,
    ) -> Result<(), VulkanError> {
        if texture.0.kind != TextureKind::Uploaded {
            return Err(VulkanError::Other(
                "update_memory_rows: only uploaded textures accept uploads".into(),
            ));
        }
        let size = texture.size();
        let row_bytes = size.w as usize * texture.0.bpp;
        let (start, end) = (rows.start.clamp(0, size.h), rows.end.clamp(0, size.h));
        if stride < row_bytes {
            return Err(VulkanError::Other(format!(
                "update_memory_rows: stride {stride} is shorter than a row ({row_bytes} bytes)"
            )));
        }
        if end <= start {
            return Ok(());
        }
        let needed = (end as usize - 1) * stride + row_bytes;
        if data.len() < needed {
            return Err(VulkanError::UnexpectedSize {
                expected: needed,
                actual: data.len(),
            });
        }
        let band = Rectangle::new((0, start).into(), (size.w, end - start).into());
        // SAFETY: `data` covers every byte of rows `start..end` at `stride` (checked above), and
        // `upload_rects` reads nothing outside `band`.
        unsafe { self.upload_rects(texture, data.as_ptr(), stride, &[band]) }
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
        let entry = self.upload_format(format)?;
        if size.w <= 0 || size.h <= 0 {
            return Err(VulkanError::Other(format!("invalid texture size {size:?}")));
        }
        let expected = size.w as usize * size.h as usize * entry.bpp;
        if data.len() < expected {
            return Err(VulkanError::UnexpectedSize {
                expected,
                actual: data.len(),
            });
        }
        let texture = self.create_upload_texture(entry, size, flipped)?;
        // SAFETY: `data` covers `size.w * size.h * bpp` bytes with a tight stride.
        unsafe {
            self.upload_rects(
                &texture,
                data.as_ptr(),
                size.w as usize * entry.bpp,
                &[Rectangle::from_size(size)],
            )?;
        }
        Ok(texture)
    }

    fn update_memory(
        &mut self,
        texture: &VulkanTexture,
        data: &[u8],
        region: Rectangle<i32, BufferCoord>,
    ) -> Result<(), VulkanError> {
        if texture.0.kind != TextureKind::Uploaded {
            return Err(VulkanError::Other("update_memory: only uploaded textures accept uploads".into()));
        }
        let size = texture.size();
        let bpp = texture.0.bpp;
        let expected = size.w as usize * size.h as usize * bpp;
        if data.len() < expected {
            return Err(VulkanError::UnexpectedSize {
                expected,
                actual: data.len(),
            });
        }
        // SAFETY: `data` is the full texture-sized image (tight stride); `upload_rects` clamps
        // `region` into the texture bounds.
        unsafe { self.upload_rects(texture, data.as_ptr(), size.w as usize * bpp, &[region]) }
    }

    fn mem_formats(&self) -> Box<dyn Iterator<Item = Fourcc>> {
        Box::new(self.formats.mem_formats.clone().into_iter())
    }
}

impl ImportMemWl for VulkanRenderer {
    fn import_shm_buffer(
        &mut self,
        buffer: &wl_buffer::WlBuffer,
        surface: Option<&SurfaceData>,
        damage: &[Rectangle<i32, BufferCoord>],
    ) -> Result<VulkanTexture, VulkanError> {
        let cache: Option<&ShmTextureCache> =
            surface.map(|surface| surface.data_map.get_or_insert_threadsafe(ShmTextureCache::default));
        let id = self.context_id.clone();

        with_buffer_contents(buffer, |ptr, len, data| -> Result<VulkanTexture, VulkanError> {
            let fourcc = shm_format_to_fourcc(data.format).ok_or(VulkanError::UnsupportedShmFormat(data.format))?;
            let entry = self.upload_format(fourcc)?;
            let (width, height, stride, offset) = (data.width, data.height, data.stride, data.offset);
            if width <= 0 || height <= 0 || offset < 0 || stride < 0 || (stride as usize) < width as usize * entry.bpp {
                return Err(VulkanError::Other(format!(
                    "invalid shm buffer geometry {width}x{height} stride {stride} offset {offset}"
                )));
            }
            let needed = offset as usize + (height as usize - 1) * stride as usize + width as usize * entry.bpp;
            if needed > len {
                return Err(VulkanError::UnexpectedSize {
                    expected: needed,
                    actual: len,
                });
            }
            let size: Size<i32, BufferCoord> = Size::from((width, height));

            let existing = cache
                .and_then(|cache| cache.lock().unwrap_or_else(|e| e.into_inner()).get(&id).cloned())
                .filter(|texture| texture.size() == size && texture.0.fourcc == fourcc);
            let (texture, upload_full) = match existing {
                Some(texture) => (texture, false),
                None => (self.create_upload_texture(entry, size, false)?, true),
            };

            let full = [Rectangle::from_size(size)];
            let rects: &[Rectangle<i32, BufferCoord>] = if upload_full || damage.is_empty() {
                &full
            } else {
                damage
            };
            // SAFETY: the pool memory is valid for `len` bytes while the closure runs and the
            // geometry was validated against `len` above; rects are clamped by `upload_rects`.
            unsafe {
                self.upload_rects(&texture, ptr.add(offset as usize), stride as usize, rects)?;
            }
            if let Some(cache) = cache {
                cache
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .insert(id.clone(), texture.clone());
            }
            Ok(texture)
        })?
    }

    fn shm_formats(&self) -> Box<dyn Iterator<Item = wl_shm::Format>> {
        let formats: Vec<wl_shm::Format> = format::SHM_FOURCCS
            .iter()
            .filter(|fourcc| self.formats.mem_formats.contains(fourcc))
            .filter_map(|fourcc| fourcc_to_shm_format(*fourcc))
            .collect();
        Box::new(formats.into_iter())
    }
}
