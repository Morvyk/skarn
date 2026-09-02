//! `skarn --test-renderer`: exercises the renderer without KMS.
//!
//! Allocates GBM buffers on a render node, imports them as render targets, draws clears,
//! solid rectangles and textured quads, waits on the exported sync_file, reads the pixels
//! back through `ExportMem` and checks them. Also proves zero-copy rendering by CPU-mapping a
//! linear buffer, exercises the dma-buf texture path, partial texture updates and content
//! preservation across frames (buffer age). Exits non-zero on any mismatch.

use std::error::Error;
use std::fmt::Display;
use std::os::fd::OwnedFd;
use std::path::{Path, PathBuf};

use smithay::backend::allocator::{
    dmabuf::{AsDmabuf, Dmabuf, DmabufMappingMode, DmabufSyncFlags},
    gbm::{GbmAllocator, GbmBufferFlags, GbmDevice},
    Allocator, Buffer as _, Fourcc, Modifier,
};
use smithay::backend::drm::{DrmDeviceFd, DrmNode};
use smithay::backend::renderer::{Bind, Color32F, ExportMem, Frame, ImportDma, ImportMem, ImportMemWl, Renderer, TextureFilter};
use smithay::utils::{Buffer as BufferCoord, DeviceFd, Physical, Rectangle, Size, Transform};

use super::{VulkanError, VulkanRenderer, VulkanTarget};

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
        let ok = actual
            .iter()
            .zip(expected.iter())
            .all(|(a, e)| a.abs_diff(*e) <= tolerance);
        self.check(name, ok, format!("got {actual:?}, expected {expected:?} (tolerance {tolerance})"));
    }
}

fn default_render_node() -> Option<PathBuf> {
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
    let size: Size<i32, BufferCoord> = target.dmabuf().size();
    let mapping = renderer.copy_framebuffer(target, Rectangle::from_size(size), Fourcc::Argb8888)?;
    let data = renderer.map_texture(&mapping)?;
    Ok(data.to_vec())
}

fn pixel(data: &[u8], x: i32, y: i32) -> [u8; 4] {
    let offset = ((y * WIDTH + x) * 4) as usize;
    let mut px = [0u8; 4];
    px.copy_from_slice(&data[offset..offset + 4]);
    px
}

/// Converts a float colour to the BGRA bytes of an Argb8888 pixel.
fn bgra(r: f32, g: f32, b: f32, a: f32) -> [u8; 4] {
    let to_u8 = |v: f32| (v.clamp(0.0, 1.0) * 255.0).round() as u8;
    [to_u8(b), to_u8(g), to_u8(r), to_u8(a)]
}

const CLEAR: Color32F = Color32F::new(0.1, 0.2, 0.3, 1.0);
const RED: Color32F = Color32F::new(1.0, 0.0, 0.0, 1.0);
const GREEN: Color32F = Color32F::new(0.0, 1.0, 0.0, 1.0);
const WHITE: Color32F = Color32F::new(1.0, 1.0, 1.0, 1.0);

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

    // Clean up so the renderer's cache pruning runs at least once with dead entries.
    drop(scanout_tex);
    renderer.cleanup_texture_cache()?;

    println!("{} checks passed, {} failed", report.passed, report.failed);
    if report.failed > 0 {
        return Err(format!("{} check(s) failed", report.failed).into());
    }
    Ok(())
}

fn sync_is_signaled(sync: &smithay::backend::renderer::sync::SyncPoint) -> bool {
    sync.get::<super::VulkanFence>()
        .map(smithay::backend::renderer::sync::Fence::is_signaled)
        .unwrap_or(true)
}

fn create_renderer(path: &Path) -> Result<VulkanRenderer, Box<dyn Error>> {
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
}
