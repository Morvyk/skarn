//! `skarn --test-renderer`: exercises the renderer without KMS.
//!
//! Allocates GBM buffers on a render node, imports them as render targets, draws clears,
//! solid rectangles and textured quads, waits on the exported sync_file, reads the pixels
//! back through `ExportMem` and checks them. Also proves zero-copy rendering by CPU-mapping a
//! linear buffer, exercises the dma-buf texture path, partial texture updates and content
//! preservation across frames (buffer age), rounded clips and the drop shadow against a CPU model
//! of its shader. The HDR section renders into an FP16 PQ/BT.2020
//! target and checks the shader conversion against the CPU reference in
//! [`crate::color::math`], the bit-exact passthrough of PQ sources and PQ content on an SDR
//! target. The offscreen section renders into textures (`Offscreen`/`Bind<VulkanTexture>`),
//! samples them into a dma-buf without waiting in between, redraws part of one and reads
//! texture targets back. The roll-off section draws PQ content into 8-bit sRGB through the
//! screenshot's "white stays white" curve and through the clip, against the CPU reference.
//! The asynchronous readback section reads a texture back right behind
//! a slow frame into it and watches the returned `sync_file`, checks the byte order of every
//! shm fourcc, checks that readbacks go to memory the CPU caches and times reading a whole 4K
//! frame back. The last section renders 32 frames back to back behind a slow one, so
//! the frame slot ring has to grow instead of stalling the CPU, and checks every frame's
//! pixels. The blur section runs the backdrop blur's chain against the CPU reference in
//! [`super::blur::reference`], its composite against the look, the colour working state round trip
//! and eight chains behind a slow frame, and times a 4K chain. Exits non-zero on any mismatch.

use std::error::Error;
use std::fmt::Display;
use std::io;
use std::os::fd::{AsFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use ash::vk;
use rustix::event::Timespec;
use smithay::backend::allocator::{
    dmabuf::{AsDmabuf, Dmabuf, DmabufMappingMode, DmabufSyncFlags},
    gbm::{GbmAllocator, GbmBufferFlags, GbmDevice},
    Allocator, Buffer as _, Fourcc, Modifier,
};
use smithay::backend::drm::{DrmDeviceFd, DrmNode};
use smithay::backend::renderer::element::texture::TextureRenderBuffer;
use smithay::backend::renderer::sync::SyncPoint;
use smithay::backend::renderer::{
    Bind, Color32F, ExportMem, Frame, ImportDma, ImportMem, ImportMemWl, Offscreen, Renderer, Texture, TextureFilter,
};
use smithay::utils::{Buffer as BufferCoord, DeviceFd, Physical, Rectangle, Size, Transform};

use super::blur::{self, reference, BlurImages, BlurLook, BlurPlan};
use super::{
    shadow_coverage, CornerClip, PendingReadback, ShadowParams, VulkanError, VulkanFrame, VulkanRenderer, VulkanTarget,
    VulkanTexture, MAX_FRAME_SLOTS,
};
use crate::color::{math, HdrToSdr, ImageDescription, Luminance, OutputColorState, SdrTransfer, TransferFunction};

const WIDTH: i32 = 256;
const HEIGHT: i32 = 128;

/// Collects PASS/FAIL results.
#[derive(Default)]
struct Report {
    passed: usize,
    failed: usize,
}

impl Report {
    fn check(&mut self, name: &str, ok: bool, detail: impl Display) {
        if ok {
            self.passed += 1;
            println!("PASS  {name}: {detail}");
        } else {
            self.failed += 1;
            println!("FAIL  {name}: {detail}");
        }
    }

    /// Compares a BGRA/RGBA pixel against an expectation with a per-channel tolerance.
    fn pixel(&mut self, name: &str, actual: [u8; 4], expected: [u8; 4], tolerance: u8) {
        let ok = pixel_matches(actual, expected, tolerance);
        self.check(name, ok, format!("got {actual:?}, expected {expected:?} (tolerance {tolerance})"));
    }

    /// Compares a float RGBA pixel (decoded FP16) against an expectation per channel.
    fn pixel_f32(&mut self, name: &str, actual: [f32; 4], expected: [f32; 4], tolerance: f32) {
        let ok = actual
            .iter()
            .zip(expected.iter())
            .all(|(a, e)| (a - e).abs() <= tolerance);
        self.check(
            name,
            ok,
            format!("got {actual:.4?}, expected {expected:.4?} (tolerance {tolerance})"),
        );
    }
}

/// Whether every channel of `actual` is within `tolerance` of `expected`.
fn pixel_matches(actual: [u8; 4], expected: [u8; 4], tolerance: u8) -> bool {
    actual
        .iter()
        .zip(expected.iter())
        .all(|(a, e)| a.abs_diff(*e) <= tolerance)
}

/// Converts an `f32` to IEEE 754 binary16 bits (round to nearest, ties to even).
fn f32_to_f16(value: f32) -> u16 {
    let bits = value.to_bits();
    let sign = ((bits >> 16) & 0x8000) as u16;
    let abs = bits & 0x7fff_ffff;
    if abs >= 0x7f80_0000 {
        // Infinity, or a NaN (kept quiet with a non-zero payload).
        return if abs > 0x7f80_0000 { sign | 0x7e00 } else { sign | 0x7c00 };
    }
    if abs >= 0x477f_f000 {
        // 65520 and above round to infinity (65504 is the largest finite half).
        return sign | 0x7c00;
    }
    if abs >= 0x3880_0000 {
        // Normal half: rebias the exponent (127 -> 15) and round the 13 dropped mantissa bits.
        let v = abs - 0x3800_0000;
        let half = v >> 13;
        let rem = v & 0x1fff;
        let round_up = rem > 0x1000 || (rem == 0x1000 && half & 1 == 1);
        return sign | (half + u32::from(round_up)) as u16;
    }
    if abs < 0x3300_0000 {
        // Below half the smallest subnormal (2^-25): rounds to zero.
        return sign;
    }
    // Subnormal half: value = m * 2^-24 with m in 1..=1023 (a carry into 0x400 is the
    // smallest normal, which is correct).
    let exp = (abs >> 23) as i32;
    let mant = (abs & 0x7f_ffff) | 0x80_0000;
    let shift = (126 - exp) as u32;
    let m = mant >> shift;
    let rem = mant & ((1u32 << shift) - 1);
    let halfway = 1u32 << (shift - 1);
    let round_up = rem > halfway || (rem == halfway && m & 1 == 1);
    sign | (m + u32::from(round_up)) as u16
}

/// Converts IEEE 754 binary16 bits to an `f32` (exact).
fn f16_to_f32(half: u16) -> f32 {
    let sign = u32::from(half & 0x8000) << 16;
    let exp = u32::from((half >> 10) & 0x1f);
    let mant = u32::from(half & 0x3ff);
    let bits = match exp {
        0 if mant == 0 => sign,
        // Subnormal: mant * 2^-24, exactly representable in f32.
        0 => (mant as f32 * (1.0 / 16_777_216.0)).to_bits() | sign,
        0x1f => sign | 0x7f80_0000 | (mant << 13),
        _ => sign | ((exp + 112) << 23) | (mant << 13),
    };
    f32::from_bits(bits)
}

pub(super) fn default_render_node() -> Option<PathBuf> {
    let default = PathBuf::from("/dev/dri/renderD128");
    if default.exists() {
        return Some(default);
    }
    let mut nodes: Vec<PathBuf> = std::fs::read_dir("/dev/dri")
        .ok()?
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.path())
        .filter(|path| {
            path.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("renderD"))
        })
        .collect();
    nodes.sort();
    nodes.into_iter().next()
}

fn full_rect(size: Size<i32, Physical>) -> Rectangle<i32, Physical> {
    Rectangle::from_size(size)
}

fn rect(x: i32, y: i32, w: i32, h: i32) -> Rectangle<i32, Physical> {
    Rectangle::new((x, y).into(), (w, h).into())
}

fn buffer_rect(w: f64, h: f64) -> Rectangle<f64, BufferCoord> {
    Rectangle::from_size((w, h).into())
}

/// Copies the whole target back to the CPU (tightly packed rows, 4 bytes per pixel).
fn readback(renderer: &mut VulkanRenderer, target: &VulkanTarget<'_>) -> Result<Vec<u8>, VulkanError> {
    let size: Size<i32, BufferCoord> = target.size();
    let mapping = renderer.copy_framebuffer(target, Rectangle::from_size(size), Fourcc::Argb8888)?;
    let data = renderer.map_texture(&mapping)?;
    Ok(data.to_vec())
}

fn pixel(data: &[u8], x: i32, y: i32) -> [u8; 4] {
    pixel_in(data, WIDTH, x, y)
}

/// A pixel of a 4-byte-per-pixel readback whose rows are `width` pixels long.
fn pixel_in(data: &[u8], width: i32, x: i32, y: i32) -> [u8; 4] {
    let offset = ((y * width + x) * 4) as usize;
    let mut px = [0u8; 4];
    px.copy_from_slice(&data[offset..offset + 4]);
    px
}

/// Copies the whole FP16 target back to the CPU (raw `Abgr16161616f` bytes, 8 per pixel).
fn readback_f16(renderer: &mut VulkanRenderer, target: &VulkanTarget<'_>) -> Result<Vec<u8>, VulkanError> {
    let size: Size<i32, BufferCoord> = target.size();
    let mapping = renderer.copy_framebuffer(target, Rectangle::from_size(size), Fourcc::Abgr16161616f)?;
    let data = renderer.map_texture(&mapping)?;
    Ok(data.to_vec())
}

/// The raw half-float bits (R, G, B, A) of a pixel of an `Abgr16161616f` readback.
fn pixel_bits_f16(data: &[u8], x: i32, y: i32) -> [u16; 4] {
    let offset = ((y * WIDTH + x) * 8) as usize;
    let mut px = [0u16; 4];
    for (i, channel) in px.iter_mut().enumerate() {
        *channel = u16::from_le_bytes([data[offset + i * 2], data[offset + i * 2 + 1]]);
    }
    px
}

/// A pixel of an `Abgr16161616f` readback decoded to floats (R, G, B, A).
fn pixel_f16(data: &[u8], x: i32, y: i32) -> [f32; 4] {
    pixel_bits_f16(data, x, y).map(f16_to_f32)
}

/// Encodes float RGBA pixels as `Abgr16161616f` bytes, returning the bytes and the bits.
fn encode_f16(pixels: &[[f32; 4]]) -> (Vec<u8>, Vec<[u16; 4]>) {
    let mut bytes = Vec::with_capacity(pixels.len() * 8);
    let mut bits = Vec::with_capacity(pixels.len());
    for px in pixels {
        let half = px.map(f32_to_f16);
        for h in half {
            bytes.extend_from_slice(&h.to_le_bytes());
        }
        bits.push(half);
    }
    (bytes, bits)
}

/// Converts a float colour to the BGRA bytes of an Argb8888 pixel.
fn bgra(r: f32, g: f32, b: f32, a: f32) -> [u8; 4] {
    let to_u8 = |v: f32| (v.clamp(0.0, 1.0) * 255.0).round() as u8;
    [to_u8(b), to_u8(g), to_u8(r), to_u8(a)]
}

/// Premultiplied source-over blending, as the pipelines do it in the target's encoding.
fn blend_over(src: [f32; 4], dst: [f32; 4]) -> [f32; 4] {
    let mut out = src;
    for (o, d) in out.iter_mut().zip(dst) {
        *o += d * (1.0 - src[3]);
    }
    out
}

const CLEAR: Color32F = Color32F::new(0.1, 0.2, 0.3, 1.0);
const RED: Color32F = Color32F::new(1.0, 0.0, 0.0, 1.0);
const GREEN: Color32F = Color32F::new(0.0, 1.0, 0.0, 1.0);
const BLUE: Color32F = Color32F::new(0.0, 0.0, 1.0, 1.0);
const WHITE: Color32F = Color32F::new(1.0, 1.0, 1.0, 1.0);
/// A translucent grey (premultiplied), for blending through the solid pipeline.
const HALF_GREY: Color32F = Color32F::new(0.25, 0.25, 0.25, 0.5);

/// Runs the self test. `node` is a DRM node path (defaults to the first render node).
pub fn run(node: Option<&str>) -> Result<(), Box<dyn Error>> {
    let path = match node {
        Some(node) => PathBuf::from(node),
        None => default_render_node().ok_or("no /dev/dri/renderD* node found")?,
    };
    println!("renderer self test on {}", path.display());

    let file = std::fs::OpenOptions::new().read(true).write(true).open(&path)?;
    let drm_fd = DrmDeviceFd::new(DeviceFd::from(OwnedFd::from(file)));
    let gbm = GbmDevice::new(drm_fd.clone())?;
    println!("gbm backend: {}", gbm.backend_name());

    let mut renderer = create_renderer(&path)?;
    println!(
        "device: {} (render node {:?})",
        renderer.device_name(),
        renderer.render_node()
    );
    print_formats(&renderer);

    let mut report = Report::default();
    let size: Size<i32, Physical> = Size::from((WIDTH, HEIGHT));
    renderer.downscale_filter(TextureFilter::Nearest)?;
    renderer.upscale_filter(TextureFilter::Nearest)?;

    // ---- textures used across the tests -------------------------------------------------
    // 4x4 checkerboard, Abgr8888 (memory order R, G, B, A): red / green.
    let mut checker = Vec::with_capacity(4 * 4 * 4);
    for y in 0..4 {
        for x in 0..4 {
            let red = (x + y) % 2 == 0;
            checker.extend_from_slice(if red { &[255, 0, 0, 255] } else { &[0, 255, 0, 255] });
        }
    }
    let checker_tex = renderer.import_memory(&checker, Fourcc::Abgr8888, Size::from((4, 4)), false)?;
    let white_tex = renderer.import_memory(&[255u8; 2 * 2 * 4], Fourcc::Abgr8888, Size::from((2, 2)), false)?;

    // ---- (1) scanout-capable buffer: clear + solid + textures + blending ------------------
    let render_modifiers: Vec<Modifier> = renderer
        .render_formats()
        .iter()
        .filter(|f| f.code == Fourcc::Argb8888)
        .map(|f| f.modifier)
        .collect();
    println!("scanout buffer modifiers offered to GBM: {render_modifiers:?}");
    let mut scanout_alloc = GbmAllocator::new(gbm.clone(), GbmBufferFlags::RENDERING | GbmBufferFlags::SCANOUT);
    let scanout_bo = scanout_alloc.create_buffer(WIDTH as u32, HEIGHT as u32, Fourcc::Argb8888, &render_modifiers)?;
    let mut scanout: Dmabuf = scanout_bo.export()?;
    println!(
        "scanout buffer: {}x{} {:?} modifier {:?} (0x{:016x}) planes {} strides {:?}",
        scanout.width(),
        scanout.height(),
        scanout.format().code,
        scanout.format().modifier,
        u64::from(scanout.format().modifier),
        scanout.num_planes(),
        scanout.strides().collect::<Vec<_>>()
    );

    let frame1_sync: Option<smithay::backend::renderer::sync::SyncPoint>;
    let frame1 = {
        let mut target = renderer.bind(&mut scanout)?;
        let sync = {
            let mut frame = renderer.render(&mut target, size, Transform::Normal)?;
            frame.clear(CLEAR, &[full_rect(size)])?;
            frame.draw_solid(rect(10, 10, 20, 20), &[rect(0, 0, 20, 20)], RED)?;
            frame.render_texture_from_to(
                &checker_tex,
                buffer_rect(4.0, 4.0),
                rect(40, 40, 32, 32),
                &[rect(0, 0, 32, 32)],
                &[],
                Transform::Normal,
                1.0,
            )?;
            frame.render_texture_from_to(
                &white_tex,
                buffer_rect(2.0, 2.0),
                rect(100, 10, 10, 10),
                &[rect(0, 0, 10, 10)],
                &[],
                Transform::Normal,
                0.5,
            )?;
            frame.finish()?
        };
        report.check("frame 1 sync point is exportable", sync.is_exportable(), format!("{sync:?}"));
        let exported = sync.export();
        report.check("frame 1 sync point exports a sync_file", exported.is_some(), format!("{exported:?}"));
        let waited = sync.wait();
        report.check("frame 1 sync point wait", waited.is_ok(), format!("{waited:?}"));
        report.check("frame 1 sync point signalled after wait", sync_is_signaled(&sync), "");
        frame1_sync = Some(sync);
        readback(&mut renderer, &target)?
    };
    report.pixel("frame 1 clear colour at (0,0)", pixel(&frame1, 0, 0), bgra(0.1, 0.2, 0.3, 1.0), 2);
    report.pixel("frame 1 clear colour at (255,127)", pixel(&frame1, 255, 127), bgra(0.1, 0.2, 0.3, 1.0), 2);
    report.pixel("frame 1 solid red at (15,15)", pixel(&frame1, 15, 15), bgra(1.0, 0.0, 0.0, 1.0), 0);
    report.pixel("frame 1 solid red edge at (29,29)", pixel(&frame1, 29, 29), bgra(1.0, 0.0, 0.0, 1.0), 0);
    report.pixel("frame 1 outside solid at (30,30)", pixel(&frame1, 30, 30), bgra(0.1, 0.2, 0.3, 1.0), 2);
    report.pixel("frame 1 checker texel (0,0) red at (41,41)", pixel(&frame1, 41, 41), bgra(1.0, 0.0, 0.0, 1.0), 0);
    report.pixel("frame 1 checker texel (1,0) green at (49,41)", pixel(&frame1, 49, 41), bgra(0.0, 1.0, 0.0, 1.0), 0);
    report.pixel("frame 1 checker texel (0,1) green at (41,49)", pixel(&frame1, 41, 49), bgra(0.0, 1.0, 0.0, 1.0), 0);
    report.pixel("frame 1 checker texel (3,3) red at (71,71)", pixel(&frame1, 71, 71), bgra(1.0, 0.0, 0.0, 1.0), 0);
    report.pixel("frame 1 outside checker at (72,72)", pixel(&frame1, 72, 72), bgra(0.1, 0.2, 0.3, 1.0), 2);
    report.pixel(
        "frame 1 premultiplied blend (white, alpha 0.5) at (105,15)",
        pixel(&frame1, 105, 15),
        bgra(0.55, 0.6, 0.65, 1.0),
        2,
    );

    // ---- (2) zero-copy proof: linear buffer rendered on the GPU, read through mmap -------
    let mut linear_alloc = GbmAllocator::new(gbm.clone(), GbmBufferFlags::CURSOR | GbmBufferFlags::WRITE);
    let linear_bo = linear_alloc.create_buffer(WIDTH as u32, HEIGHT as u32, Fourcc::Argb8888, &[Modifier::Linear])?;
    let mut linear: Dmabuf = linear_bo.export()?;
    println!(
        "linear buffer: modifier {:?} strides {:?}",
        linear.format().modifier,
        linear.strides().collect::<Vec<_>>()
    );
    {
        let mut target = renderer.bind(&mut linear)?;
        let sync = {
            let mut frame = renderer.render(&mut target, size, Transform::Normal)?;
            frame.clear(GREEN, &[full_rect(size)])?;
            frame.finish()?
        };
        report.check("frame 2 sync point wait", sync.wait().is_ok(), "");
    }
    {
        if let Err(err) = linear.sync_plane(0, DmabufSyncFlags::START | DmabufSyncFlags::READ) {
            println!("note: DMA_BUF_IOCTL_SYNC start failed: {err}");
        }
        let mapping = linear.map_plane(0, DmabufMappingMode::READ)?;
        let stride = linear.strides().next().unwrap_or(0) as usize;
        let offset = 5 * stride + 5 * 4;
        let px = if mapping.length() >= offset + 4 {
            // SAFETY: the mapping covers the plane from its offset to the end of the buffer
            // and `offset + 4 <= length` was just checked.
            let bytes = unsafe { std::slice::from_raw_parts(mapping.ptr().cast::<u8>().add(offset), 4) };
            [bytes[0], bytes[1], bytes[2], bytes[3]]
        } else {
            [0; 4]
        };
        if let Err(err) = linear.sync_plane(0, DmabufSyncFlags::END | DmabufSyncFlags::READ) {
            println!("note: DMA_BUF_IOCTL_SYNC end failed: {err}");
        }
        report.pixel("zero-copy: CPU-mapped linear bo pixel (5,5) is green", px, bgra(0.0, 1.0, 0.0, 1.0), 0);
    }

    // ---- (3) dma-buf texture path: sample the scanout buffer into the linear one ---------
    let scanout_tex = renderer.import_dmabuf(&scanout, None)?;
    let frame3 = {
        let mut target = renderer.bind(&mut linear)?;
        let sync = {
            let mut frame = renderer.render(&mut target, size, Transform::Flipped180)?;
            frame.render_texture_from_to(
                &scanout_tex,
                buffer_rect(WIDTH as f64, HEIGHT as f64),
                full_rect(size),
                &[full_rect(size)],
                &[],
                Transform::Normal,
                1.0,
            )?;
            frame.finish()?
        };
        report.check("frame 3 sync point wait", sync.wait().is_ok(), "");
        readback(&mut renderer, &target)?
    };
    // Flipped180 mirrors the output vertically: output row y lands in framebuffer row H-1-y.
    report.pixel("frame 3 (Flipped180) red at (15,112)", pixel(&frame3, 15, HEIGHT - 1 - 15), bgra(1.0, 0.0, 0.0, 1.0), 0);
    report.pixel("frame 3 (Flipped180) clear colour at (0,127)", pixel(&frame3, 0, HEIGHT - 1), bgra(0.1, 0.2, 0.3, 1.0), 2);
    report.pixel("frame 3 (Flipped180) checker red at (41,86)", pixel(&frame3, 41, HEIGHT - 1 - 41), bgra(1.0, 0.0, 0.0, 1.0), 0);
    report.pixel("frame 3 (Flipped180) checker green at (49,86)", pixel(&frame3, 49, HEIGHT - 1 - 41), bgra(0.0, 1.0, 0.0, 1.0), 0);
    report.pixel("frame 3 (Flipped180) green (frame 2) not at (15,15)", pixel(&frame3, 15, 15), bgra(0.1, 0.2, 0.3, 1.0), 2);

    // ---- (4) update_memory: partial update of the checkerboard --------------------------
    let mut blue = Vec::with_capacity(4 * 4 * 4);
    for _ in 0..16 {
        blue.extend_from_slice(&[0, 0, 255, 255]);
    }
    renderer.update_memory(&checker_tex, &blue, Rectangle::new((2, 2).into(), (2, 2).into()))?;
    let frame4 = {
        let mut target = renderer.bind(&mut scanout)?;
        let sync = {
            let mut frame = renderer.render(&mut target, size, Transform::Normal)?;
            frame.render_texture_from_to(
                &checker_tex,
                buffer_rect(4.0, 4.0),
                rect(40, 40, 32, 32),
                &[rect(0, 0, 32, 32)],
                &[],
                Transform::Normal,
                1.0,
            )?;
            frame.finish()?
        };
        report.check("frame 4 sync point wait", sync.wait().is_ok(), "");
        readback(&mut renderer, &target)?
    };
    report.pixel("frame 4 untouched texel (0,0) red at (41,41)", pixel(&frame4, 41, 41), bgra(1.0, 0.0, 0.0, 1.0), 0);
    report.pixel("frame 4 untouched texel (1,0) green at (49,41)", pixel(&frame4, 49, 41), bgra(0.0, 1.0, 0.0, 1.0), 0);
    report.pixel("frame 4 updated texel (2,2) blue at (57,57)", pixel(&frame4, 57, 57), bgra(0.0, 0.0, 1.0, 1.0), 0);
    report.pixel("frame 4 updated texel (3,3) blue at (71,71)", pixel(&frame4, 71, 71), bgra(0.0, 0.0, 1.0, 1.0), 0);
    report.pixel("frame 4 untouched texel (3,1) red at (71,49)", pixel(&frame4, 71, 49), bgra(1.0, 0.0, 0.0, 1.0), 0);
    report.pixel("frame 4 untouched texel (2,1) green at (57,49)", pixel(&frame4, 57, 49), bgra(0.0, 1.0, 0.0, 1.0), 0);

    // ---- (5) cache + buffer age: a second frame only touches a small rectangle -----------
    let frame5 = {
        let mut target = renderer.bind(&mut scanout)?;
        let sync = {
            let mut frame = renderer.render(&mut target, size, Transform::Normal)?;
            if let Some(previous) = frame1_sync.as_ref() {
                // Exercises the sync_file -> VkSemaphore import path of `Frame::wait`.
                frame.wait(previous)?;
            }
            frame.draw_solid(rect(200, 100, 10, 10), &[rect(0, 0, 10, 10)], WHITE)?;
            frame.finish()?
        };
        report.check("frame 5 sync point wait", sync.wait().is_ok(), "");
        readback(&mut renderer, &target)?
    };
    report.pixel("frame 5 new white rect at (205,105)", pixel(&frame5, 205, 105), bgra(1.0, 1.0, 1.0, 1.0), 0);
    report.pixel("frame 5 preserved clear colour at (0,0)", pixel(&frame5, 0, 0), bgra(0.1, 0.2, 0.3, 1.0), 2);
    report.pixel("frame 5 preserved red at (15,15)", pixel(&frame5, 15, 15), bgra(1.0, 0.0, 0.0, 1.0), 0);
    report.pixel("frame 5 preserved blue texel at (71,71)", pixel(&frame5, 71, 71), bgra(0.0, 0.0, 1.0, 1.0), 0);
    report.pixel("frame 5 preserved blend at (105,15)", pixel(&frame5, 105, 15), bgra(0.55, 0.6, 0.65, 1.0), 2);

    // ---- (6) debug tint, bottom-up memory import, rotated output ------------------------
    // Rows: red on top, green below; `flipped = true` declares the data bottom-up, so the
    // texture must show green on top.
    let two_rows = renderer.import_memory(&[255, 0, 0, 255, 0, 255, 0, 255], Fourcc::Abgr8888, Size::from((1, 2)), true)?;
    let frame6 = {
        let mut target = renderer.bind(&mut linear)?;
        let sync = {
            renderer.set_debug_flags(smithay::backend::renderer::DebugFlags::TINT);
            let mut frame = renderer.render(&mut target, size, Transform::Normal)?;
            frame.clear(CLEAR, &[full_rect(size)])?;
            frame.render_texture_from_to(
                &white_tex,
                buffer_rect(2.0, 2.0),
                rect(10, 10, 10, 10),
                &[rect(0, 0, 10, 10)],
                &[],
                Transform::Normal,
                1.0,
            )?;
            frame.finish()?
        };
        renderer.set_debug_flags(smithay::backend::renderer::DebugFlags::empty());
        report.check("frame 6 sync point wait", sync.wait().is_ok(), "");
        let sync = {
            let mut frame = renderer.render(&mut target, size, Transform::Normal)?;
            frame.render_texture_from_to(
                &two_rows,
                buffer_rect(1.0, 2.0),
                rect(40, 10, 10, 20),
                &[rect(0, 0, 10, 20)],
                &[],
                Transform::Normal,
                1.0,
            )?;
            frame.finish()?
        };
        report.check("frame 7 sync point wait", sync.wait().is_ok(), "");
        // Output transform _90: the output space is 128x256; a rectangle at its top-left
        // corner must land where smithay's `Transform::transform_rect_in` says.
        let sync = {
            let mut frame = renderer.render(&mut target, size, Transform::_90)?;
            frame.draw_solid(rect(0, 0, 10, 10), &[rect(0, 0, 10, 10)], WHITE)?;
            frame.finish()?
        };
        report.check("frame 8 sync point wait", sync.wait().is_ok(), "");
        readback(&mut renderer, &target)?
    };
    report.pixel("frame 6 tinted white at (15,15)", pixel(&frame6, 15, 15), bgra(0.8, 1.0, 0.8, 1.0), 2);
    report.pixel("frame 7 flipped import: green on top at (45,15)", pixel(&frame6, 45, 15), bgra(0.0, 1.0, 0.0, 1.0), 0);
    report.pixel("frame 7 flipped import: red below at (45,25)", pixel(&frame6, 45, 25), bgra(1.0, 0.0, 0.0, 1.0), 0);
    {
        let rotated_space: Size<i32, Physical> = Size::from((HEIGHT, WIDTH));
        let expected = Transform::_90.transform_rect_in(rect(0, 0, 10, 10), &rotated_space);
        let (cx, cy) = (expected.loc.x + 5, expected.loc.y + 5);
        report.pixel(
            &format!("frame 8 (_90) white rect at ({cx},{cy}) per transform_rect_in {expected:?}"),
            pixel(&frame6, cx, cy),
            bgra(1.0, 1.0, 1.0, 1.0),
            0,
        );
        report.pixel("frame 8 (_90) untouched pixel at (5,5)", pixel(&frame6, 5, 5), bgra(0.1, 0.2, 0.3, 1.0), 2);
        report.pixel("frame 8 (_90) untouched pixel at (5,120)", pixel(&frame6, 5, 120), bgra(0.1, 0.2, 0.3, 1.0), 2);
    }

    // ---- (8b) rounded-corner clip -------------------------------------------------------
    // A solid and a texture are clipped to a rounded rectangle: the corner outside the arc is
    // cut away (the background shows), the inside is untouched, and the edge is antialiased.
    let rounded = {
        let mut target = renderer.bind(&mut scanout)?;
        let sync = {
            let mut frame = renderer.render(&mut target, size, Transform::Normal)?;
            frame.clear(CLEAR, &[full_rect(size)])?;
            // A 40x40 white square with a radius of 16 on every corner.
            frame.set_corner_clip(Some(CornerClip::uniform(rect(10, 10, 40, 40), 16.0)));
            frame.draw_solid(rect(10, 10, 40, 40), &[rect(0, 0, 40, 40)], WHITE)?;
            // Radii of zero must leave the draw alone.
            frame.set_corner_clip(Some(CornerClip::uniform(rect(60, 10, 40, 40), 0.0)));
            frame.draw_solid(rect(60, 10, 40, 40), &[rect(0, 0, 40, 40)], WHITE)?;
            // The clip lasts for one draw only.
            frame.draw_solid(rect(110, 10, 20, 20), &[rect(0, 0, 20, 20)], WHITE)?;
            // A texture clipped at its bottom corners only, drawn in two damage rectangles to
            // prove the clip does not depend on how the damage is split.
            frame.set_corner_clip(Some(CornerClip {
                rect: rect(10, 60, 32, 32),
                radii: [0.0, 0.0, 12.0, 12.0],
            }));
            frame.render_texture_from_to(
                &white_tex,
                buffer_rect(2.0, 2.0),
                rect(10, 60, 32, 32),
                &[rect(0, 0, 32, 16), rect(0, 16, 32, 16)],
                &[rect(0, 0, 32, 32)],
                Transform::Normal,
                1.0,
            )?;
            frame.finish()?
        };
        report.check("rounded frame sync point wait", sync.wait().is_ok(), "");
        readback(&mut renderer, &target)?
    };
    let background = bgra(0.1, 0.2, 0.3, 1.0);
    let white = bgra(1.0, 1.0, 1.0, 1.0);
    report.pixel("rounded solid: cut corner at (11,11)", pixel(&rounded, 11, 11), background, 2);
    report.pixel("rounded solid: cut corner at (48,48)", pixel(&rounded, 48, 48), background, 2);
    report.pixel("rounded solid: centre at (30,30)", pixel(&rounded, 30, 30), white, 0);
    report.pixel("rounded solid: mid-edge kept at (30,11)", pixel(&rounded, 30, 11), white, 0);
    report.pixel("rounded solid: inside the arc at (16,16)", pixel(&rounded, 16, 16), white, 0);
    // Somewhere in the corner square a pixel must be partially covered (blue channel between
    // the background's 76 and white's 255): the arc is antialiased, not a hard staircase.
    let partial = (10..27)
        .flat_map(|x| (10..27).map(move |y| (x, y)))
        .map(|(x, y)| pixel(&rounded, x, y)[0])
        .find(|blue| *blue > 90 && *blue < 240);
    report.check(
        "rounded solid: the corner arc is antialiased",
        partial.is_some(),
        format!("partially covered pixel: {partial:?}"),
    );
    report.pixel("zero radii: corner untouched at (61,11)", pixel(&rounded, 61, 11), white, 0);
    report.pixel("clip is per draw: corner at (111,11)", pixel(&rounded, 111, 11), white, 0);
    report.pixel("rounded texture: square top-left at (11,61)", pixel(&rounded, 11, 61), white, 0);
    report.pixel("rounded texture: cut bottom-left at (11,90)", pixel(&rounded, 11, 90), background, 2);
    report.pixel("rounded texture: cut bottom-right at (40,90)", pixel(&rounded, 40, 90), background, 2);
    report.pixel("rounded texture: centre at (26,76)", pixel(&rounded, 26, 76), white, 0);

    // ---- (8c) the drop shadow against the CPU model of its shader ------------------------
    shadow_checks(&mut renderer, &mut report, &mut scanout, size)?;

    // ---- (9) shm-style import formats and copy_texture ----------------------------------
    let shm_formats: Vec<_> = renderer.shm_formats().collect();
    report.check(
        "shm formats include Argb8888 and Xrgb8888",
        shm_formats.contains(&smithay::reexports::wayland_server::protocol::wl_shm::Format::Argb8888)
            && shm_formats.contains(&smithay::reexports::wayland_server::protocol::wl_shm::Format::Xrgb8888),
        format!("{shm_formats:?}"),
    );
    {
        let mapping = renderer.copy_texture(&checker_tex, Rectangle::from_size((4, 4).into()), Fourcc::Abgr8888)?;
        let data = renderer.map_texture(&mapping)?.to_vec();
        let texel = |x: usize, y: usize| {
            let o = (y * 4 + x) * 4;
            [data[o], data[o + 1], data[o + 2], data[o + 3]]
        };
        report.pixel("copy_texture texel (0,0) red (RGBA)", texel(0, 0), [255, 0, 0, 255], 0);
        report.pixel("copy_texture texel (3,3) blue (RGBA)", texel(3, 3), [0, 0, 255, 255], 0);
    }

    // ---- (9b) packed 10-bit source channel order, including alpha-less formats ----------
    ten_bit_channel_checks(&mut renderer, &mut report)?;

    // ---- (10) HDR: FP16 PQ/BT.2020 target, conversion, passthrough, PQ on SDR ------------
    let fp16_modifiers: Vec<Modifier> = renderer
        .render_formats()
        .iter()
        .filter(|f| f.code == Fourcc::Abgr16161616f)
        .map(|f| f.modifier)
        .collect();
    report.check(
        "render formats include Abgr16161616f",
        !fp16_modifiers.is_empty(),
        format!("{} modifier(s)", fp16_modifiers.len()),
    );
    report.check(
        "render formats include Xbgr16161616f",
        renderer.render_formats().iter().any(|f| f.code == Fourcc::Xbgr16161616f),
        "",
    );
    report.check(
        "mem formats include Abgr16161616f",
        renderer.mem_formats().any(|f| f == Fourcc::Abgr16161616f),
        "",
    );
    if fp16_modifiers.is_empty() {
        report.check("HDR checks", false, "skipped: no FP16 render format");
    } else {
        hdr_checks(
            &mut renderer,
            &mut report,
            &mut scanout_alloc,
            &fp16_modifiers,
            &checker_tex,
            &white_tex,
            &mut scanout,
            size,
        )?;
    }

    // ---- (11) offscreen textures: render, sample into a dma-buf, redraw part, read back ---
    offscreen_checks(&mut renderer, &mut report, &checker_tex, &mut scanout, size)?;

    // ---- (11b) the screenshot's roll-off: PQ into 8-bit sRGB against the CPU reference -----
    rolloff_checks(&mut renderer, &mut report)?;

    // ---- (12) asynchronous readback: sync_file behind a slow frame, shm byte orders, and the
    // memory readbacks go to, with a 4K readback timed ---------------------------------------
    async_readback_checks(&mut renderer, &mut report)?;
    readback_memory_checks(&mut renderer, &mut report)?;

    // ---- (13) growable frame-slot ring: 32 frames back to back behind a slow one ---------
    slot_ring_checks(&mut renderer, &mut report, &gbm, &checker_tex, size)?;

    // ---- (14) what a frame costs: the scissored area follows the damage, in SDR and in HDR --
    cost_checks(&mut renderer, &mut report, &checker_tex)?;

    // ---- (15) the backdrop blur: chain, composite and working state against the CPU reference --
    blur_checks(&mut renderer, &mut report, &path)?;

    brightness_checks(&mut renderer, &mut report)?;

    // Clean up so the renderer's cache pruning runs at least once with dead entries.
    drop(scanout_tex);
    renderer.cleanup_texture_cache()?;

    println!("{} checks passed, {} failed", report.passed, report.failed);
    if report.failed > 0 {
        return Err(format!("{} check(s) failed", report.failed).into());
    }
    Ok(())
}

/// What a frame costs (DMG.1): the renderer counts the pixels its scissors cover
/// ([`VulkanRenderer::take_stats`]), and a frame with one pixel of damage covers about one pixel
/// per layer drawn over it, not the target, whatever the output's colour state: there is no
/// full-target pass (no tone map, no encode, no copy) to add to it. A 4K target keeps the figure
/// honest: a stray full-target draw would show as 8 294 400.
fn cost_checks(
    renderer: &mut VulkanRenderer,
    report: &mut Report,
    checker_tex: &VulkanTexture,
) -> Result<(), Box<dyn Error>> {
    const W: i32 = 3840;
    const H: i32 = 2160;
    let size: Size<i32, Physical> = Size::from((W, H));
    for (name, format, state) in [
        ("SDR", Fourcc::Argb8888, OutputColorState::SDR),
        (
            "HDR",
            Fourcc::Abgr16161616f,
            OutputColorState::hdr(None, None, None, 203.0, SdrTransfer::Gamma22),
        ),
    ] {
        if !renderer.offscreen_formats().contains(&format) {
            report.check(&format!("frame cost, {name}"), true, "skipped: no such offscreen format");
            continue;
        }
        renderer.set_output_color(state);
        let mut target_texture = renderer.create_buffer(format, Size::from((W, H)))?;
        // The first frame fills the target, as any first frame does.
        {
            let mut target = renderer.bind(&mut target_texture)?;
            let mut frame = renderer.render(&mut target, size, Transform::Normal)?;
            frame.clear(CLEAR, &[full_rect(size)])?;
            frame.finish()?.wait()?;
        }
        let _ = renderer.take_stats();
        // One pixel of damage under a solid, a texture and the clear behind them.
        let sync = {
            let mut target = renderer.bind(&mut target_texture)?;
            let mut frame = renderer.render(&mut target, size, Transform::Normal)?;
            frame.clear(CLEAR, &[rect(1000, 500, 1, 1)])?;
            frame.draw_solid(rect(900, 400, 300, 300), &[rect(100, 100, 1, 1)], RED)?;
            frame.render_texture_from_to(
                checker_tex,
                buffer_rect(4.0, 4.0),
                rect(900, 400, 300, 300),
                &[rect(100, 100, 1, 1)],
                &[],
                Transform::Normal,
                1.0,
            )?;
            frame.finish()?
        };
        sync.wait()?;
        let stats = renderer.take_stats();
        let total = stats.total();
        report.check(
            &format!("{name}: a frame with one pixel of damage covers one pixel per layer"),
            stats.frames == 1 && total.draws == 3 && total.area == 3 && stats.clear.area == 1,
            format!("{stats:?}"),
        );
        // Rectangles of damage: exactly their area, whatever the element around them.
        {
            let mut target = renderer.bind(&mut target_texture)?;
            let mut frame = renderer.render(&mut target, size, Transform::Normal)?;
            frame.draw_solid(rect(0, 0, W, H), &[rect(10, 10, 40, 30), rect(200, 200, 8, 8)], RED)?;
            frame.finish()?.wait()?;
        }
        let stats = renderer.take_stats();
        report.check(
            &format!("{name}: two damage rectangles cover exactly their area"),
            stats.solid.draws == 2 && stats.solid.area == 40 * 30 + 64 && stats.total().area == stats.solid.area,
            format!("{stats:?}"),
        );
    }
    renderer.set_output_color(OutputColorState::SDR);
    Ok(())
}

/// The drop shadow (02 §6.2): a white shadow of a rounded box over the clear colour, read back
/// and compared with [`shadow_coverage`], the CPU model of `shaders/shadow.frag`, along a row and
/// a column through the box's centre (the Gaussian's centre, its edges and its far tail), at a
/// corner and past its reach. It is drawn in two damage rectangles with a corner clip left
/// pending, which must change nothing: the shader reads the clip's slots as its box, so a clip
/// that reached it would move the whole shadow into the top-left corner.
fn shadow_checks(
    renderer: &mut VulkanRenderer,
    report: &mut Report,
    scanout: &mut Dmabuf,
    size: Size<i32, Physical>,
) -> Result<(), Box<dyn Error>> {
    // An 80 x 40 box centred at (128, 64), corners of 10, blurred by σ = 6.
    let (bx, by, bw, bh, sigma) = (88, 44, 80, 40, 6.0);
    let shadow = ShadowParams {
        rect: rect(bx, by, bw, bh),
        radii: [10.0; 4],
        sigma,
        color: WHITE,
        hole: None,
    };
    let reach = ShadowParams::reach(sigma);
    let dst = rect(bx - reach, by - reach, bw + 2 * reach, bh + 2 * reach);
    let pixels = {
        let mut target = renderer.bind(scanout)?;
        let sync = {
            let mut frame = renderer.render(&mut target, size, Transform::Normal)?;
            frame.clear(CLEAR, &[full_rect(size)])?;
            frame.set_corner_clip(Some(CornerClip::uniform(rect(0, 0, 8, 8), 4.0)));
            let (w, h) = (dst.size.w, dst.size.h);
            frame.draw_shadow(dst, &[rect(0, 0, w, h / 2), rect(0, h / 2, w, h - h / 2)], &shadow);
            frame.finish()?
        };
        report.check("shadow frame sync point wait", sync.wait().is_ok(), "");
        readback(renderer, &target)?
    };
    // White over the clear colour, blended in the target's encoding by the coverage.
    let model = |x: i32, y: i32| {
        let box_ = [bx as f32, by as f32, bw as f32, bh as f32];
        let c = shadow_coverage((x as f32 + 0.5, y as f32 + 0.5), box_, [10.0; 4], sigma);
        let bg = CLEAR.components();
        let over = blend_over([c, c, c, c], bg);
        bgra(over[0], over[1], over[2], over[3])
    };
    let white = bgra(1.0, 1.0, 1.0, 1.0);
    let background = bgra(0.1, 0.2, 0.3, 1.0);
    report.pixel("shadow: the Gaussian's centre is the colour", pixel(&pixels, 128, 64), white, 1);
    report.pixel("shadow: the model's centre", pixel(&pixels, 128, 64), model(128, 64), 2);
    report.pixel("shadow: half covered on the left edge", pixel(&pixels, 88, 64), model(88, 64), 2);
    report.pixel("shadow: half covered on the top edge", pixel(&pixels, 128, 44), model(128, 44), 2);
    report.pixel("shadow: the tail 1σ out", pixel(&pixels, 81, 64), model(81, 64), 2);
    report.pixel("shadow: the corner", pixel(&pixels, 90, 46), model(90, 46), 2);
    report.pixel("shadow: the far tail 3σ out", pixel(&pixels, 70, 64), background, 1);
    report.pixel("shadow: nothing past its reach", pixel(&pixels, 60, 64), background, 2);
    // Every pixel of the row and the column through the centre, across both damage rectangles.
    let row = (dst.loc.x..dst.loc.x + dst.size.w).map(|x| (x, 64));
    let column = (dst.loc.y..dst.loc.y + dst.size.h).map(|y| (128, y));
    let worst = row
        .chain(column)
        .map(|(x, y)| {
            let (got, want) = (pixel(&pixels, x, y), model(x, y));
            let off = got.iter().zip(want).map(|(g, w)| g.abs_diff(w)).max().unwrap_or(0);
            (off, x, y, got, want)
        })
        .max_by_key(|(off, ..)| *off);
    report.check(
        "shadow: the row and the column through the centre follow the model",
        worst.is_some_and(|(off, ..)| off <= 2),
        format!("worst (difference, x, y, got, model): {worst:?}"),
    );
    Ok(())
}

/// The HDR checks: an FP16 PQ/BT.2020 render target with (a) SDR sources converted by the
/// shaders and compared with the CPU reference, (b) a PQ source passed through bit for bit,
/// (c) clamped, extended, luminance-scaled and HLG sources against the CPU reference, and
/// (e) a PQ source on the SDR target.
#[allow(clippy::too_many_arguments)]
fn hdr_checks(
    renderer: &mut VulkanRenderer,
    report: &mut Report,
    scanout_alloc: &mut GbmAllocator<DrmDeviceFd>,
    fp16_modifiers: &[Modifier],
    checker_tex: &VulkanTexture,
    white_tex: &VulkanTexture,
    scanout: &mut Dmabuf,
    size: Size<i32, Physical>,
) -> Result<(), Box<dyn Error>> {
    let hdr_state = OutputColorState::hdr(None, None, None, 203.0, SdrTransfer::Gamma22);
    let hdr_bo = scanout_alloc.create_buffer(WIDTH as u32, HEIGHT as u32, Fourcc::Abgr16161616f, fp16_modifiers)?;
    let mut hdr_buf: Dmabuf = hdr_bo.export()?;
    println!(
        "HDR buffer: {}x{} {:?} modifier {:?} (0x{:016x}) strides {:?}",
        hdr_buf.width(),
        hdr_buf.height(),
        hdr_buf.format().code,
        hdr_buf.format().modifier,
        u64::from(hdr_buf.format().modifier),
        hdr_buf.strides().collect::<Vec<_>>()
    );

    // The CPU reference for sRGB SDR content on this output.
    let sdr_conv = math::conversion(&ImageDescription::SDR_SRGB, &hdr_state);
    report.check(
        "sRGB -> PQ/BT.2020 conversion is not a passthrough",
        !sdr_conv.is_identity(),
        format!("src {:?} dst {:?}", sdr_conv.src_tf, sdr_conv.dst_tf),
    );
    let expect = |c: Color32F| math::convert_pixel(&sdr_conv, c.components());
    let pq_white = math::inverse_eotf(TransferFunction::Pq, 203.0 / 10000.0);
    let pq_white_px = [pq_white, pq_white, pq_white, 1.0];

    // (a) SDR sources (clear, solids, textures, blending) converted by the shaders.
    renderer.set_output_color(hdr_state);
    report.check(
        "renderer reports the HDR output colour state",
        renderer.output_color() == hdr_state,
        format!("{}", renderer.output_color().description),
    );
    let frame_a = {
        let mut target = renderer.bind(&mut hdr_buf)?;
        let sync = {
            let mut frame = renderer.render(&mut target, size, Transform::Normal)?;
            frame.clear(CLEAR, &[full_rect(size)])?;
            frame.draw_solid(rect(10, 10, 20, 20), &[rect(0, 0, 20, 20)], RED)?;
            frame.render_texture_from_to(
                checker_tex,
                buffer_rect(4.0, 4.0),
                rect(40, 40, 32, 32),
                &[rect(0, 0, 32, 32)],
                &[],
                Transform::Normal,
                1.0,
            )?;
            frame.render_texture_from_to(
                white_tex,
                buffer_rect(2.0, 2.0),
                rect(100, 10, 10, 10),
                &[rect(0, 0, 10, 10)],
                &[],
                Transform::Normal,
                1.0,
            )?;
            frame.render_texture_from_to(
                white_tex,
                buffer_rect(2.0, 2.0),
                rect(120, 10, 10, 10),
                &[rect(0, 0, 10, 10)],
                &[],
                Transform::Normal,
                0.5,
            )?;
            frame.draw_solid(rect(140, 10, 10, 10), &[rect(0, 0, 10, 10)], HALF_GREY)?;
            frame.finish()?
        };
        report.check("HDR frame A sync point wait", sync.wait().is_ok(), "");
        readback_f16(renderer, &target)?
    };
    let px = |x: i32, y: i32| pixel_f16(&frame_a, x, y);
    report.pixel_f32("HDR clear colour at (0,0) matches the CPU reference", px(0, 0), expect(CLEAR), 3e-3);
    report.pixel_f32("HDR clear colour at (255,127)", px(255, 127), expect(CLEAR), 3e-3);
    report.pixel_f32("HDR solid red at (15,15)", px(15, 15), expect(RED), 3e-3);
    report.pixel_f32("HDR outside solid at (30,30)", px(30, 30), expect(CLEAR), 3e-3);
    report.pixel_f32("HDR checker texel (0,0) red at (41,41)", px(41, 41), expect(RED), 3e-3);
    report.pixel_f32("HDR checker texel (1,0) green at (49,41)", px(49, 41), expect(GREEN), 3e-3);
    report.pixel_f32("HDR checker texel (3,3) blue at (71,71)", px(71, 71), expect(BLUE), 3e-3);
    report.pixel_f32("HDR outside checker at (72,72)", px(72, 72), expect(CLEAR), 3e-3);
    report.pixel_f32("HDR sRGB white at (105,15) is PQ(203 cd/m²)", px(105, 15), pq_white_px, 2e-3);
    // Blending happens in the target's (PQ) encoding: converted premultiplied source over
    // the converted clear colour.
    report.pixel_f32(
        "HDR premultiplied blend (white, alpha 0.5) at (125,15)",
        px(125, 15),
        blend_over(math::convert_pixel(&sdr_conv, [0.5, 0.5, 0.5, 0.5]), expect(CLEAR)),
        3e-3,
    );
    report.pixel_f32(
        "HDR translucent solid at (145,15)",
        px(145, 15),
        blend_over(expect(HALF_GREY), expect(CLEAR)),
        3e-3,
    );
    // The CPU cursor conversion agrees with what the shader rendered for the same white.
    let cursor = math::convert_argb8888(&[255, 255, 255, 255], &hdr_state);
    let rendered = (px(105, 15)[0] * 255.0).round() as u8;
    report.check(
        "convert_argb8888 of opaque white matches the rendered PQ white",
        cursor[3] == 255 && cursor[..3].iter().all(|c| c.abs_diff(rendered) <= 1),
        format!("cursor {cursor:?}, rendered {rendered}"),
    );

    // (b) A PQ/BT.2020 FP16 source on the PQ target is a bit-exact passthrough (through the
    // opaque and the blending pipeline), and the tag only applies to the next draw.
    let pq_values: Vec<[f32; 4]> = vec![
        [0.0, 0.0, 0.0, 1.0],
        [pq_white, pq_white, pq_white, 1.0],
        [1.0, 1.0, 1.0, 1.0],
        [0.1234, 0.5678, 0.9012, 1.0],
        [0.9999, 0.0001, 0.5, 1.0],
        [0.75, 0.25, 0.0, 1.0],
        [0.3333, 0.6667, 0.1, 1.0],
        [0.0625, 0.125, 0.25, 1.0],
        [0.5081, 0.5081, 0.5081, 1.0],
        [0.42, 0.42, 0.42, 1.0],
        [1.0, 0.0, 0.0, 1.0],
        [0.0, 1.0, 0.0, 1.0],
        [0.0, 0.0, 1.0, 1.0],
        [0.0007, 0.0007, 0.0007, 1.0],
        [0.8, 0.9, 0.95, 1.0],
        [0.2, 0.1, 0.05, 1.0],
    ];
    let (pq_bytes, pq_bits) = encode_f16(&pq_values);
    let pq_tex = renderer.import_memory(&pq_bytes, Fourcc::Abgr16161616f, Size::from((4, 4)), false)?;
    let frame_b = {
        let mut target = renderer.bind(&mut hdr_buf)?;
        let sync = {
            let mut frame = renderer.render(&mut target, size, Transform::Normal)?;
            frame.set_source_color(ImageDescription::HDR_PQ_BT2020);
            let tagged = frame.source_color();
            frame.render_texture_from_to(
                &pq_tex,
                buffer_rect(4.0, 4.0),
                rect(200, 60, 32, 32),
                &[rect(0, 0, 32, 32)],
                &[rect(0, 0, 32, 32)],
                Transform::Normal,
                1.0,
            )?;
            report.check(
                "source description applies to one draw and resets to sRGB SDR",
                tagged == ImageDescription::HDR_PQ_BT2020 && frame.source_color() == ImageDescription::SDR_SRGB,
                format!("before {tagged}, after {}", frame.source_color()),
            );
            frame.set_source_color(ImageDescription::HDR_PQ_BT2020);
            frame.render_texture_from_to(
                &pq_tex,
                buffer_rect(4.0, 4.0),
                rect(200, 20, 32, 32),
                &[rect(0, 0, 32, 32)],
                &[],
                Transform::Normal,
                1.0,
            )?;
            // Not tagged: treated as sRGB SDR again, i.e. converted.
            frame.render_texture_from_to(
                white_tex,
                buffer_rect(2.0, 2.0),
                rect(200, 100, 10, 10),
                &[rect(0, 0, 10, 10)],
                &[],
                Transform::Normal,
                1.0,
            )?;
            frame.finish()?
        };
        report.check("HDR frame B sync point wait", sync.wait().is_ok(), "");
        readback_f16(renderer, &target)?
    };
    for (name, origin_y) in [("opaque pipeline", 60), ("blending pipeline", 20)] {
        let mut exact = 0;
        let mut first_mismatch = String::new();
        for ty in 0..4 {
            for tx in 0..4 {
                let got = pixel_bits_f16(&frame_b, 200 + tx * 8 + 4, origin_y + ty * 8 + 4);
                let want = pq_bits[(ty * 4 + tx) as usize];
                if got == want {
                    exact += 1;
                } else if first_mismatch.is_empty() {
                    first_mismatch = format!("texel ({tx},{ty}): got {got:04x?}, expected {want:04x?}");
                }
            }
        }
        report.check(
            &format!("HDR PQ source passthrough is bit-exact ({name}, 16 texels)"),
            exact == 16,
            if exact == 16 {
                "all f16 bits equal".to_string()
            } else {
                format!("{exact}/16 exact; first mismatch {first_mismatch}")
            },
        );
    }
    report.pixel_f32(
        "HDR untagged draw after a tagged one is converted again at (205,105)",
        pixel_f16(&frame_b, 205, 105),
        pq_white_px,
        2e-3,
    );
    report.pixel_f32(
        "HDR frame A content preserved across frames at (15,15)",
        pixel_f16(&frame_b, 15, 15),
        expect(RED),
        3e-3,
    );

    // (c) Metadata-driven decodes, shader against the CPU reference: an untagged FP16
    // texture with values outside [0, 1] (clamped before the gamma 2.2 decode: brighter than
    // white is white, negative is black), the same texture tagged extended sRGB (piecewise
    // curve, no clamp) and tagged gamma 2.2 with max 400 / reference 80 cd/m² (scaled), and
    // an HLG source mastered for 4000 cd/m² (system gamma 1.45 instead of 1.2).
    let range_values: [[f32; 4]; 4] = [
        [1.5, 1.5, 1.5, 1.0],
        [-0.5, -0.5, -0.5, 1.0],
        [0.1, 0.1, 0.1, 1.0],
        [2.0, 2.0, 2.0, 1.0],
    ];
    let (range_bytes, _) = encode_f16(&range_values);
    let range_tex = renderer.import_memory(&range_bytes, Fourcc::Abgr16161616f, Size::from((2, 2)), false)?;
    let hlg_values: [[f32; 4]; 4] = [
        [0.75, 0.75, 0.75, 1.0],
        [0.5, 0.5, 0.5, 1.0],
        [0.75, 0.5, 0.25, 1.0],
        [1.0, 1.0, 1.0, 1.0],
    ];
    let (hlg_bytes, _) = encode_f16(&hlg_values);
    let hlg_tex = renderer.import_memory(&hlg_bytes, Fourcc::Abgr16161616f, Size::from((2, 2)), false)?;
    let ext_srgb = ImageDescription {
        transfer: TransferFunction::ExtSrgb,
        ..ImageDescription::SDR_SRGB
    };
    let bright_gamma22 = ImageDescription {
        transfer: TransferFunction::Gamma22,
        luminance: Luminance {
            min: 0.2,
            max: 400.0,
            reference_white: 80.0,
        },
        ..ImageDescription::SDR_SRGB
    };
    let hlg_4000 = ImageDescription {
        transfer: TransferFunction::Hlg,
        luminance: Luminance {
            max: 4000.0,
            ..Luminance::HLG
        },
        ..ImageDescription::HDR_PQ_BT2020
    };
    let ext_conv = math::conversion(&ext_srgb, &hdr_state);
    let bright_conv = math::conversion(&bright_gamma22, &hdr_state);
    let hlg_conv = math::conversion(&hlg_4000, &hdr_state);
    report.check(
        "untagged SDR clamps, extended sRGB does not (conversion flags)",
        sdr_conv.src_clamp && !ext_conv.src_clamp && ext_conv.src_tf == math::TfId::Srgb,
        format!("sdr {sdr_conv:?}, ext {ext_conv:?}"),
    );
    report.check(
        "HLG 4000 cd/m² conversion carries the BT.2100 system gamma",
        (hlg_conv.src_power - 1.4529).abs() < 1e-3 && hlg_conv.src_scale == 4000.0,
        format!("src_power {}, src_scale {}", hlg_conv.src_power, hlg_conv.src_scale),
    );
    let frame_c = {
        let mut target = renderer.bind(&mut hdr_buf)?;
        let sync = {
            let mut frame = renderer.render(&mut target, size, Transform::Normal)?;
            for (x, tag) in [(10, None), (40, Some(ext_srgb)), (70, Some(bright_gamma22))] {
                if let Some(tag) = tag {
                    frame.set_source_color(tag);
                }
                frame.render_texture_from_to(
                    &range_tex,
                    buffer_rect(2.0, 2.0),
                    rect(x, 100, 16, 16),
                    &[rect(0, 0, 16, 16)],
                    &[],
                    Transform::Normal,
                    1.0,
                )?;
            }
            frame.set_source_color(hlg_4000);
            frame.render_texture_from_to(
                &hlg_tex,
                buffer_rect(2.0, 2.0),
                rect(100, 100, 16, 16),
                &[rect(0, 0, 16, 16)],
                &[],
                Transform::Normal,
                1.0,
            )?;
            frame.finish()?
        };
        report.check("HDR frame C sync point wait", sync.wait().is_ok(), "");
        readback_f16(renderer, &target)?
    };
    let texel = |x0: i32, i: usize| pixel_f16(&frame_c, x0 + (i as i32 % 2) * 8 + 4, 100 + (i as i32 / 2) * 8 + 4);
    // Untagged: 1.5 is white, -0.5 is black, and every texel matches the CPU reference.
    report.pixel_f32(
        "untagged FP16 1.5 on the HDR target is clamped to PQ(203 cd/m²)",
        texel(10, 0),
        pq_white_px,
        2e-3,
    );
    report.pixel_f32(
        "untagged FP16 -0.5 on the HDR target is black",
        texel(10, 1),
        [0.0, 0.0, 0.0, 1.0],
        1e-3,
    );
    for (name, x0, conv) in [
        ("untagged (clamped gamma 2.2)", 10, &sdr_conv),
        ("extended sRGB", 40, &ext_conv),
        ("gamma 2.2 max 400 / ref 80", 70, &bright_conv),
    ] {
        for (i, value) in range_values.iter().enumerate() {
            report.pixel_f32(
                &format!("{name} texel {i} ({}) matches the CPU reference", value[0]),
                texel(x0, i),
                math::convert_pixel(conv, *value),
                3e-3,
            );
        }
    }
    report.check(
        "extended sRGB 2.0 renders brighter than white, 1.5 tagged bright gamma 2.2 too",
        texel(40, 3)[0] > pq_white + 0.05 && texel(70, 0)[0] > pq_white + 0.05,
        format!("ext {:?}, bright {:?}, white {pq_white}", texel(40, 3), texel(70, 0)),
    );
    for (i, value) in hlg_values.iter().enumerate() {
        report.pixel_f32(
            &format!("HLG 4000 cd/m² texel {i} ({:?}) matches the CPU reference", &value[..3]),
            texel(100, i),
            math::convert_pixel(&hlg_conv, *value),
            3e-3,
        );
    }
    // Same signal on a 1000 cd/m² HLG description decodes differently (the OOTF gamma).
    let mut hlg_1000 = hlg_4000;
    hlg_1000.luminance = Luminance::HLG;
    let nominal = math::convert_pixel(&math::conversion(&hlg_1000, &hdr_state), hlg_values[0]);
    report.check(
        "HLG 75% at 4000 cd/m² is brighter than at 1000 cd/m² and not 4x in PQ",
        texel(100, 0)[0] > nominal[0] + 0.02 && texel(100, 0)[0] < 0.95,
        format!("4000: {:?}, 1000: {nominal:?}", texel(100, 0)),
    );

    // (e) A PQ source on the SDR (Argb8888) target: reference white maps to white, brighter
    // content clips, BT.2020 red clips to sRGB red.
    renderer.set_output_color(OutputColorState::SDR);
    // 50% gamma-2.2 grey at SDR white, i.e. what a 128/255 sRGB pixel shows in HDR mode.
    let grey_pq = math::inverse_eotf(
        TransferFunction::Pq,
        math::eotf(TransferFunction::Gamma22, 0.5) * 203.0 / 10000.0,
    );
    let (sdr_bytes, _) = encode_f16(&[
        [pq_white, pq_white, pq_white, 1.0],
        [1.0, 1.0, 1.0, 1.0],
        [grey_pq, grey_pq, grey_pq, 1.0],
        [pq_white, 0.0, 0.0, 1.0],
    ]);
    let pq_sdr_tex = renderer.import_memory(&sdr_bytes, Fourcc::Abgr16161616f, Size::from((2, 2)), false)?;
    let frame_e = {
        let mut target = renderer.bind(scanout)?;
        let sync = {
            let mut frame = renderer.render(&mut target, size, Transform::Normal)?;
            frame.set_source_color(ImageDescription::HDR_PQ_BT2020);
            frame.render_texture_from_to(
                &pq_sdr_tex,
                buffer_rect(2.0, 2.0),
                rect(150, 60, 16, 16),
                &[rect(0, 0, 16, 16)],
                &[],
                Transform::Normal,
                1.0,
            )?;
            frame.finish()?
        };
        report.check("SDR frame E sync point wait", sync.wait().is_ok(), "");
        readback(renderer, &target)?
    };
    report.pixel(
        "PQ 203 cd/m² on the SDR target is white at (154,64)",
        pixel(&frame_e, 154, 64),
        bgra(1.0, 1.0, 1.0, 1.0),
        1,
    );
    report.pixel(
        "PQ 10000 cd/m² on the SDR target clips to white at (162,64)",
        pixel(&frame_e, 162, 64),
        bgra(1.0, 1.0, 1.0, 1.0),
        0,
    );
    report.pixel(
        "PQ mid grey on the SDR target is 50% at (154,72)",
        pixel(&frame_e, 154, 72),
        bgra(0.5, 0.5, 0.5, 1.0),
        2,
    );
    report.pixel(
        "PQ BT.2020 red on the SDR target clips to sRGB red at (162,72)",
        pixel(&frame_e, 162, 72),
        bgra(1.0, 0.0, 0.0, 1.0),
        2,
    );
    report.pixel(
        "SDR target content preserved next to the PQ draw at (0,0)",
        pixel(&frame_e, 0, 0),
        bgra(0.1, 0.2, 0.3, 1.0),
        2,
    );

    // (f) Windows scRGB (extended linear, sRGB primaries, 1.0 = 80 cd/m²) in an FP16 texture:
    // white, BT.709 red, a colour outside the BT.709 gamut (negative red and blue, which must
    // reach the primaries matrix unclamped), the 125.0 maximum (10 000 cd/m²), a half-transparent
    // grey and 2.5375 (the protocol's assumed reference white), on the PQ target and on the SDR one.
    let scrgb = ImageDescription::WINDOWS_SCRGB;
    let scrgb_values: [[f32; 4]; 8] = [
        [1.0, 1.0, 1.0, 1.0],
        [1.0, 0.0, 0.0, 1.0],
        [-0.2, 1.0, -0.1, 1.0],
        [125.0, 125.0, 125.0, 1.0],
        [0.5, 0.5, 0.5, 0.5],
        [2.5375, 2.5375, 2.5375, 1.0],
        [0.25, 0.5, 1.5, 1.0],
        [0.0, 0.0, 0.0, 1.0],
    ];
    let (scrgb_bytes, _) = encode_f16(&scrgb_values);
    let scrgb_tex = renderer.import_memory(&scrgb_bytes, Fourcc::Abgr16161616f, Size::from((4, 2)), false)?;
    let scrgb_hdr = math::conversion(&scrgb, &hdr_state);
    report.check(
        "scRGB on the HDR target is extended linear at 80 cd/m² per unit, unclamped",
        scrgb_hdr.src_tf == math::TfId::Linear && !scrgb_hdr.src_clamp && scrgb_hdr.src_scale == 80.0,
        format!("{scrgb_hdr:?}"),
    );
    renderer.set_output_color(hdr_state);
    let frame_f = {
        let mut target = renderer.bind(&mut hdr_buf)?;
        let sync = {
            let mut frame = renderer.render(&mut target, size, Transform::Normal)?;
            frame.clear(CLEAR, &[full_rect(size)])?;
            frame.set_source_color(scrgb);
            frame.render_texture_from_to(
                &scrgb_tex,
                buffer_rect(4.0, 2.0),
                rect(10, 10, 32, 16),
                &[rect(0, 0, 32, 16)],
                &[],
                Transform::Normal,
                1.0,
            )?;
            frame.finish()?
        };
        report.check("HDR frame F sync point wait", sync.wait().is_ok(), "");
        readback_f16(renderer, &target)?
    };
    let scrgb_texel = |frame: &[u8], i: usize| pixel_f16(frame, 10 + (i as i32 % 4) * 8 + 4, 10 + (i as i32 / 4) * 8 + 4);
    let names = ["white", "red", "out-of-gamut", "125.0", "half alpha", "2.5375", "blue-ish", "black"];
    for (i, value) in scrgb_values.iter().enumerate() {
        let mut expected = math::convert_pixel(&scrgb_hdr, *value);
        if value[3] < 1.0 {
            expected = blend_over(expected, expect(CLEAR));
        }
        report.pixel_f32(
            &format!("scRGB {} on the PQ target matches the CPU reference", names[i]),
            scrgb_texel(&frame_f, i),
            expected,
            3e-3,
        );
    }
    let nits = |v: f32| math::eotf(TransferFunction::Pq, v) * math::PQ_PEAK;
    report.check(
        "scRGB 1.0 is 80 cd/m², 2.5375 is 203 cd/m², 125.0 is 10 000 cd/m² on the PQ target",
        (nits(scrgb_texel(&frame_f, 0)[0]) - 80.0).abs() < 1.0
            && (nits(scrgb_texel(&frame_f, 5)[0]) - 203.0).abs() < 2.0
            && (nits(scrgb_texel(&frame_f, 3)[0]) - 10_000.0).abs() < 100.0,
        format!(
            "{:.1} / {:.1} / {:.1}",
            nits(scrgb_texel(&frame_f, 0)[0]),
            nits(scrgb_texel(&frame_f, 5)[0]),
            nits(scrgb_texel(&frame_f, 3)[0])
        ),
    );
    // The negatives took part in the matrix: green is the unclamped sum, not that of (0, 1, 0).
    let m = math::primaries_matrix(&scrgb.primaries, &hdr_state.description.primaries);
    let green_exact = math::mul_vec(&m, &[-16.0, 80.0, -8.0])[1];
    let green_clamped = math::mul_vec(&m, &[0.0, 80.0, 0.0])[1];
    let green_shown = nits(scrgb_texel(&frame_f, 2)[1]);
    report.check(
        "scRGB negative components reach the primaries matrix unclamped",
        (green_shown - green_exact).abs() < 0.5 && (green_shown - green_clamped).abs() > 0.5,
        format!("shown {green_shown:.2}, exact {green_exact:.2}, clamped first {green_clamped:.2} cd/m²"),
    );

    // (f2) `sdr_saturation`: SDR sources take the saturated matrix and agree with the CPU
    // reference, white stays white, and real HDR content drawn in the same frame is what it is
    // without the setting: the same bits for PQ/BT.2020, the same conversion for scRGB.
    let vivid_state = hdr_state.with_sdr_saturation(1.5);
    let vivid_conv = math::conversion(&ImageDescription::SDR_SRGB, &vivid_state);
    report.check(
        "sdr_saturation changes the matrix of an sRGB source and nothing of an HDR one",
        vivid_conv.matrix != sdr_conv.matrix
            && math::conversion(&scrgb, &vivid_state) == scrgb_hdr
            && math::conversion(&ImageDescription::HDR_PQ_BT2020, &vivid_state).is_identity(),
        format!("{:?}", vivid_conv.matrix),
    );
    renderer.set_output_color(vivid_state);
    let frame_s = {
        let mut target = renderer.bind(&mut hdr_buf)?;
        let sync = {
            let mut frame = renderer.render(&mut target, size, Transform::Normal)?;
            frame.clear(CLEAR, &[full_rect(size)])?;
            frame.draw_solid(rect(10, 10, 20, 20), &[rect(0, 0, 20, 20)], RED)?;
            frame.render_texture_from_to(
                checker_tex,
                buffer_rect(4.0, 4.0),
                rect(40, 40, 32, 32),
                &[rect(0, 0, 32, 32)],
                &[],
                Transform::Normal,
                1.0,
            )?;
            frame.render_texture_from_to(
                white_tex,
                buffer_rect(2.0, 2.0),
                rect(100, 10, 10, 10),
                &[rect(0, 0, 10, 10)],
                &[],
                Transform::Normal,
                1.0,
            )?;
            frame.set_source_color(ImageDescription::HDR_PQ_BT2020);
            frame.render_texture_from_to(
                &pq_tex,
                buffer_rect(4.0, 4.0),
                rect(200, 60, 32, 32),
                &[rect(0, 0, 32, 32)],
                &[rect(0, 0, 32, 32)],
                Transform::Normal,
                1.0,
            )?;
            frame.finish()?
        };
        report.check("HDR frame S sync point wait", sync.wait().is_ok(), "");
        readback_f16(renderer, &target)?
    };
    let vivid = |c: Color32F| math::convert_pixel(&vivid_conv, c.components());
    let at = |x: i32, y: i32| pixel_f16(&frame_s, x, y);
    report.pixel_f32("saturated clear colour at (0,0) matches the CPU reference", at(0, 0), vivid(CLEAR), 3e-3);
    report.pixel_f32("saturated solid red at (15,15)", at(15, 15), vivid(RED), 3e-3);
    report.pixel_f32("saturated checker green at (49,41)", at(49, 41), vivid(GREEN), 3e-3);
    report.pixel_f32("saturated checker blue at (71,71)", at(71, 71), vivid(BLUE), 3e-3);
    report.pixel_f32("saturated: sRGB white is still PQ(203 cd/m²) at (105,15)", at(105, 15), pq_white_px, 2e-3);
    let moved = (0..3).map(|k| (vivid(RED)[k] - expect(RED)[k]).abs()).fold(0.0f32, f32::max);
    report.check("the saturation moved the red", moved > 0.01, format!("by {moved} of the PQ signal"));
    let exact = (0..16i32)
        .filter(|i| pixel_bits_f16(&frame_s, 200 + (i % 4) * 8 + 4, 60 + (i / 4) * 8 + 4) == pq_bits[*i as usize])
        .count();
    report.check(
        "a PQ/BT.2020 source beside saturated SDR content is bit-exact",
        exact == 16,
        format!("{exact}/16 texels"),
    );

    // The same texture on the SDR target: 2.5375 is white, 125.0 clips, 1.0 is 80/203 of white.
    renderer.set_output_color(OutputColorState::SDR);
    let scrgb_sdr = math::conversion(&scrgb, &OutputColorState::SDR);
    let frame_g = {
        let mut target = renderer.bind(scanout)?;
        let sync = {
            let mut frame = renderer.render(&mut target, size, Transform::Normal)?;
            frame.clear(CLEAR, &[full_rect(size)])?;
            frame.set_source_color(scrgb);
            frame.render_texture_from_to(
                &scrgb_tex,
                buffer_rect(4.0, 2.0),
                rect(10, 10, 32, 16),
                &[rect(0, 0, 32, 16)],
                &[],
                Transform::Normal,
                1.0,
            )?;
            frame.finish()?
        };
        report.check("SDR frame G sync point wait", sync.wait().is_ok(), "");
        readback(renderer, &target)?
    };
    for (i, value) in scrgb_values.iter().enumerate().filter(|(i, _)| *i != 4) {
        let [r, g, b, a] = quantised(&scrgb_sdr, *value);
        report.pixel(
            &format!("scRGB {} on the SDR target matches the CPU reference", names[i]),
            pixel(&frame_g, 10 + (i as i32 % 4) * 8 + 4, 10 + (i as i32 / 4) * 8 + 4),
            [b, g, r, a],
            1,
        );
    }
    for (what, x, y) in [("2.5375", 22, 22), ("125.0", 38, 14)] {
        report.pixel(
            &format!("scRGB {what} is white on the SDR target"),
            pixel(&frame_g, x, y),
            bgra(1.0, 1.0, 1.0, 1.0),
            1,
        );
    }
    Ok(())
}

/// Width of the roll-off checks' PQ texture: a 1024-step ramp in 16 rows, then a row of 64
/// saturated colours.
const ROLLOFF_W: i32 = 64;
/// Height of the roll-off checks' PQ texture.
const ROLLOFF_H: i32 = 17;
/// The screenshot's tone mapping at its defaults with the user's display peak (03 §6).
const ROLLOFF: HdrToSdr = HdrToSdr::Rolloff {
    knee: math::ROLLOFF_KNEE,
    peak_cap: 1015.0,
};

/// Feed known packed pixels through the sampler and fragment shader. In particular, hiding
/// XR30 from NVIDIA client negotiation must not change the renderer's interpretation of it.
fn ten_bit_channel_checks(renderer: &mut VulkanRenderer, report: &mut Report) -> Result<(), Box<dyn Error>> {
    let colors: [[u32; 3]; 3] = [[1023, 128, 32], [7, 1023, 255], [31, 3, 1023]];
    for (format, red_high, alpha) in [
        (Fourcc::Argb2101010, true, 3),
        (Fourcc::Xrgb2101010, true, 0),
        (Fourcc::Abgr2101010, false, 3),
        (Fourcc::Xbgr2101010, false, 0),
    ] {
        if !renderer.mem_formats().any(|f| f == format) {
            println!("note: skipping 10-bit channel check for unsupported {format:?}");
            continue;
        }
        let bytes: Vec<u8> = colors
            .iter()
            .flat_map(|&[r, g, b]| {
                let word = if red_high {
                    (alpha << 30) | (r << 20) | (g << 10) | b
                } else {
                    (alpha << 30) | (b << 20) | (g << 10) | r
                };
                word.to_le_bytes()
            })
            .collect();
        let source = renderer.import_memory(&bytes, format, Size::from((3, 1)), false)?;
        let name = format!("10-bit {format:?} channel order");
        let pixels = render_abgr(renderer, report, &name, OutputColorState::SDR, (3, 1), |frame| {
            frame.render_texture_from_to(
                &source,
                buffer_rect(3.0, 1.0),
                rect(0, 0, 3, 1),
                &[rect(0, 0, 3, 1)],
                &[],
                Transform::Normal,
                1.0,
            )
        })?;
        for (i, color) in colors.iter().enumerate() {
            let rgb = color.map(|c| (c as f32 * 255.0 / 1023.0).round() as u8);
            report.pixel(
                &format!("{name}, pixel {i}"),
                pixels[i * 4..i * 4 + 4].try_into().unwrap(),
                [rgb[0], rgb[1], rgb[2], 255],
                1,
            );
        }
    }
    Ok(())
}

/// Draws `draw` into a fresh `w`x`h` Abgr8888 texture with the renderer in `state`, and reads
/// it back as R, G, B, A bytes.
fn render_abgr(
    renderer: &mut VulkanRenderer,
    report: &mut Report,
    name: &str,
    state: OutputColorState,
    (w, h): (i32, i32),
    draw: impl FnOnce(&mut VulkanFrame<'_, '_>) -> Result<(), VulkanError>,
) -> Result<Vec<u8>, Box<dyn Error>> {
    renderer.set_output_color(state);
    let mut texture = renderer.create_buffer(Fourcc::Abgr8888, Size::from((w, h)))?;
    let sync = {
        let mut target = renderer.bind(&mut texture)?;
        let mut frame = renderer.render(&mut target, Size::from((w, h)), Transform::Normal)?;
        frame.clear(Color32F::new(0.0, 0.0, 0.0, 1.0), &[rect(0, 0, w, h)])?;
        draw(&mut frame)?;
        frame.finish()?
    };
    report.check(&format!("{name} sync point wait"), sync.wait().is_ok(), "");
    let mapping = renderer.copy_texture(&texture, Rectangle::from_size((w, h).into()), Fourcc::Abgr8888)?;
    Ok(renderer.map_texture(&mapping)?.to_vec())
}

/// The CPU reference for one pixel, quantised to 8 bits as the UNORM target stores it.
fn quantised(conversion: &math::Conversion, rgba: [f32; 4]) -> [u8; 4] {
    math::convert_pixel(conversion, rgba).map(|v| (v.clamp(0.0, 1.0) * 255.0).round() as u8)
}

/// "White stays white" (S1 contract A18) on the GPU: a PQ ramp and saturated PQ colours drawn
/// into 8-bit sRGB through the roll-off and through the clip, each against
/// `convert_pixel`, the roll-off leaving everything below its knee exactly as the clip draws
/// it; PQ solids through the roll-off; sRGB content untouched by it.
fn rolloff_checks(renderer: &mut VulkanRenderer, report: &mut Report) -> Result<(), Box<dyn Error>> {
    let previous = renderer.output_color();
    let mut source = ImageDescription::HDR_PQ_BT2020;
    source.max_cll = Some(1000.0);
    let clip_state = OutputColorState::SDR;
    let tone_state = OutputColorState {
        hdr_to_sdr: ROLLOFF,
        ..OutputColorState::SDR
    };
    let clip_conv = math::conversion(&source, &clip_state);
    let tone_conv = math::conversion(&source, &tone_state);
    report.check(
        "roll-off: a PQ source with max_cll 1000 gets the curve on an SDR target, not with the clip",
        tone_conv.tone.is_some() && clip_conv.tone.is_none(),
        format!("{:?}", tone_conv.tone),
    );

    // The texels: PQ codes 0..=1023 over the grey ramp, then saturated BT.2020 colours at
    // luminances from below the knee to far above the peak.
    let mut texels: Vec<[f32; 4]> = (0..1024).map(|i| i as f32 / 1023.0).map(|v| [v, v, v, 1.0]).collect();
    let patterns = [
        [1.0, 0.0, 0.0],
        [0.0, 1.0, 0.0],
        [0.0, 0.0, 1.0],
        [1.0, 1.0, 0.0],
        [0.0, 1.0, 1.0],
        [1.0, 0.0, 1.0],
        [1.0, 0.5, 0.0],
        [0.3, 0.6, 1.0],
    ];
    for i in 0..64 {
        // PQ 0.40 (about 20 cd/m²) to 0.89 (about 3200 cd/m²) on the strongest channel.
        let level = 0.40 + 0.07 * (i / 8) as f32;
        let [r, g, b] = patterns[i % 8];
        texels.push([level * r, level * g, level * b, 1.0]);
    }
    let (bytes, bits) = encode_f16(&texels);
    // What the GPU samples: the half-precision values.
    let sampled: Vec<[f32; 4]> = bits.iter().map(|b| b.map(f16_to_f32)).collect();
    let texture = renderer.import_memory(&bytes, Fourcc::Abgr16161616f, Size::from((ROLLOFF_W, ROLLOFF_H)), false)?;
    let size = (ROLLOFF_W, ROLLOFF_H);
    let draw_ramp = |frame: &mut VulkanFrame<'_, '_>| {
        frame.set_source_color(source);
        frame.render_texture_from_to(
            &texture,
            buffer_rect(f64::from(ROLLOFF_W), f64::from(ROLLOFF_H)),
            rect(0, 0, ROLLOFF_W, ROLLOFF_H),
            &[rect(0, 0, ROLLOFF_W, ROLLOFF_H)],
            &[],
            Transform::Normal,
            1.0,
        )
    };
    let toned = render_abgr(renderer, report, "roll-off ramp frame", tone_state, size, draw_ramp)?;
    let clipped = render_abgr(renderer, report, "clip ramp frame", clip_state, size, draw_ramp)?;
    let texel = |data: &[u8], i: usize| pixel_in(data, ROLLOFF_W, i as i32 % ROLLOFF_W, i as i32 / ROLLOFF_W);

    for (name, data, conv) in [("roll-off", &toned, &tone_conv), ("clip", &clipped, &clip_conv)] {
        for (range, what) in [(0..1024, "1024-step PQ ramp"), (1024..1088, "64 saturated PQ colours")] {
            let mut worst = (0u8, 0usize);
            for i in range {
                let diff = texel(data, i)
                    .iter()
                    .zip(quantised(conv, sampled[i]))
                    .map(|(a, e)| a.abs_diff(e))
                    .max()
                    .unwrap_or(0);
                if diff > worst.0 {
                    worst = (diff, i);
                }
            }
            let (diff, i) = worst;
            report.check(
                &format!("{name}: {what} into 8-bit sRGB matches convert_pixel within 1 LSB"),
                diff <= 1,
                format!(
                    "worst {diff} LSB at texel {i}: got {:?}, expected {:?}",
                    texel(data, i),
                    quantised(conv, sampled[i])
                ),
            );
        }
    }
    // Below the knee (with a margin for the GPU's own decode) the roll-off is the clip, byte
    // for byte.
    let tone = tone_conv.tone.expect("checked above");
    let below_knee = |px: &[f32; 4]| {
        let rgb = math::decode_rgb(tone_conv.src_tf, tone_conv.src_power, [px[0], px[1], px[2]]);
        rgb.iter().fold(0.0f32, |m, v| m.max(*v)) * tone_conv.src_scale < 0.99 * tone.knee * tone.lref
    };
    let below: Vec<usize> = (0..sampled.len()).filter(|i| below_knee(&sampled[*i])).collect();
    let differing: Vec<usize> = below
        .iter()
        .copied()
        .filter(|i| texel(&toned, *i) != texel(&clipped, *i))
        .collect();
    report.check(
        "roll-off: texels below the knee equal the clip's exactly",
        !below.is_empty() && differing.is_empty(),
        format!("{} texels below the knee, differing: {differing:?}", below.len()),
    );
    // PQ at paper white lands on 249 (0.950 linear, gamma 2.2), not 255.
    let paper = math::inverse_eotf(TransferFunction::Pq, 203.0 / 10000.0);
    let paper_px = quantised(&tone_conv, [paper, paper, paper, 1.0]);
    report.check(
        "roll-off: HDR paper white is 249 of 255 on the CPU reference",
        paper_px == [249, 249, 249, 255],
        format!("{paper_px:?}"),
    );

    // Solids: PQ-tagged single-pixel colours go through the same curve in solid.frag; an sRGB
    // solid is not touched by it at all.
    let pq = |nits: f32| math::inverse_eotf(TransferFunction::Pq, nits / 10000.0);
    let solids = [
        [pq(100.0), pq(100.0), pq(100.0), 1.0],
        [paper, paper, paper, 1.0],
        [pq(400.0), pq(400.0), pq(400.0), 1.0],
        [pq(1000.0), pq(1000.0), pq(1000.0), 1.0],
        [pq(600.0), pq(50.0), pq(5.0), 1.0],
        [pq(300.0) * 0.5, pq(250.0) * 0.5, pq(20.0) * 0.5, 0.5],
    ];
    let srgb = Color32F::new(0.8, 0.4, 0.2, 1.0);
    let solid_size = (8 * solids.len() as i32, 16);
    let draw_solids = |frame: &mut VulkanFrame<'_, '_>| {
        for (i, c) in solids.iter().enumerate() {
            frame.set_source_color(source);
            let at = rect(8 * i as i32, 0, 8, 8);
            frame.draw_solid(at, &[rect(0, 0, 8, 8)], Color32F::new(c[0], c[1], c[2], c[3]))?;
            frame.draw_solid(rect(8 * i as i32, 8, 8, 8), &[rect(0, 0, 8, 8)], srgb)?;
        }
        Ok(())
    };
    let tone_solids = render_abgr(
        renderer,
        report,
        "roll-off solid frame",
        tone_state,
        solid_size,
        draw_solids,
    )?;
    let clip_solids = render_abgr(
        renderer,
        report,
        "clip solid frame",
        clip_state,
        solid_size,
        draw_solids,
    )?;
    let at = |data: &[u8], x: i32, y: i32| pixel_in(data, solid_size.0, x, y);
    for (i, c) in solids.iter().enumerate() {
        // The half-translucent solid lands on opaque black: premultiplied over black is itself.
        let expected = {
            let [r, g, b, a] = math::convert_pixel(&tone_conv, *c);
            let over = blend_over([r, g, b, a], [0.0, 0.0, 0.0, 1.0]);
            over.map(|v| (v.clamp(0.0, 1.0) * 255.0).round() as u8)
        };
        report.pixel(
            &format!("roll-off: PQ solid {i} through solid.frag matches convert_pixel"),
            at(&tone_solids, 8 * i as i32 + 4, 4),
            expected,
            1,
        );
    }
    let srgb_bytes = [204, 102, 51, 255];
    report.check(
        "roll-off: an sRGB solid is untouched (the passthrough, as with the clip)",
        (0..solids.len() as i32).all(|i| at(&tone_solids, 8 * i + 4, 12) == srgb_bytes)
            && (0..solids.len() as i32).all(|i| at(&clip_solids, 8 * i + 4, 12) == srgb_bytes),
        format!(
            "roll-off {:?}, clip {:?}",
            at(&tone_solids, 4, 12),
            at(&clip_solids, 4, 12)
        ),
    );
    report.check(
        "roll-off: PQ paper white as a solid is 249, 255 with the clip",
        at(&tone_solids, 12, 4)[..3] == [249, 249, 249] && at(&clip_solids, 12, 4)[..3] == [255, 255, 255],
        format!(
            "roll-off {:?}, clip {:?}",
            at(&tone_solids, 12, 4),
            at(&clip_solids, 12, 4)
        ),
    );
    renderer.set_output_color(previous);
    Ok(())
}

/// Width of the texture the offscreen checks render into; not its height, so a swapped width
/// and height shows.
const OFFSCREEN_W: i32 = 64;
/// Height of the texture the offscreen checks render into.
const OFFSCREEN_H: i32 = 48;
/// Where the offscreen checks draw that texture (1:1) into the dma-buf.
const OFFSCREEN_AT: (i32, i32) = (100, 40);
/// The dma-buf's background around the sampled texture: not the texture's own clear colour,
/// so the two cannot be mistaken for each other.
const BACKDROP: Color32F = Color32F::new(0.3, 0.2, 0.1, 1.0);

/// Draws `textures` 1:1, each at its destination rectangle, into `dmabuf` over [`BACKDROP`],
/// waits for the frame and reads the whole dma-buf back.
fn sample_into_dmabuf(
    renderer: &mut VulkanRenderer,
    report: &mut Report,
    name: &str,
    dmabuf: &mut Dmabuf,
    size: Size<i32, Physical>,
    textures: &[(&VulkanTexture, Rectangle<i32, Physical>)],
) -> Result<Vec<u8>, VulkanError> {
    let mut target = renderer.bind(dmabuf)?;
    let sync = {
        let mut frame = renderer.render(&mut target, size, Transform::Normal)?;
        frame.clear(BACKDROP, &[full_rect(size)])?;
        for (texture, dest) in textures {
            frame.render_texture_from_to(
                texture,
                buffer_rect(f64::from(texture.width()), f64::from(texture.height())),
                *dest,
                &[Rectangle::from_size(dest.size)],
                &[],
                Transform::Normal,
                1.0,
            )?;
        }
        frame.finish()?
    };
    report.check(&format!("{name} sync point wait"), sync.wait().is_ok(), "");
    readback(renderer, &target)
}

/// Offscreen textures (`Offscreen`/`Bind<VulkanTexture>`): what is refused, a frame into a
/// texture that the next frame samples into a dma-buf with no CPU wait in between (only the
/// barriers order them), a second frame that redraws part of the texture through a
/// `TextureRenderBuffer` as damage-tracked renders do (the rest must survive), a frame that
/// tries to sample its own target, and readbacks of a bound texture and of an Abgr8888 one.
fn offscreen_checks(
    renderer: &mut VulkanRenderer,
    report: &mut Report,
    checker_tex: &VulkanTexture,
    scanout: &mut Dmabuf,
    size: Size<i32, Physical>,
) -> Result<(), Box<dyn Error>> {
    let formats = renderer.offscreen_formats().to_vec();
    report.check(
        "offscreen formats include Argb8888 and Abgr8888, all with alpha",
        formats.contains(&Fourcc::Argb8888)
            && formats.contains(&Fourcc::Abgr8888)
            && formats
                .iter()
                .all(|fourcc| super::format::format_entry(*fourcc).is_some_and(|entry| entry.has_alpha)),
        format!("{formats:?}"),
    );
    let xrgb = renderer.create_buffer(Fourcc::Xrgb8888, Size::from((16, 16)));
    report.check("offscreen texture without alpha (Xrgb8888) is refused", xrgb.is_err(), format!("{xrgb:?}"));
    let empty = renderer.create_buffer(Fourcc::Argb8888, Size::from((0, 16)));
    let huge = renderer.create_buffer(Fourcc::Argb8888, Size::from((i32::MAX, 16)));
    report.check(
        "offscreen texture of size 0 or beyond the device limit is refused",
        empty.is_err() && huge.is_err(),
        format!("{empty:?}; {huge:?}"),
    );
    let mut uploaded = checker_tex.clone();
    let bound = renderer.bind(&mut uploaded).map(|_| ());
    report.check("an uploaded texture cannot be bound as a render target", bound.is_err(), format!("{bound:?}"));

    let off_size: Size<i32, Physical> = Size::from((OFFSCREEN_W, OFFSCREEN_H));
    let mut offscreen = renderer.create_buffer(Fourcc::Argb8888, Size::from((OFFSCREEN_W, OFFSCREEN_H)))?;
    let mut unrendered = renderer.create_buffer(Fourcc::Argb8888, Size::from((16, 16)))?;
    let no_content = renderer
        .copy_texture(&unrendered, Rectangle::from_size((16, 16).into()), Fourcc::Argb8888)
        .map(|_| ());
    let no_framebuffer = {
        let target = renderer.bind(&mut unrendered)?;
        renderer
            .copy_framebuffer(&target, Rectangle::from_size((16, 16).into()), Fourcc::Argb8888)
            .map(|_| ())
    };
    report.check(
        "an offscreen texture nothing rendered into cannot be read back (texture or target)",
        no_content.is_err() && no_framebuffer.is_err(),
        format!("{no_content:?}; {no_framebuffer:?}"),
    );

    // Frame 1 into the texture. Its sync point is only waited for after the dma-buf frame
    // that samples the texture: the GPU must order the two by the barriers alone.
    let first_sync = {
        let mut target = renderer.bind(&mut offscreen)?;
        report.check("an offscreen target has no dma-buf", target.dmabuf().is_none(), format!("{target:?}"));
        let mut frame = renderer.render(&mut target, off_size, Transform::Normal)?;
        frame.clear(CLEAR, &[full_rect(off_size)])?;
        frame.draw_solid(rect(4, 4, 12, 8), &[rect(0, 0, 12, 8)], RED)?;
        frame.render_texture_from_to(
            checker_tex,
            buffer_rect(4.0, 4.0),
            rect(24, 8, 16, 16),
            &[rect(0, 0, 16, 16)],
            &[],
            Transform::Normal,
            1.0,
        )?;
        frame.draw_solid(rect(44, 30, 10, 10), &[rect(0, 0, 10, 10)], HALF_GREY)?;
        frame.finish()?
    };
    let (ox, oy) = OFFSCREEN_AT;
    let dest = rect(ox, oy, OFFSCREEN_W, OFFSCREEN_H);
    let sampled = sample_into_dmabuf(
        renderer,
        report,
        "offscreen sampling frame",
        scanout,
        size,
        &[(&offscreen, dest), (&unrendered, rect(10, 10, 16, 16))],
    )?;
    report.check("offscreen frame 1 sync point wait", first_sync.wait().is_ok(), "");

    // Pixels of the sampled texture, in texture coordinates.
    let at = |data: &[u8], x: i32, y: i32| pixel(data, ox + x, oy + y);
    let background = bgra(0.1, 0.2, 0.3, 1.0);
    let backdrop = bgra(0.3, 0.2, 0.1, 1.0);
    let red = bgra(1.0, 0.0, 0.0, 1.0);
    let green = bgra(0.0, 1.0, 0.0, 1.0);
    let white = bgra(1.0, 1.0, 1.0, 1.0);
    let grey_over = {
        let [r, g, b, a] = blend_over(HALF_GREY.components(), CLEAR.components());
        bgra(r, g, b, a)
    };
    report.pixel("offscreen -> dma-buf: clear colour at texture (1,1)", at(&sampled, 1, 1), background, 2);
    report.pixel("offscreen -> dma-buf: red square at texture (8,6)", at(&sampled, 8, 6), red, 0);
    report.pixel(
        "offscreen -> dma-buf: upright, clear colour at texture (8,41)",
        at(&sampled, 8, OFFSCREEN_H - 1 - 6),
        background,
        2,
    );
    report.pixel("offscreen -> dma-buf: checker texel (0,0) red at texture (25,9)", at(&sampled, 25, 9), red, 0);
    report.pixel("offscreen -> dma-buf: checker texel (1,0) green at texture (29,9)", at(&sampled, 29, 9), green, 0);
    report.pixel("offscreen -> dma-buf: checker texel (0,1) green at texture (25,13)", at(&sampled, 25, 13), green, 0);
    report.pixel(
        "offscreen -> dma-buf: checker texel (3,3) blue at texture (37,21)",
        at(&sampled, 37, 21),
        bgra(0.0, 0.0, 1.0, 1.0),
        0,
    );
    report.pixel("offscreen -> dma-buf: blend inside the texture at (48,34)", at(&sampled, 48, 34), grey_over, 2);
    report.pixel(
        "offscreen -> dma-buf: last texel (63,47)",
        at(&sampled, OFFSCREEN_W - 1, OFFSCREEN_H - 1),
        background,
        2,
    );
    report.pixel("offscreen -> dma-buf: backdrop before the texture", at(&sampled, -1, -1), backdrop, 2);
    report.pixel(
        "offscreen -> dma-buf: backdrop after the texture",
        at(&sampled, OFFSCREEN_W, OFFSCREEN_H),
        backdrop,
        2,
    );
    report.pixel(
        "an offscreen texture nothing rendered into draws nothing at (15,15)",
        pixel(&sampled, 15, 15),
        backdrop,
        2,
    );

    // Frame 2 redraws only an 8x8 square, through a `TextureRenderBuffer` (a partial redraw of a
    // bound texture, as capture views and thumbnails do), and is not waited for either.
    let mut buffer = TextureRenderBuffer::from_texture(&*renderer, offscreen.clone(), 1, Transform::Normal, None);
    let mut redraw_sync = None;
    buffer
        .render()
        .draw(|texture| -> Result<Vec<Rectangle<i32, BufferCoord>>, VulkanError> {
            let mut target = renderer.bind(texture)?;
            let mut frame = renderer.render(&mut target, off_size, Transform::Normal)?;
            frame.draw_solid(rect(4, 30, 8, 8), &[rect(0, 0, 8, 8)], WHITE)?;
            redraw_sync = Some(frame.finish()?);
            Ok(vec![Rectangle::new((4, 30).into(), (8, 8).into())])
        })?;
    let redrawn = sample_into_dmabuf(
        renderer,
        report,
        "offscreen resampling frame",
        scanout,
        size,
        &[(&offscreen, dest)],
    )?;
    report.check(
        "offscreen frame 2 (partial redraw) sync point wait",
        redraw_sync.is_some_and(|sync| sync.wait().is_ok()),
        "",
    );
    report.pixel("partial redraw: new white square at texture (6,32)", at(&redrawn, 6, 32), white, 0);
    report.pixel("partial redraw: clear colour kept next to it at (13,34)", at(&redrawn, 13, 34), background, 2);
    report.pixel("partial redraw: red square kept at (8,6)", at(&redrawn, 8, 6), red, 0);
    report.pixel("partial redraw: checker texel kept at (29,9)", at(&redrawn, 29, 9), green, 0);
    report.pixel("partial redraw: blend kept at (48,34)", at(&redrawn, 48, 34), grey_over, 2);
    report.pixel(
        "partial redraw: clear colour kept at (63,47)",
        at(&redrawn, OFFSCREEN_W - 1, OFFSCREEN_H - 1),
        background,
        2,
    );

    // Sampling the texture a frame renders into is refused; the frame itself, now without a
    // draw, leaves the texture as it was.
    let alias = offscreen.clone();
    let feedback = {
        let mut target = renderer.bind(&mut offscreen)?;
        let mut frame = renderer.render(&mut target, off_size, Transform::Normal)?;
        let result = frame.render_texture_from_to(
            &alias,
            buffer_rect(f64::from(OFFSCREEN_W), f64::from(OFFSCREEN_H)),
            full_rect(off_size),
            &[full_rect(off_size)],
            &[],
            Transform::Normal,
            1.0,
        );
        frame.finish()?.wait()?;
        result
    };
    report.check(
        "a frame refuses to sample the texture it renders into",
        feedback.is_err(),
        format!("{feedback:?}"),
    );

    // `copy_framebuffer` of the bound texture, for a region, so its offset shows.
    let region = Rectangle::new((4, 4).into(), (48, 32).into());
    let copied = {
        let target = renderer.bind(&mut offscreen)?;
        let mapping = renderer.copy_framebuffer(&target, region, Fourcc::Argb8888)?;
        renderer.map_texture(&mapping)?.to_vec()
    };
    let in_region = |x: i32, y: i32| pixel_in(&copied, region.size.w, x - region.loc.x, y - region.loc.y);
    report.pixel("copy_framebuffer of a texture target: red at the region's origin (4,4)", in_region(4, 4), red, 0);
    report.pixel(
        "copy_framebuffer of a texture target: clear colour at the region's top right (51,4)",
        in_region(51, 4),
        background,
        2,
    );
    report.pixel("copy_framebuffer of a texture target: checker green at (29,9)", in_region(29, 9), green, 0);
    report.pixel("copy_framebuffer of a texture target: redrawn white at (6,32)", in_region(6, 32), white, 0);
    report.pixel("copy_framebuffer of a texture target: blend at (48,34)", in_region(48, 34), grey_over, 2);

    // An Abgr8888 texture (the shm staging format for Abgr/Xbgr clients) reads back in
    // R, G, B, A byte order; the copy is ordered after the unwaited frame by the barriers.
    let mut abgr = renderer.create_buffer(Fourcc::Abgr8888, Size::from((8, 8)))?;
    let abgr_sync = {
        let mut target = renderer.bind(&mut abgr)?;
        let mut frame = renderer.render(&mut target, Size::from((8, 8)), Transform::Normal)?;
        frame.clear(Color32F::new(1.0, 0.2, 0.0, 1.0), &[rect(0, 0, 8, 8)])?;
        frame.finish()?
    };
    let mapping = renderer.copy_texture(&abgr, Rectangle::from_size((8, 8).into()), Fourcc::Abgr8888)?;
    let texel = pixel_in(renderer.map_texture(&mapping)?, 8, 3, 3);
    report.check("Abgr8888 offscreen frame sync point wait", abgr_sync.wait().is_ok(), "");
    report.pixel("Abgr8888 offscreen texture reads back as R, G, B, A", texel, [255, 51, 0, 255], 1);
    Ok(())
}

/// How long the asynchronous readback checks wait for a `sync_file` at most.
const FENCE_TIMEOUT: Timespec = Timespec { tv_sec: 5, tv_nsec: 0 };

/// Polls an asynchronous readback's `sync_file` for up to `timeout`: whether it is readable,
/// i.e. the copy has completed. A readback without one had completed when it was handed out.
fn readback_done(pending: &PendingReadback, timeout: Timespec) -> io::Result<bool> {
    match &pending.fence {
        Some(fd) => super::sync::poll_sync_fd(fd.as_fd(), Some(timeout)),
        None => Ok(true),
    }
}

/// Asynchronous readback (`copy_texture_async`), as captures into shm buffers use it. A copy
/// of an offscreen texture submitted right behind a slow frame into it, with no wait in
/// between, hands back a `sync_file` that is not readable while the frame runs and becomes
/// readable once the copy is done; by then the timeline has passed the copy, so `map_texture`
/// does not wait, and the bytes are the frame's. Staging textures of both byte orders read
/// back with the `A` fourcc and its `X` sibling, and what `copy_texture` refuses is refused.
fn async_readback_checks(renderer: &mut VulkanRenderer, report: &mut Report) -> Result<(), Box<dyn Error>> {
    let slow_size: Size<i32, Physical> = Size::from((SLOW_SIZE, SLOW_SIZE));
    let mut slow = renderer.create_buffer(Fourcc::Argb8888, Size::from((SLOW_SIZE, SLOW_SIZE)))?;
    let layers = {
        let mut target = renderer.bind(&mut slow)?;
        slow_frame_layers(renderer, &mut target, slow_size)?.0
    };
    let frame_sync = {
        let mut target = renderer.bind(&mut slow)?;
        slow_frame(renderer, &mut target, slow_size, layers)?
    };
    // From inside the slow frame's grey layers across its red square (16..48).
    let region = Rectangle::new((8, 8).into(), (48, 48).into());
    let started = Instant::now();
    let pending = renderer.copy_texture_async(&slow, region, Fourcc::Argb8888)?;
    let busy = readback_done(&pending, Timespec { tv_sec: 0, tv_nsec: 0 });
    report.check(
        "async readback behind a slow frame hands back a sync_file that is not readable yet",
        pending.fence.is_some() && matches!(busy, Ok(false)),
        format!("fence {:?}, readable {busy:?}", pending.fence),
    );
    let done = readback_done(&pending, FENCE_TIMEOUT);
    let latency = started.elapsed();
    report.check(
        "async readback: the sync_file becomes readable",
        matches!(done, Ok(true)),
        format!("{done:?} after {latency:.2?} ({layers} layers in front of the copy)"),
    );
    // `map_texture` waits for the copy's timeline value: already reached, it returns at once.
    let completed = renderer.completed_value()?;
    let copy_value = pending.mapping.timeline_value();
    let started = Instant::now();
    let data = renderer.map_texture(&pending.mapping)?.to_vec();
    let mapped = started.elapsed();
    report.check(
        "async readback: the timeline has passed the copy once its sync_file is readable (map_texture does not wait)",
        completed >= copy_value,
        format!("timeline at {completed}, copy at {copy_value}; mapped in {mapped:.2?}"),
    );
    report.check(
        "async readback: the mapping has the region's size and the requested fourcc",
        pending.mapping.size() == region.size && pending.mapping.format() == Some(Fourcc::Argb8888),
        format!("{:?}", pending.mapping),
    );
    report.check("async readback: slow frame sync point wait", frame_sync.wait().is_ok(), "");
    let in_region = |x: i32, y: i32| pixel_in(&data, region.size.w, x - region.loc.x, y - region.loc.y);
    let grey = bgra(0.5, 0.5, 0.5, 1.0);
    let red = bgra(1.0, 0.0, 0.0, 1.0);
    report.pixel("async readback: grey layers at the region's origin (8,8)", in_region(8, 8), grey, 2);
    report.pixel("async readback: grey layers at (15,15)", in_region(15, 15), grey, 2);
    report.pixel("async readback: red square at (16,16)", in_region(16, 16), red, 0);
    report.pixel("async readback: red square at (47,47)", in_region(47, 47), red, 0);
    report.pixel("async readback: grey layers at (48,48)", in_region(48, 48), grey, 2);
    report.pixel("async readback: grey layers at the region's top right (55,8)", in_region(55, 8), grey, 2);
    report.pixel("async readback: grey layers at the region's last texel (55,55)", in_region(55, 55), grey, 2);

    // The shm fourccs: captures render into an Argb8888 staging texture for Argb/Xrgb8888
    // buffers and into an Abgr8888 one for Abgr/Xbgr8888. Each frame is left unwaited: the
    // copy behind it is ordered by the barriers. The colour is premultiplied, every channel
    // different, so a swapped channel or a lost alpha shows.
    let colour = Color32F::new(0.6, 0.4, 0.2, 0.8);
    let small = Rectangle::new((2, 3).into(), (4, 4).into());
    // (staging fourcc, its X sibling, the other byte order's fourccs, byte order, bytes)
    let orders = [
        (
            ("Argb8888", Fourcc::Argb8888),
            ("Xrgb8888", Fourcc::Xrgb8888),
            [Fourcc::Abgr8888, Fourcc::Xbgr8888],
            "B, G, R",
            [51, 102, 153, 204],
        ),
        (
            ("Abgr8888", Fourcc::Abgr8888),
            ("Xbgr8888", Fourcc::Xbgr8888),
            [Fourcc::Argb8888, Fourcc::Xrgb8888],
            "R, G, B",
            [153, 102, 51, 204],
        ),
    ];
    for ((name, fourcc), x_sibling, others, order, expected) in orders {
        let mut texture = renderer.create_buffer(fourcc, Size::from((8, 8)))?;
        let staging_sync = {
            let mut target = renderer.bind(&mut texture)?;
            let mut frame = renderer.render(&mut target, Size::from((8, 8)), Transform::Normal)?;
            frame.clear(colour, &[rect(0, 0, 8, 8)])?;
            frame.finish()?
        };
        for ((read_name, read_as), last) in [((name, fourcc), "A"), (x_sibling, "X (the texture's alpha)")] {
            let pending = renderer.copy_texture_async(&texture, small, read_as)?;
            let done = readback_done(&pending, FENCE_TIMEOUT);
            let format = pending.mapping.format();
            report.check(
                &format!("{read_name} async readback of an {name} texture completes, in {read_name}"),
                matches!(done, Ok(true)) && format == Some(read_as),
                format!("readable {done:?}, format {format:?}"),
            );
            let texel = pixel_in(renderer.map_texture(&pending.mapping)?, small.size.w, 1, 1);
            report.pixel(
                &format!("{read_name} async readback of an {name} texture is {order}, {last}"),
                texel,
                expected,
                1,
            );
        }
        let converted: Vec<_> = others
            .iter()
            .map(|other| renderer.copy_texture_async(&texture, small, *other).map(|_| ()))
            .collect();
        report.check(
            &format!("async readback of an {name} texture in the other byte order is refused"),
            converted.iter().all(Result::is_err),
            format!("{converted:?}"),
        );
        report.check(&format!("{name} staging frame sync point wait"), staging_sync.wait().is_ok(), "");
    }

    let outside = renderer
        .copy_texture_async(&slow, Rectangle::new((SLOW_SIZE - 8, 0).into(), (16, 16).into()), Fourcc::Argb8888)
        .map(|_| ());
    let unrendered = renderer.create_buffer(Fourcc::Argb8888, Size::from((8, 8)))?;
    let no_content = renderer
        .copy_texture_async(&unrendered, Rectangle::from_size((8, 8).into()), Fourcc::Argb8888)
        .map(|_| ());
    report.check(
        "async readback of a region outside the texture, or of a texture without content, is refused",
        outside.is_err() && no_content.is_err(),
        format!("{outside:?}; {no_content:?}"),
    );
    Ok(())
}

/// The size of the readback [`readback_memory_checks`] times: a whole 3840 × 2160 frame, what
/// an shm capture of a 4K output reads back on its first frame and on every fully damaged one.
const TIMED_READBACK: (i32, i32) = (3840, 2160);
/// How often the readback is timed.
const TIMED_READBACKS: usize = 5;

/// The memory readbacks go to. The CPU reads them (a capture into an shm buffer copies the
/// readback out on the compositor thread), so they go to memory it caches whenever the device
/// has some. Times what an shm capture of a whole 4K frame costs: `copy_texture_async`, the
/// wait for its `sync_file`, `map_texture` and reading every byte of the mapping into ordinary
/// memory. The read dominates: from uncached (write-combined) memory it took about 100 ms on an
/// RTX 5090, from cached memory 1.3 ms. The bytes read must be the frame's, also through the
/// invalidation that memory which is cached but not coherent needs (forced here, as most
/// devices' cached memory is coherent).
fn readback_memory_checks(renderer: &mut VulkanRenderer, report: &mut Report) -> Result<(), Box<dyn Error>> {
    let (width, height) = TIMED_READBACK;
    let mut texture = renderer.create_buffer(Fourcc::Argb8888, Size::from((width, height)))?;
    let sync = {
        let mut target = renderer.bind(&mut texture)?;
        let mut frame = renderer.render(&mut target, Size::from((width, height)), Transform::Normal)?;
        frame.clear(Color32F::new(0.6, 0.4, 0.2, 0.8), &[rect(0, 0, width, height)])?;
        frame.clear(Color32F::new(0.0, 0.0, 1.0, 1.0), &[rect(width - 16, height - 16, 16, 16)])?;
        frame.finish()?
    };
    report.check("timed readback: frame sync point wait", sync.wait().is_ok(), "");

    let whole = Rectangle::from_size((width, height).into());
    let mut out = vec![0u8; width as usize * height as usize * 4];
    let mut runs: Vec<(Duration, Duration, Duration)> = Vec::new();
    for _ in 0..TIMED_READBACKS {
        let started = Instant::now();
        let pending = renderer.copy_texture_async(&texture, whole, Fourcc::Argb8888)?;
        let done = readback_done(&pending, FENCE_TIMEOUT)?;
        let copied = started.elapsed();
        let started = Instant::now();
        let data = renderer.map_texture(&pending.mapping)?;
        let mapped = started.elapsed();
        let started = Instant::now();
        out.copy_from_slice(data);
        std::hint::black_box(&out);
        let read = started.elapsed();
        if !done {
            report.check("timed readback: the sync_file becomes readable", false, "timed out");
            return Ok(());
        }
        runs.push((copied, mapped, read));
    }
    let median = |pick: fn(&(Duration, Duration, Duration)) -> Duration| {
        let mut times: Vec<Duration> = runs.iter().map(pick).collect();
        times.sort();
        times[times.len() / 2]
    };
    println!(
        "timing  {width}x{height} readback ({} MB), median of {TIMED_READBACKS}: copy + sync_file {:.2?}, \
         map_texture {:.2?}, read {:.2?} (reads: {:?})",
        out.len() / 1_000_000,
        median(|run| run.0),
        median(|run| run.1),
        median(|run| run.2),
        runs.iter().map(|run| run.2).collect::<Vec<_>>(),
    );
    let beige = [51, 102, 153, 204];
    report.pixel("timed readback: the first texel", pixel_in(&out, width, 0, 0), beige, 1);
    report.pixel("timed readback: the middle texel", pixel_in(&out, width, width / 2, height / 2), beige, 1);
    let blue = bgra(0.0, 0.0, 1.0, 1.0);
    report.pixel("timed readback: the last texel", pixel_in(&out, width, width - 1, height - 1), blue, 0);

    // Cached memory whenever the device has host-visible memory it caches.
    let properties = &renderer.device.memory_properties;
    let cached = vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_CACHED;
    let has_cached = properties.memory_types[..properties.memory_type_count as usize]
        .iter()
        .any(|memory| memory.property_flags.contains(cached));
    let small = Rectangle::new((width - 20, height - 20).into(), (20, 20).into());
    let mut pending = renderer.copy_texture_async(&texture, small, Fourcc::Argb8888)?;
    let flags = pending.mapping.memory_flags();
    report.check(
        "readbacks go to memory the CPU caches when the device has any",
        flags.contains(cached) || !has_cached,
        format!("{flags:?} (the device has cached host-visible memory: {has_cached})"),
    );
    // The invalidation memory that is cached but not coherent needs, on whatever memory the
    // readback went to: a region whose size is no multiple of the atom size, ending at the
    // texture's last texel.
    pending.mapping.coherent = false;
    let done = readback_done(&pending, FENCE_TIMEOUT);
    let data = renderer.map_texture(&pending.mapping)?;
    report.check(
        "a readback mapped with an invalidation completes and has the region's size",
        matches!(done, Ok(true)) && data.len() == 20 * 20 * 4,
        format!("readable {done:?}, {} bytes", data.len()),
    );
    report.pixel("invalidated readback: beige outside the blue corner", pixel_in(data, 20, 0, 0), beige, 1);
    report.pixel("invalidated readback: the blue corner", pixel_in(data, 20, 19, 19), blue, 0);
    Ok(())
}

/// Frames the slot ring check renders back to back, the slow one at their head included.
const BURST_FRAMES: usize = 32;
/// Side of the slow frame's target: every Vulkan device supports 4096-pixel framebuffers.
const SLOW_SIZE: i32 = 4096;
/// Translucent layers the GPU time of a slow frame is measured with.
const CALIBRATION_LAYERS: u32 = 64;
/// However fast the calibration frame was, the slow frame draws no more layers than this.
const MAX_SLOW_LAYERS: u32 = 4096;
/// How long the slow frame keeps the GPU busy: far longer than the CPU takes to record the
/// frames that fill the ring behind it (about a millisecond), on any GPU, because the number
/// of layers comes from a calibration frame.
const SLOW_FRAME: Duration = Duration::from_millis(40);

/// A colour of its own for frame `index` behind the slow one, exact in 8 bits.
fn burst_color(index: usize) -> Color32F {
    let level = |value: usize| value as f32 / 255.0;
    Color32F::new(level(8 * index), level(248 - 8 * index), level(128), 1.0)
}

/// The slow frame: the whole target cleared, covered by `layers` translucent grey layers, then
/// an opaque red square near its top-left corner.
fn slow_frame(
    renderer: &mut VulkanRenderer,
    target: &mut VulkanTarget<'_>,
    size: Size<i32, Physical>,
    layers: u32,
) -> Result<SyncPoint, VulkanError> {
    let mut frame = renderer.render(target, size, Transform::Normal)?;
    frame.clear(CLEAR, &[full_rect(size)])?;
    for _ in 0..layers {
        frame.draw_solid(full_rect(size), &[full_rect(size)], HALF_GREY)?;
    }
    frame.draw_solid(rect(16, 16, 32, 32), &[rect(0, 0, 32, 32)], RED)?;
    frame.finish()
}

/// How many layers make a [`slow_frame`] into `target` keep the GPU busy for about
/// [`SLOW_FRAME`], from what a frame of [`CALIBRATION_LAYERS`] takes after a first frame that
/// initialises the target. Returns the layers and the calibration frame's time.
fn slow_frame_layers(
    renderer: &mut VulkanRenderer,
    target: &mut VulkanTarget<'_>,
    size: Size<i32, Physical>,
) -> Result<(u32, Duration), Box<dyn Error>> {
    slow_frame(renderer, target, size, 0)?.wait()?;
    let started = Instant::now();
    slow_frame(renderer, target, size, CALIBRATION_LAYERS)?.wait()?;
    let calibration = started.elapsed();
    let per_layer = calibration.as_secs_f64() / f64::from(CALIBRATION_LAYERS);
    let layers = ((SLOW_FRAME.as_secs_f64() / per_layer).ceil() as u32).clamp(CALIBRATION_LAYERS, MAX_SLOW_LAYERS);
    Ok((layers, calibration))
}

/// The growable frame-slot ring. `BURST_FRAMES` frames are rendered without waiting in
/// between, the first slow enough that every slot is still in flight when the next frames
/// begin: the ring must grow rather than stall the CPU, stop at `MAX_FRAME_SLOTS` (the frame
/// after that waits for the slow one), and every frame must still produce its own pixels.
fn slot_ring_checks(
    renderer: &mut VulkanRenderer,
    report: &mut Report,
    gbm: &GbmDevice<DrmDeviceFd>,
    checker_tex: &VulkanTexture,
    size: Size<i32, Physical>,
) -> Result<(), Box<dyn Error>> {
    let modifiers: Vec<Modifier> = renderer
        .render_formats()
        .iter()
        .filter(|f| f.code == Fourcc::Argb8888)
        .map(|f| f.modifier)
        .collect();
    let mut alloc = GbmAllocator::new(gbm.clone(), GbmBufferFlags::RENDERING);
    let slow_bo = alloc.create_buffer(SLOW_SIZE as u32, SLOW_SIZE as u32, Fourcc::Argb8888, &modifiers)?;
    let mut slow_buf: Dmabuf = slow_bo.export()?;
    // Every frame behind the slow one has a target of its own, so frames in flight together
    // never draw into the same image.
    let mut burst_bos = Vec::with_capacity(BURST_FRAMES - 1);
    let mut burst_bufs: Vec<Dmabuf> = Vec::with_capacity(BURST_FRAMES - 1);
    for _ in 1..BURST_FRAMES {
        let bo = alloc.create_buffer(WIDTH as u32, HEIGHT as u32, Fourcc::Argb8888, &modifiers)?;
        burst_bufs.push(bo.export()?);
        burst_bos.push(bo);
    }

    // What a layer costs on this GPU: the slow frame then takes about `SLOW_FRAME` however
    // fast the GPU is.
    let slow_size: Size<i32, Physical> = Size::from((SLOW_SIZE, SLOW_SIZE));
    let mut slow_target = renderer.bind(&mut slow_buf)?;
    let (layers, calibration) = slow_frame_layers(renderer, &mut slow_target, slow_size)?;
    println!(
        "slow frame: {layers} layers of {SLOW_SIZE}x{SLOW_SIZE} ({CALIBRATION_LAYERS} layers took {calibration:.2?})"
    );

    // Import every target up front, so the burst only records and submits.
    let mut targets = burst_bufs
        .iter_mut()
        .map(|buf| renderer.bind(buf))
        .collect::<Result<Vec<_>, _>>()?;
    let initial = renderer.frame_slots();
    let mut ring = Vec::with_capacity(BURST_FRAMES);
    let mut syncs = Vec::with_capacity(BURST_FRAMES);
    let started = Instant::now();
    syncs.push(slow_frame(renderer, &mut slow_target, slow_size, layers)?);
    ring.push(renderer.frame_slots());
    for (index, target) in targets.iter_mut().enumerate() {
        let mut frame = renderer.render(target, size, Transform::Normal)?;
        frame.clear(burst_color(index), &[full_rect(size)])?;
        frame.render_texture_from_to(
            checker_tex,
            buffer_rect(4.0, 4.0),
            rect(40, 40, 32, 32),
            &[rect(0, 0, 32, 32)],
            &[],
            Transform::Normal,
            1.0,
        )?;
        frame.draw_solid(rect(4 * index as i32, 100, 4, 4), &[rect(0, 0, 4, 4)], WHITE)?;
        syncs.push(frame.finish()?);
        ring.push(renderer.frame_slots());
    }
    let recorded = started.elapsed();
    let grown = renderer.frame_slots();
    report.check(
        "slot ring: frames behind a slow one grow the ring instead of waiting",
        grown > initial,
        format!(
            "{initial} -> {grown} slots, after each frame {ring:?}; {BURST_FRAMES} frames recorded in {recorded:.2?}"
        ),
    );
    report.check(
        "slot ring: the ring stops growing at its maximum",
        grown <= MAX_FRAME_SLOTS,
        format!("{grown} slots, at most {MAX_FRAME_SLOTS}"),
    );
    let waited = syncs.iter().filter(|sync| sync.wait().is_ok()).count();
    report.check(
        "slot ring: every frame's sync point wait",
        waited == BURST_FRAMES,
        format!("{waited} of {BURST_FRAMES}"),
    );

    // The slow frame: its layers blend to 50% grey, its last draw is red.
    let corner = {
        let mapping = renderer.copy_framebuffer(&slow_target, Rectangle::from_size((64, 64).into()), Fourcc::Argb8888)?;
        renderer.map_texture(&mapping)?.to_vec()
    };
    let corner_pixel = |x: usize, y: usize| {
        let offset = (y * 64 + x) * 4;
        [corner[offset], corner[offset + 1], corner[offset + 2], corner[offset + 3]]
    };
    report.pixel("slot ring: slow frame's grey layers at (4,4)", corner_pixel(4, 4), bgra(0.5, 0.5, 0.5, 1.0), 2);
    report.pixel("slot ring: slow frame's red square at (20,20)", corner_pixel(20, 20), bgra(1.0, 0.0, 0.0, 1.0), 0);

    // Every other frame: its own clear colour, the checkerboard (descriptors from whichever
    // slot it got) and a white square at its own position.
    let mut matching = 0;
    let mut first_mismatch = String::new();
    for (index, target) in targets.iter().enumerate() {
        let data = readback(renderer, target)?;
        let [r, g, b, a] = burst_color(index).components();
        let background = bgra(r, g, b, a);
        let x = 4 * index as i32 + 1;
        let expected = [
            ((0, 0), background),
            ((WIDTH - 1, HEIGHT - 1), background),
            ((41, 41), bgra(1.0, 0.0, 0.0, 1.0)),
            ((49, 41), bgra(0.0, 1.0, 0.0, 1.0)),
            ((x, 101), bgra(1.0, 1.0, 1.0, 1.0)),
            ((x, 97), background),
        ];
        match expected
            .iter()
            .find(|((x, y), want)| !pixel_matches(pixel(&data, *x, *y), *want, 1))
        {
            None => matching += 1,
            Some(((x, y), want)) if first_mismatch.is_empty() => {
                first_mismatch = format!(
                    "; frame {} at ({x},{y}): got {:?}, expected {want:?}",
                    index + 1,
                    pixel(&data, *x, *y)
                );
            }
            Some(_) => {}
        }
    }
    report.check(
        "slot ring: every frame behind the slow one has its colour, texture and square",
        matching == targets.len(),
        format!("{matching} of {} frames{first_mismatch}", targets.len()),
    );

    // With the GPU idle again, frames go round the grown ring without adding to it.
    for target in targets.iter_mut().take(MAX_FRAME_SLOTS + 1) {
        let sync = {
            let mut frame = renderer.render(target, size, Transform::Normal)?;
            frame.clear(CLEAR, &[full_rect(size)])?;
            frame.finish()?
        };
        sync.wait()?;
    }
    report.check(
        "slot ring: an idle GPU reuses the ring instead of growing it",
        renderer.frame_slots() == grown,
        format!("{} slots after {} more frames", renderer.frame_slots(), MAX_FRAME_SLOTS + 1),
    );
    Ok(())
}

// ---- the backdrop blur (EFX.6) ---------------------------------------------------------------

/// What `S` holds outside the region a chain is told is valid: far from any scene value, so a tap
/// that read past the clamp would show at once (and a NaN read with weight 0 would too).
const BLUR_GARBAGE: f32 = 1000.0;

/// How far the GPU chain may be from the reference that stores FP16 as the device does, relative to
/// the value (contract 10.2 says 2e-3): three units in the last place of an FP16 value near 1 (9.8e-4
/// each), which covers the order the GPU adds four weighted taps in and the rounding of eleven passes
/// that differ by one unit now and then.
const BLUR_TOLERANCE: f32 = 3e-3;

/// The plans a chain is checked against: every level count with offsets from the gentlest to the
/// largest, and the fractional ones the worked plans of the design use.
const BLUR_OFFSETS: [f32; 5] = [0.5, 1.0, 1.93, 3.0, 4.0];

/// A small deterministic generator for the test scenes.
struct Xorshift(u64);

impl Xorshift {
    /// The next value in `[0, 1)`.
    fn next(&mut self) -> f32 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 >> 40) as f32 / 16_777_216.0
    }
}

/// The five images of contract 10.2 (an impulse, a split, a gradient, seeded noise and HDR values)
/// and a constant one, `w` x `h`.
fn blur_scenes(w: usize, h: usize) -> Vec<(&'static str, reference::Image)> {
    let mut rng = Xorshift(0x9e37_79b9_7f4a_7c15);
    let (fw, fh) = (w as f32, h as f32);
    let impulse = reference::Image::from_fn(w, h, |x, y| {
        [if (x, y) == (w / 2 + 1, h / 2 - 1) { 1.0 } else { 0.0 }; 3]
    });
    let split = reference::Image::from_fn(w, h, |x, _| if x < w / 2 { [0.2; 3] } else { [3.0; 3] });
    let gradient = reference::Image::from_fn(w, h, |x, y| [x as f32 / fw, y as f32 / fh, (x + y) as f32 / (fw + fh)]);
    let noise = reference::Image::from_fn(w, h, |_, _| [rng.next(), rng.next(), rng.next()]);
    let hdr = reference::Image::from_fn(w, h, |_, _| {
        [rng.next(), rng.next(), rng.next()].map(|v| 10f32.powf(v * 3.0 - 1.5))
    });
    let constant = reference::Image::filled(w, h, [0.25, 1.0, 5.0]);
    vec![
        ("impulse", impulse),
        ("split", split),
        ("gradient", gradient),
        ("noise", noise),
        ("hdr", hdr),
        ("constant", constant),
    ]
}

/// A plan with the numbers the chain reads.
fn chain_plan(levels: u32, offset: f32) -> BlurPlan {
    BlurPlan {
        levels,
        offset,
        reach: super::blur::plan::support_for(levels, offset),
        target: 0.0,
    }
}

/// Reads an FP16 texture back as RGBA floats, `w` x `h` from its corner.
fn read_fp16(
    renderer: &mut VulkanRenderer,
    texture: &VulkanTexture,
    w: i32,
    h: i32,
) -> Result<Vec<[f32; 4]>, Box<dyn Error>> {
    let mapping = renderer.copy_texture(texture, Rectangle::from_size((w, h).into()), Fourcc::Abgr16161616f)?;
    let data = renderer.map_texture(&mapping)?;
    Ok(data
        .chunks_exact(8)
        .map(|p| [0, 1, 2, 3].map(|i| f16_to_f32(u16::from_le_bytes([p[2 * i], p[2 * i + 1]]))))
        .collect())
}

/// Draws `scene` into `S` of `images` exactly (an opaque copy, in the default colour state, which
/// passes FP16 through), and [`BLUR_GARBAGE`] over the rest of the allocation.
fn fill_scene(
    renderer: &mut VulkanRenderer,
    images: &mut BlurImages,
    scene: &reference::Image,
) -> Result<(), Box<dyn Error>> {
    let size = images.size();
    let (w, h) = (size.w as usize, size.h as usize);
    let mut pixels = vec![[BLUR_GARBAGE, BLUR_GARBAGE, BLUR_GARBAGE, 1.0]; w * h];
    for y in 0..scene.h {
        for x in 0..scene.w {
            let c = scene.at(x, y);
            pixels[y * w + x] = [c[0], c[1], c[2], 1.0];
        }
    }
    let (bytes, _) = encode_f16(&pixels);
    let source = renderer.import_memory(&bytes, Fourcc::Abgr16161616f, Size::from((w as i32, h as i32)), false)?;
    renderer.set_output_color(OutputColorState::SDR);
    let mut target = renderer.bind(images.scene_mut())?;
    let mut frame = renderer.render(&mut target, size, Transform::Normal)?;
    frame.render_texture_from_to(
        &source,
        buffer_rect(w as f64, h as f64),
        full_rect(size),
        &[full_rect(size)],
        &[full_rect(size)],
        Transform::Normal,
        1.0,
    )?;
    let _ = frame.finish()?;
    Ok(())
}

/// The largest error of `got` (the RGBA of a level 1 of `w` x `h`) against the reference `want`,
/// relative to the reference's value (absolute below 1e-3), and where it is.
fn worst_error(got: &[[f32; 4]], want: &reference::Image) -> (f32, String) {
    let mut worst = (0.0f32, String::new());
    for y in 0..want.h {
        for x in 0..want.w {
            let (g, w) = (got[y * want.w + x], want.at(x, y));
            for k in 0..3 {
                let err = (g[k] - w[k]).abs() / w[k].abs().max(1e-3);
                if err > worst.0 || err.is_nan() {
                    worst = (
                        if err.is_nan() { f32::INFINITY } else { err },
                        format!("({x},{y}).{k}: {} vs {}", g[k], w[k]),
                    );
                }
            }
            if (g[3] - 1.0).abs() > 1e-3 {
                worst = (f32::INFINITY, format!("({x},{y}) alpha {}", g[3]));
            }
        }
    }
    worst
}

/// How a GPU stores a float into an FP16 target: to nearest, or toward zero (the ROP of the GPU this
/// was written on truncates: the chain then loses up to one unit in the last place of a value per
/// pass, about 5e-4 of it on average, and over the eleven passes of six levels a few per mille,
/// always downwards). Invisible in a blur, but more than a bound of 2e-3 against an FP32
/// reference can take, so the test measures the device and runs the reference through the same
/// rounding after every pass ([`reference_on_device`]).
#[derive(Clone, Copy, Debug)]
struct Fp16Store {
    /// A float written to an FP16 target loses its low bits rather than being rounded.
    toward_zero: bool,
}

impl Fp16Store {
    /// `v` as an FP16 target holds it.
    fn store(self, v: f32) -> f32 {
        let bits = f32_to_f16(v);
        let nearest = f16_to_f32(bits);
        if self.toward_zero && nearest.abs() > v.abs() {
            f16_to_f32(bits - 1)
        } else {
            nearest
        }
    }

    /// `image` as an FP16 target holds it.
    fn stored(self, mut image: reference::Image) -> reference::Image {
        for texel in &mut image.px {
            *texel = texel.map(|v| self.store(v));
        }
        image
    }
}

/// The reference chain as this device runs it: `reference.rs`'s passes with the device's FP16
/// storage after every one. (`reference::blur` in FP32 is the ground truth; this is the ground
/// truth of the hardware, so what is left between the GPU and it is a real error.)
fn reference_on_device(scene: &reference::Image, plan: &BlurPlan, store: Fp16Store) -> reference::Image {
    let mut sizes = vec![(scene.w, scene.h)];
    let mut levels = vec![store.stored(scene.clone())];
    for _ in 0..plan.levels {
        let next = store.stored(reference::down_pass(levels.last().expect("level 0"), plan.offset));
        sizes.push((next.w, next.h));
        levels.push(next);
    }
    let mut image = levels.pop().expect("the deepest level");
    for level in (1..plan.levels as usize).rev() {
        image = store.stored(reference::up_pass(&image, plan.offset, sizes[level].0, sizes[level].1));
    }
    image
}

/// Measures the device: what it stores for a float between two FP16 values (`1 + 0.75 * 2^-10` is
/// `1` truncated and `1 + 2^-10` rounded).
fn measure_fp16_store(renderer: &mut VulkanRenderer) -> Result<Fp16Store, Box<dyn Error>> {
    renderer.set_output_color(OutputColorState::SDR);
    let size: Size<i32, Physical> = Size::from((4, 4));
    let mut texture = renderer.create_buffer(Fourcc::Abgr16161616f, Size::from((4, 4)))?;
    {
        let mut target = renderer.bind(&mut texture)?;
        let mut frame = renderer.render(&mut target, size, Transform::Normal)?;
        let probe = 1.0 + 0.75 * 2f32.powi(-10);
        frame.draw_solid(
            full_rect(size),
            &[full_rect(size)],
            Color32F::new(probe, probe, probe, 1.0),
        )?;
        let _ = frame.finish()?;
    }
    let stored = read_fp16(renderer, &texture, 4, 4)?[0][0];
    Ok(Fp16Store {
        toward_zero: stored == 1.0,
    })
}

/// The blur's GPU tests (contract 10.2 and 4.8): the chain against the CPU reference, the
/// composite against the look, the working state, and the no-stall promise.
fn blur_checks(renderer: &mut VulkanRenderer, report: &mut Report, path: &Path) -> Result<(), Box<dyn Error>> {
    report.check(
        "the device can run the blur (FP16 offscreen targets)",
        renderer.blur_supported(),
        "",
    );
    if !renderer.blur_supported() {
        return Ok(());
    }
    let store = measure_fp16_store(renderer)?;
    println!(
        "blur: this device stores a float into an FP16 target {}",
        if store.toward_zero { "toward zero" } else { "to nearest" }
    );
    blur_chain_checks(renderer, report, store)?;
    backdrop_checks(renderer, report)?;
    working_state_checks(renderer, report)?;
    // The stall checks need a ring that has not grown yet: a renderer of their own.
    let mut fresh = create_renderer(path)?;
    blur_stall_checks(&mut fresh, report, store)?;
    blur_timing(renderer, report)?;
    Ok(())
}

/// The chain against `reference.rs`: six images, every level count with five offsets, on images
/// that fill their allocation and on ones that leave a margin full of garbage.
fn blur_chain_checks(
    renderer: &mut VulkanRenderer,
    report: &mut Report,
    store: Fp16Store,
) -> Result<(), Box<dyn Error>> {
    let plans: Vec<BlurPlan> = (1..=6)
        .flat_map(|levels| BLUR_OFFSETS.map(|offset| chain_plan(levels, offset)))
        .collect();
    for (w, h) in [(64usize, 64usize), (61, 45)] {
        let scenes = blur_scenes(w, h);
        let mut images = (1..=6)
            .map(|levels| renderer.blur_images(Size::from((w as i32, h as i32)), levels))
            .collect::<Result<Vec<_>, _>>()?;
        let mut worst = vec![(0.0f32, String::new()); scenes.len()];
        let mut worst_device = vec![(0.0f32, String::new()); scenes.len()];
        for plan in &plans {
            let images = &mut images[plan.levels as usize - 1];
            for (k, (_, scene)) in scenes.iter().enumerate() {
                fill_scene(renderer, images, scene)?;
                renderer.blur_chain(images, plan, Size::from((w as i32, h as i32)))?;
                let (w1, h1) = BlurPlan::level_size((w as u32, h as u32), 1);
                let got = read_fp16(renderer, images.backdrop(), w1 as i32, h1 as i32)?;
                let (err, at) = worst_error(&got, &reference::blur(scene, plan));
                if err > worst[k].0 {
                    worst[k] = (err, format!("P{} o{} at {at}", plan.levels, plan.offset));
                }
                let (err, at) = worst_error(&got, &reference_on_device(scene, plan, store));
                if err > worst_device[k].0 {
                    worst_device[k] = (err, format!("P{} o{} at {at}", plan.levels, plan.offset));
                }
            }
        }
        for (((name, _), (err, at)), (err_device, at_device)) in scenes.iter().zip(&worst).zip(&worst_device) {
            report.check(
                &format!("GPU blur equals the reference: {name} {w}x{h}, {} plans", plans.len()),
                *err_device <= BLUR_TOLERANCE,
                format!(
                    "worst error {err_device:.2e} against the reference with this device's FP16 stores \
                     (tolerance {BLUR_TOLERANCE:.0e}) at {at_device}; against the FP32 reference {err:.2e} at {at}"
                ),
            );
        }
    }

    // What the chain refuses.
    let mut images = renderer.blur_images(Size::from((64, 64)), 2)?;
    let undrawn = renderer.blur_chain(&images, &chain_plan(2, 1.0), Size::from((64, 64)));
    report.check(
        "a chain over a scene nobody drew is refused",
        undrawn.is_err(),
        format!("{undrawn:?}"),
    );
    fill_scene(renderer, &mut images, &reference::Image::filled(64, 64, [0.5; 3]))?;
    let deep = renderer.blur_chain(&images, &chain_plan(3, 1.0), Size::from((64, 64)));
    let big = renderer.blur_chain(&images, &chain_plan(2, 1.0), Size::from((65, 64)));
    let empty = renderer.blur_chain(&images, &chain_plan(2, 1.0), Size::from((0, 64)));
    report.check(
        "a plan deeper than the images, or a region larger or empty, is refused",
        deep.is_err() && big.is_err() && empty.is_err(),
        format!("{deep:?}; {big:?}; {empty:?}"),
    );
    let none = renderer.blur_images(Size::from((0, 8)), 2);
    let many = renderer.blur_images(Size::from((8, 8)), 7);
    report.check(
        "images of no size or seven levels are refused",
        none.is_err() && many.is_err(),
        "",
    );
    report.check(
        "images of 100x37 at three levels are rounded up and counted",
        {
            let i = renderer.blur_images(Size::from((100, 37)), 3)?;
            i.size() == Size::from((104, 40))
                && i.levels() == 3
                && i.bytes() == 8 * (104 * 40 + 52 * 20 + 26 * 10 + 13 * 5)
        },
        "",
    );
    Ok(())
}

/// A scene with highlights, the one the composite checks blur.
fn backdrop_scene() -> reference::Image {
    reference::Image::from_fn(64, 64, |x, y| {
        [
            1.6 * x as f32 / 64.0,
            0.8 * y as f32 / 64.0,
            0.3 + 0.5 * x as f32 / 64.0,
        ]
    })
}

/// The composite: `draw_backdrop` against `look_reference` over the reference chain, into the
/// working state, an 8-bit SDR target and an FP16 PQ one; with damage, alpha and a rounded clip.
fn backdrop_checks(renderer: &mut VulkanRenderer, report: &mut Report) -> Result<(), Box<dyn Error>> {
    let scene = backdrop_scene();
    let plan = chain_plan(2, 1.93);
    let b_ref = reference::blur(&scene, &plan);
    let composite = reference::composite(&b_ref, 64, 64);
    let mut images = renderer.blur_images(Size::from((64, 64)), 2)?;
    fill_scene(renderer, &mut images, &scene)?;
    renderer.blur_chain(&images, &plan, Size::from((64, 64)))?;

    let hyprland = BlurLook {
        noise: 0.0117,
        brightness: 0.8172,
        contrast: 0.8916,
        vibrancy: 0.1696,
        vibrancy_darkness: 0.0,
    };
    let hdr_state = OutputColorState::hdr(None, None, None, 203.0, SdrTransfer::Gamma22);
    let target_size: Size<i32, Physical> = Size::from((96, 80));
    let (at_x, at_y) = (8, 4);
    let region = rect(at_x, at_y, 64, 64);
    let src = Rectangle::<f64, BufferCoord>::new((0.0, 0.0).into(), (32.0, 32.0).into());
    // What the look makes of the reference's composite at a target pixel.
    let looked = |i: usize, j: usize, look: &BlurLook| {
        blur::look_reference(
            composite.at(i, j),
            look,
            ((at_x as usize + i) as u32, (at_y as usize + j) as u32),
        )
    };
    let [clear_r, clear_g, clear_b, _] = CLEAR.components();
    let clear_rgb = [clear_r, clear_g, clear_b];

    // (a) Into the working state itself (FP16, linear, 1.0 = SDR white), damage everywhere.
    for (name, look) in [
        ("neutral look", BlurLook::NEUTRAL),
        ("the default look with grain", hyprland),
    ] {
        let output = OutputColorState::SDR;
        let working = blur::working_state(&output);
        renderer.set_output_color(working);
        let mut target_tex = renderer.create_buffer(Fourcc::Abgr16161616f, Size::from((96, 80)))?;
        {
            let mut target = renderer.bind(&mut target_tex)?;
            let mut frame = renderer.render(&mut target, target_size, Transform::Normal)?;
            frame.clear(CLEAR, &[full_rect(target_size)])?;
            frame.set_source_color(working.description);
            frame.draw_backdrop(images.backdrop(), src, region, &[rect(0, 0, 64, 64)], &look, 1.0)?;
            let _ = frame.finish()?;
        }
        let got = read_fp16(renderer, &target_tex, 96, 80)?;
        let mut worst = (0.0f32, (0, 0));
        for j in 0..64 {
            for i in 0..64 {
                let want = looked(i, j, &look);
                let g = got[(at_y as usize + j) * 96 + at_x as usize + i];
                for k in 0..3 {
                    let err = (g[k] - want[k]).abs() / want[k].abs().max(1e-3);
                    if err > worst.0 {
                        worst = (err, (i, j));
                    }
                }
            }
        }
        report.check(
            &format!("backdrop composite into the working state equals look_reference: {name}"),
            worst.0 <= 3e-3,
            format!("worst error {:.2e} at {:?} (tolerance 3e-3)", worst.0, worst.1),
        );
        let clear_linear = blur::to_working(&output, &ImageDescription::SDR_SRGB, clear_rgb);
        report.pixel_f32(
            &format!("backdrop composite leaves what it does not cover alone: {name}"),
            got[0],
            [clear_linear[0], clear_linear[1], clear_linear[2], 1.0],
            2e-3,
        );
    }

    // (b) Onto the real encodings: 8-bit SDR (gamma 2.2 and sRGB curves) and FP16 PQ.
    let outputs = [
        ("SDR gamma 2.2", OutputColorState::SDR, Fourcc::Argb8888),
        (
            "SDR sRGB",
            OutputColorState {
                sdr_transfer: SdrTransfer::Srgb,
                ..OutputColorState::SDR
            },
            Fourcc::Argb8888,
        ),
        ("HDR PQ", hdr_state, Fourcc::Abgr16161616f),
    ];
    for (name, output, format) in outputs {
        let working = blur::working_state(&output);
        renderer.set_output_color(output);
        let mut target_tex = renderer.create_buffer(format, Size::from((96, 80)))?;
        {
            let mut target = renderer.bind(&mut target_tex)?;
            let mut frame = renderer.render(&mut target, target_size, Transform::Normal)?;
            frame.clear(CLEAR, &[full_rect(target_size)])?;
            frame.set_source_color(working.description);
            frame.draw_backdrop(images.backdrop(), src, region, &[rect(0, 0, 64, 64)], &hyprland, 1.0)?;
            let _ = frame.finish()?;
        }
        let mut worst = (0.0f32, (0, 0));
        let read: Vec<[f32; 4]> = if format == Fourcc::Argb8888 {
            let mapping =
                renderer.copy_texture(&target_tex, Rectangle::from_size((96, 80).into()), Fourcc::Argb8888)?;
            let data = renderer.map_texture(&mapping)?;
            data.chunks_exact(4)
                .map(|p| [p[2], p[1], p[0], p[3]].map(|v| f32::from(v) / 255.0))
                .collect()
        } else {
            read_fp16(renderer, &target_tex, 96, 80)?
        };
        let tolerance = if format == Fourcc::Argb8888 { 2.5 / 255.0 } else { 2e-3 };
        for j in 0..64 {
            for i in 0..64 {
                let want = blur::from_working(&output, looked(i, j, &hyprland));
                let g = read[(at_y as usize + j) * 96 + at_x as usize + i];
                for k in 0..3 {
                    let err = (g[k] - want[k].clamp(0.0, 1.0)).abs();
                    if err > worst.0 {
                        worst = (err, (i, j));
                    }
                }
            }
        }
        report.check(
            &format!("backdrop composite on {name} equals the CPU model (look, then the output's encoding)"),
            worst.0 <= tolerance,
            format!(
                "worst error {:.2e} at {:?} (tolerance {tolerance:.2e})",
                worst.0, worst.1
            ),
        );
    }

    // (c) Damage, alpha and a rounded clip, on the HDR output: only the damaged rectangles are
    // drawn, at half alpha over the clear colour, the clip cuts the corner, and the renderer
    // counts exactly the scissored area.
    renderer.set_output_color(hdr_state);
    let working = blur::working_state(&hdr_state);
    let mut target_tex = renderer.create_buffer(Fourcc::Abgr16161616f, Size::from((96, 80)))?;
    let damage = [rect(0, 0, 40, 20), rect(30, 40, 20, 24)];
    let _ = renderer.take_stats();
    {
        let mut target = renderer.bind(&mut target_tex)?;
        let mut frame = renderer.render(&mut target, target_size, Transform::Normal)?;
        frame.clear(CLEAR, &[full_rect(target_size)])?;
        frame.set_source_color(working.description);
        frame.set_corner_clip(Some(CornerClip::uniform(region, 12.0)));
        frame.draw_backdrop(images.backdrop(), src, region, &damage, &hyprland, 0.5)?;
        let _ = frame.finish()?;
    }
    let stats = renderer.take_stats();
    report.check(
        "backdrop draws are scissored to the damage rectangles",
        stats.backdrop.draws == 2 && stats.backdrop.area == 40 * 20 + 20 * 24,
        format!("{:?}", stats.backdrop),
    );
    let got = read_fp16(renderer, &target_tex, 96, 80)?;
    let clear_px = math::convert_pixel(
        &math::conversion(&ImageDescription::SDR_SRGB, &hdr_state),
        CLEAR.components(),
    );
    let at = |x: i32, y: i32| got[(y * 96 + x) as usize];
    let half = |i: usize, j: usize| {
        let c = blur::from_working(&hdr_state, looked(i, j, &hyprland));
        [0, 1, 2].map(|k| 0.5 * c[k] + 0.5 * clear_px[k])
    };
    let inside = half(20, 10);
    report.pixel_f32(
        "a half-transparent backdrop blends over what is there (inside the damage)",
        at(at_x + 20, at_y + 10),
        [inside[0], inside[1], inside[2], 1.0],
        4e-3,
    );
    report.pixel_f32(
        "nothing is drawn outside the damage",
        at(at_x + 50, at_y + 10),
        clear_px,
        2e-3,
    );
    report.pixel_f32(
        "the rounded clip cuts the backdrop's corner",
        at(at_x, at_y),
        clear_px,
        2e-3,
    );
    let second = half(40, 50);
    report.pixel_f32(
        "the second damage rectangle is drawn (and the first one's neighbour is not)",
        at(at_x + 40, at_y + 50),
        [second[0], second[1], second[2], 1.0],
        4e-3,
    );
    report.pixel_f32(
        "...between the two damage rectangles",
        at(at_x + 10, at_y + 30),
        clear_px,
        2e-3,
    );
    Ok(())
}

/// The scene enters the working state and leaves it again: sRGB, gamma 2.2, PQ and HLG sources on
/// SDR and PQ outputs, on the GPU, against `to_working`, `from_working` and the direct conversion.
fn working_state_checks(renderer: &mut VulkanRenderer, report: &mut Report) -> Result<(), Box<dyn Error>> {
    let mut gamma = ImageDescription::SDR_SRGB;
    gamma.transfer = TransferFunction::Gamma22;
    let mut hlg = ImageDescription::HDR_PQ_BT2020;
    hlg.transfer = TransferFunction::Hlg;
    hlg.luminance = Luminance::HLG;
    let sources = [
        ("sRGB", ImageDescription::SDR_SRGB),
        ("gamma 2.2", gamma),
        ("PQ", ImageDescription::HDR_PQ_BT2020),
        ("HLG", hlg),
    ];
    let outputs = [
        ("SDR gamma 2.2", OutputColorState::SDR, Fourcc::Argb8888),
        (
            "SDR sRGB",
            OutputColorState {
                sdr_transfer: SdrTransfer::Srgb,
                ..OutputColorState::SDR
            },
            Fourcc::Argb8888,
        ),
        (
            "HDR PQ",
            OutputColorState::hdr(None, None, None, 203.0, SdrTransfer::Gamma22),
            Fourcc::Abgr16161616f,
        ),
    ];
    let colours = [
        [0.2, 0.4, 0.6],
        [0.5, 0.5, 0.5],
        [0.05, 0.6, 0.3],
        [0.9, 0.9, 0.9],
        [0.0, 0.0, 0.0],
        [0.7, 0.1, 0.2],
    ];
    let size: Size<i32, Physical> = Size::from((4 * colours.len() as i32, 4));
    let mut worst_in = 0.0f32;
    // The worst error leaving the working state, onto 8-bit SDR and onto FP16 PQ targets.
    let (mut worst_8bit, mut worst_pq) = (0.0f32, 0.0f32);
    for (_, output, format) in &outputs {
        let working = blur::working_state(output);
        for (_, source) in &sources {
            // Into the working state: each colour as a solid tagged with the source.
            renderer.set_output_color(working);
            let mut scene_tex = renderer.create_buffer(Fourcc::Abgr16161616f, Size::from((size.w, size.h)))?;
            {
                let mut target = renderer.bind(&mut scene_tex)?;
                let mut frame = renderer.render(&mut target, size, Transform::Normal)?;
                for (n, rgb) in colours.iter().enumerate() {
                    frame.set_source_color(*source);
                    frame.draw_solid(
                        rect(4 * n as i32, 0, 4, 4),
                        &[rect(0, 0, 4, 4)],
                        Color32F::new(rgb[0], rgb[1], rgb[2], 1.0),
                    )?;
                }
                let _ = frame.finish()?;
            }
            let lin = read_fp16(renderer, &scene_tex, size.w, size.h)?;
            for (n, rgb) in colours.iter().enumerate() {
                let want = blur::to_working(output, source, *rgb);
                let g = lin[size.w as usize + 4 * n + 1];
                for k in 0..3 {
                    worst_in = worst_in.max((g[k] - want[k]).abs() / want[k].abs().max(1e-2));
                }
            }
            // Out of it: the working texture drawn onto the output, tagged with its description.
            renderer.set_output_color(*output);
            let mut out_tex = renderer.create_buffer(*format, Size::from((size.w, size.h)))?;
            {
                let mut target = renderer.bind(&mut out_tex)?;
                let mut frame = renderer.render(&mut target, size, Transform::Normal)?;
                frame.set_source_color(working.description);
                frame.render_texture_from_to(
                    &scene_tex,
                    buffer_rect(f64::from(size.w), f64::from(size.h)),
                    full_rect(size),
                    &[full_rect(size)],
                    &[full_rect(size)],
                    Transform::Normal,
                    1.0,
                )?;
                let _ = frame.finish()?;
            }
            let read: Vec<[f32; 4]> = if *format == Fourcc::Argb8888 {
                let mapping = renderer.copy_texture(
                    &out_tex,
                    Rectangle::from_size((size.w, size.h).into()),
                    Fourcc::Argb8888,
                )?;
                let data = renderer.map_texture(&mapping)?;
                data.chunks_exact(4)
                    .map(|p| [p[2], p[1], p[0], p[3]].map(|v| f32::from(v) / 255.0))
                    .collect()
            } else {
                read_fp16(renderer, &out_tex, size.w, size.h)?
            };
            for (n, rgb) in colours.iter().enumerate() {
                let direct = math::convert_pixel(&math::conversion(source, output), [rgb[0], rgb[1], rgb[2], 1.0]);
                let g = read[size.w as usize + 4 * n + 1];
                for k in 0..3 {
                    let err = (g[k] - direct[k].clamp(0.0, 1.0)).abs();
                    if *format == Fourcc::Argb8888 {
                        worst_8bit = worst_8bit.max(err);
                    } else {
                        worst_pq = worst_pq.max(err);
                    }
                }
            }
        }
    }
    report.check(
        "the scene enters the working state on the GPU as to_working says (sRGB, gamma 2.2, PQ, HLG; SDR, PQ)",
        worst_in <= 1.5e-3,
        format!("worst relative error {worst_in:.2e} (FP16 storage, tolerance 1.5e-3)"),
    );
    report.check(
        "...and leaves it as the direct conversion does (8-bit within 1.5/255, FP16 PQ within 1e-3)",
        worst_8bit <= 1.5 / 255.0 && worst_pq <= 1e-3,
        format!("worst absolute error {worst_8bit:.2e} on 8-bit SDR targets, {worst_pq:.2e} on FP16 PQ ones"),
    );
    Ok(())
}

/// Jobs behind a slow frame: the GPU has not caught up, so the ring must grow and the CPU must
/// not wait (the renderer counts the times it had to).
fn blur_stall_checks(
    renderer: &mut VulkanRenderer,
    report: &mut Report,
    store: Fp16Store,
) -> Result<(), Box<dyn Error>> {
    renderer.set_output_color(OutputColorState::SDR);
    let slow_size: Size<i32, Physical> = Size::from((SLOW_SIZE, SLOW_SIZE));
    let mut slow_tex = renderer.create_buffer(Fourcc::Argb8888, Size::from((SLOW_SIZE, SLOW_SIZE)))?;
    let mut slow_target = renderer.bind(&mut slow_tex)?;
    let (layers, _) = slow_frame_layers(renderer, &mut slow_target, slow_size)?;

    // Eight chains: what a turn at the budget of six jobs plus a little more asks of the ring.
    let plan = BlurPlan::new(24.0, 3, 1.5);
    let scene = blur_scenes(256, 256).remove(3).1;
    let valid: Size<i32, Physical> = Size::from((256, 256));
    let mut images = (0..8)
        .map(|_| renderer.blur_images(valid, plan.levels))
        .collect::<Result<Vec<_>, _>>()?;
    for image in &mut images {
        fill_scene(renderer, image, &scene)?;
    }
    renderer.wait_timeline(renderer.last_submitted)?;
    let (blocked, slots) = (renderer.blocked_waits(), renderer.frame_slots());
    let slow = slow_frame(renderer, &mut slow_target, slow_size, layers)?;
    let started = Instant::now();
    for image in &images {
        renderer.blur_chain(image, &plan, valid)?;
    }
    let recorded = started.elapsed();
    let in_flight = !sync_is_signaled(&slow);
    report.check(
        "eight blur chains behind a slow frame record without a CPU wait",
        renderer.blocked_waits() == blocked && in_flight && renderer.frame_slots() >= 9,
        format!(
            "{} waits, slow frame still running: {in_flight}, ring {slots} -> {} slots (the slow frame and eight chains are nine \
             in flight), recorded in {recorded:.2?}",
            renderer.blocked_waits() - blocked,
            renderer.frame_slots()
        ),
    );
    slow.wait()?;
    let want = reference_on_device(&scene, &plan, store);
    let (w1, h1) = BlurPlan::level_size((256, 256), 1);
    let mut worst = 0.0f32;
    for image in &images {
        let got = read_fp16(renderer, image.backdrop(), w1 as i32, h1 as i32)?;
        worst = worst.max(worst_error(&got, &want).0);
    }
    report.check(
        "...and every one of the eight is right",
        worst <= BLUR_TOLERANCE,
        format!("worst error {worst:.2e}"),
    );

    // A turn of the design: six jobs (the scene drawn into S, then the chain) and the display
    // frame that composites the first, all behind the slow frame.
    let hdr_state = OutputColorState::hdr(None, None, None, 203.0, SdrTransfer::Gamma22);
    let working = blur::working_state(&hdr_state);
    let (left, right) = ([0.05, 0.3, 0.8], [0.9, 0.6, 0.1]);
    let (lin_l, lin_r) = (
        blur::to_working(&hdr_state, &ImageDescription::SDR_SRGB, left),
        blur::to_working(&hdr_state, &ImageDescription::SDR_SRGB, right),
    );
    let split = reference::Image::from_fn(256, 256, |x, _| if x < 128 { lin_l } else { lin_r });
    let want = reference::blur(&split, &plan);
    let blocked = renderer.blocked_waits();
    let slots = renderer.frame_slots();
    let slow = slow_frame(renderer, &mut slow_target, slow_size, layers)?;
    let started = Instant::now();
    renderer.set_output_color(working);
    for image in images.iter_mut().take(6) {
        {
            let mut target = renderer.bind(image.scene_mut())?;
            let mut frame = renderer.render(&mut target, valid, Transform::Normal)?;
            let l = Color32F::new(left[0], left[1], left[2], 1.0);
            let r = Color32F::new(right[0], right[1], right[2], 1.0);
            frame.draw_solid(rect(0, 0, 128, 256), &[rect(0, 0, 128, 256)], l)?;
            frame.draw_solid(rect(128, 0, 128, 256), &[rect(0, 0, 128, 256)], r)?;
            let _ = frame.finish()?;
        }
        renderer.blur_chain(image, &plan, valid)?;
    }
    renderer.set_output_color(hdr_state);
    let mut display = renderer.create_buffer(Fourcc::Abgr16161616f, Size::from((256, 256)))?;
    {
        let mut target = renderer.bind(&mut display)?;
        let mut frame = renderer.render(&mut target, valid, Transform::Normal)?;
        frame.set_source_color(working.description);
        let src = Rectangle::<f64, BufferCoord>::from_size((128.0, 128.0).into());
        frame.draw_backdrop(
            images[0].backdrop(),
            src,
            full_rect(valid),
            &[full_rect(valid)],
            &BlurLook::NEUTRAL,
            1.0,
        )?;
        let _ = frame.finish()?;
    }
    let recorded = started.elapsed();
    report.check(
        "a turn of six jobs (scene into S, then the chain) and the display frame records without a CPU wait",
        renderer.blocked_waits() == blocked,
        format!(
            "{} waits, slots {slots} -> {}, recorded in {recorded:.2?}",
            renderer.blocked_waits() - blocked,
            renderer.frame_slots()
        ),
    );
    slow.wait()?;
    let got = read_fp16(renderer, &display, 256, 256)?;
    let composite = reference::composite(&want, 256, 256);
    let mut worst = 0.0f32;
    for (x, y) in [
        (10usize, 10usize),
        (127, 100),
        (128, 100),
        (200, 250),
        (0, 255),
        (255, 0),
    ] {
        let want = blur::from_working(&hdr_state, composite.at(x, y));
        let g = got[y * 256 + x];
        for k in 0..3 {
            worst = worst.max((g[k] - want[k].clamp(0.0, 1.0)).abs());
        }
    }
    report.check(
        "...and the frame shows the blur of the scene the job drew (HDR PQ, FP16)",
        worst <= 2e-3,
        format!("worst absolute error {worst:.2e} at six pixels"),
    );
    Ok(())
}

/// What a chain and a full-screen composite cost on this GPU at 3840x2160, for the record (no
/// threshold: the budgets of the design are checked on the real machine).
fn blur_timing(renderer: &mut VulkanRenderer, report: &mut Report) -> Result<(), Box<dyn Error>> {
    const RUNS: u32 = 100;
    let size: Size<i32, Physical> = Size::from((3840, 2160));
    renderer.set_output_color(OutputColorState::hdr(None, None, None, 203.0, SdrTransfer::Gamma22));
    let mut timings = Vec::new();
    for levels in 1..=6 {
        let mut images = renderer.blur_images(size, levels)?;
        {
            let mut target = renderer.bind(images.scene_mut())?;
            let mut frame = renderer.render(&mut target, size, Transform::Normal)?;
            frame.clear(CLEAR, &[full_rect(size)])?;
            frame.draw_solid(rect(900, 500, 1200, 900), &[rect(0, 0, 1200, 900)], WHITE)?;
            let _ = frame.finish()?;
        }
        let plan = chain_plan(levels, 1.5);
        renderer.blur_chain(&images, &plan, size)?;
        renderer.wait_timeline(renderer.last_submitted)?;
        let started = Instant::now();
        for _ in 0..RUNS {
            renderer.blur_chain(&images, &plan, size)?;
        }
        renderer.wait_timeline(renderer.last_submitted)?;
        timings.push(started.elapsed().as_secs_f64() * 1000.0 / f64::from(RUNS));
        if levels == 3 {
            // The composite of a fully damaged full-screen backdrop, 8-bit target.
            renderer.set_output_color(OutputColorState::SDR);
            let working = blur::working_state(&OutputColorState::SDR);
            let mut tex = renderer.create_buffer(Fourcc::Argb8888, Size::from((3840, 2160)))?;
            let mut target = renderer.bind(&mut tex)?;
            let src = Rectangle::<f64, BufferCoord>::from_size((1920.0, 1080.0).into());
            let look = BlurLook {
                noise: 0.0117,
                brightness: 0.8172,
                contrast: 0.8916,
                vibrancy: 0.1696,
                vibrancy_darkness: 0.0,
            };
            let mut sync = SyncPoint::signaled();
            let started = Instant::now();
            for _ in 0..RUNS {
                let mut frame = renderer.render(&mut target, size, Transform::Normal)?;
                frame.set_source_color(working.description);
                frame.draw_backdrop(images.backdrop(), src, full_rect(size), &[full_rect(size)], &look, 1.0)?;
                sync = frame.finish()?;
            }
            sync.wait()?;
            let composite = started.elapsed().as_secs_f64() * 1000.0 / f64::from(RUNS);
            report.check(
                "timing: a full-screen backdrop composite (3840x2160, default look)",
                true,
                format!("{composite:.3} ms per frame, wall clock over {RUNS} frames"),
            );
            renderer.set_output_color(OutputColorState::hdr(None, None, None, 203.0, SdrTransfer::Gamma22));
        }
    }
    report.check(
        "timing: the blur chain over 3840x2160 (levels 1 to 6)",
        true,
        format!(
            "{} ms per chain, wall clock over {RUNS} back-to-back chains",
            timings
                .iter()
                .map(|t| format!("{t:.3}"))
                .collect::<Vec<_>>()
                .join(" / ")
        ),
    );
    Ok(())
}

fn sync_is_signaled(sync: &smithay::backend::renderer::sync::SyncPoint) -> bool {
    sync.get::<super::VulkanFence>()
        .map(smithay::backend::renderer::sync::Fence::is_signaled)
        .unwrap_or(true)
}

pub(super) fn create_renderer(path: &Path) -> Result<VulkanRenderer, Box<dyn Error>> {
    match DrmNode::from_path(path) {
        Ok(node) => match VulkanRenderer::new(&node) {
            Ok(renderer) => Ok(renderer),
            Err(err) => {
                println!("warning: no Vulkan device matches {}: {err}; using the first suitable device", path.display());
                Ok(VulkanRenderer::new_for_any_device()?)
            }
        },
        Err(err) => {
            println!("warning: {} is not a DRM node ({err}); using the first suitable device", path.display());
            Ok(VulkanRenderer::new_for_any_device()?)
        }
    }
}

fn print_formats(renderer: &VulkanRenderer) {
    let summarize = |set: smithay::backend::allocator::format::FormatSet| {
        let mut by_code: Vec<(Fourcc, Vec<Modifier>)> = Vec::new();
        for f in set.iter() {
            match by_code.iter_mut().find(|(code, _)| *code == f.code) {
                Some((_, mods)) => mods.push(f.modifier),
                None => by_code.push((f.code, vec![f.modifier])),
            }
        }
        by_code
            .into_iter()
            .map(|(code, mods)| format!("{code:?} x{}", mods.len()))
            .collect::<Vec<_>>()
            .join(", ")
    };
    println!("dmabuf (texture) formats: {}", summarize(renderer.dmabuf_formats()));
    println!("render formats: {}", summarize(renderer.render_formats()));
    println!("mem formats: {:?}", renderer.mem_formats().collect::<Vec<_>>());
    println!("offscreen formats: {:?}", renderer.offscreen_formats());
}

/// Both display transfer curves, with a composed translucent scene and an opaque
/// cursor, resolved once. The original texture is read back as well (capture invariant).
fn brightness_checks(renderer: &mut VulkanRenderer, report: &mut Report) -> Result<(), VulkanError> {
    let size = (WIDTH, HEIGHT).into();
    for state in [OutputColorState::SDR, OutputColorState { sdr_transfer: SdrTransfer::Srgb, ..OutputColorState::SDR }, OutputColorState::hdr(None, None, None, 203.0, SdrTransfer::Gamma22)] {
        renderer.set_output_color(state);
        let mut scene = renderer.create_buffer(Fourcc::Abgr16161616f, (WIDTH, HEIGHT).into())?;
        let original = {
            let mut target = renderer.bind(&mut scene)?;
            let mut frame = renderer.render(&mut target, size, Transform::Normal)?;
            frame.clear(Color32F::new(0.4, 0.6, 0.8, 1.0), &[full_rect(size)])?;
            frame.draw_solid(rect(20, 20, 100, 50), &[rect(0, 0, 100, 50)], Color32F::new(0.4, 0.1, 0.2, 0.5))?;
            frame.draw_solid(rect(25, 25, 5, 5), &[rect(0, 0, 5, 5)], Color32F::new(1.0, 1.0, 1.0, 1.0))?;
            frame.finish()?.wait().map_err(|e| VulkanError::Other(e.to_string()))?;
            readback_f16(renderer, &target)?
        };
        for brightness in [1.0, 0.5, 0.05] {
            let conv = math::presentation_brightness(&state, brightness);
            let mut resolved = renderer.create_buffer(Fourcc::Abgr16161616f, (WIDTH, HEIGHT).into())?;
            let pixels = {
                let mut target = renderer.bind(&mut resolved)?;
                let mut frame = renderer.render(&mut target, size, Transform::Normal)?;
                frame.set_source_color(state.description);
                frame.set_presentation_brightness(brightness);
                frame.render_texture_from_to(&scene, buffer_rect(WIDTH as f64, HEIGHT as f64), full_rect(size), &[full_rect(size)], &[full_rect(size)], Transform::Normal, 1.0)?;
                frame.finish()?.wait().map_err(|e| VulkanError::Other(e.to_string()))?;
                readback_f16(renderer, &target)?
            };
            for (x, y) in [(0, 0), (50, 40), (26, 26)] {
                let expected = math::convert_pixel(&conv, pixel_f16(&original, x, y));
                report.pixel_f32(&format!("brightness {brightness} {:?} at {x},{y}", state.description.transfer), pixel_f16(&pixels, x, y), expected, 0.002);
            }
        }
        let target = renderer.bind(&mut scene)?;
        report.check("display brightness leaves the capture scene untouched", readback_f16(renderer, &target)? == original, "same undimmed FP16 bytes");
    }
    renderer.set_output_color(OutputColorState::SDR);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn f16_known_bit_patterns() {
        assert_eq!(f32_to_f16(0.0), 0x0000);
        assert_eq!(f32_to_f16(-0.0), 0x8000);
        assert_eq!(f32_to_f16(1.0), 0x3c00);
        assert_eq!(f32_to_f16(-2.0), 0xc000);
        assert_eq!(f32_to_f16(0.5), 0x3800);
        assert_eq!(f32_to_f16(65504.0), 0x7bff);
        assert_eq!(f32_to_f16(65520.0), 0x7c00);
        assert_eq!(f32_to_f16(f32::INFINITY), 0x7c00);
        assert_eq!(f32_to_f16(f32::NEG_INFINITY), 0xfc00);
        assert_eq!(f32_to_f16(f32::NAN) & 0x7c00, 0x7c00);
        assert_ne!(f32_to_f16(f32::NAN) & 0x03ff, 0);
        // Smallest subnormal, largest subnormal, smallest normal.
        assert_eq!(f32_to_f16(5.960_464_5e-8), 0x0001);
        assert_eq!(f32_to_f16(6.097_555e-5), 0x03ff);
        assert_eq!(f32_to_f16(6.103_515_6e-5), 0x0400);
        // Below half the smallest subnormal rounds to zero; exactly half rounds to even.
        assert_eq!(f32_to_f16(1e-9), 0x0000);
        assert_eq!(f32_to_f16(2.980_232_2e-8), 0x0000);
        assert_eq!(f32_to_f16(3.0e-8), 0x0001);
        // 1/3 rounds to 0x3555 (ties-to-even on the dropped bits).
        assert_eq!(f32_to_f16(1.0 / 3.0), 0x3555);
        assert_eq!(f16_to_f32(0x3c00), 1.0);
        assert_eq!(f16_to_f32(0xc000), -2.0);
        assert_eq!(f16_to_f32(0x7bff), 65504.0);
        assert_eq!(f16_to_f32(0x0001), 5.960_464_5e-8);
        assert_eq!(f16_to_f32(0x0400), 6.103_515_6e-5);
        assert_eq!(f16_to_f32(0x7c00), f32::INFINITY);
        assert!(f16_to_f32(0x7e00).is_nan());
    }

    #[test]
    fn f16_round_trips() {
        for bits in 0..=u16::MAX {
            let exp = (bits >> 10) & 0x1f;
            if exp == 0x1f {
                continue; // inf / NaN
            }
            assert_eq!(f32_to_f16(f16_to_f32(bits)), bits, "bits {bits:#06x}");
        }
        // f32 -> f16 rounding is to nearest: within half an ulp of the half value.
        for i in 0..2000 {
            let v = i as f32 / 1000.0;
            let back = f16_to_f32(f32_to_f16(v));
            let ulp = if v < 1.0 { 2f32.powi(-11) } else { 2f32.powi(-10) };
            assert!((back - v).abs() <= ulp / 2.0 + 1e-9, "{v} -> {back}");
        }
    }

    #[test]
    fn f16_pixel_encoding_is_little_endian_rgba() {
        let (bytes, bits) = encode_f16(&[[1.0, 0.5, -2.0, 0.0]]);
        assert_eq!(bits, vec![[0x3c00, 0x3800, 0xc000, 0x0000]]);
        assert_eq!(bytes, vec![0x00, 0x3c, 0x00, 0x38, 0x00, 0xc0, 0x00, 0x00]);
    }
}
