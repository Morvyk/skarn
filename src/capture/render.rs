//! Drawing captured frames: the output hook, the dma-buf and shm paths, and finishing a frame
//! once the GPU is done with it.
//!
//! # When
//!
//! An output capture is drawn when the output itself repaints: `render_surface` calls
//! [`Skarn::capture_after_output_render`] once the output's frame is queued, so the capture
//! never delays the flip and sees exactly what that frame shows. Every visual change already
//! asks for a repaint of the outputs it touches, so nothing that changes an output can slip past
//! its captures, and they come at most once per refresh, in step with the screen.
//!
//! A frame the client captures waits for that repaint. It asks for one at once only when it is
//! urgent ([`CaptureHandler::capture_frame_pending`](super::protocol::CaptureHandler)): the
//! session's first frame, or one whose source was repainted while the session had no frame
//! waiting (such a change is new to the session, and the output may have gone idle since). A
//! pending frame is drawn only when its [`ScenePipeline`]'s probe finds something new;
//! otherwise it waits for the next repaint. An idle screen thus costs a capturing client nothing
//! and gets it no frames.
//!
//! # How
//!
//! The output's scene is built once per repaint, in SDR ([`scene`]), and every
//! pending frame is drawn from it:
//!
//! * a **dma-buf** is rendered into directly (`Bind<Dmabuf>`; the renderer keeps the import
//!   cached for as long as the dma-buf lives), with whatever that buffer missed redrawn;
//! * an **shm** buffer gets its frame through a staging texture of the session, which always
//!   holds the session's last frame: the frame is drawn there, and only the part of it the
//!   buffer lacks is read back ([`VulkanRenderer::copy_texture_async`]) and copied in.
//!
//! # Completion
//!
//! NVIDIA has no implicit synchronisation of dma-bufs, and the protocol carries no fences: a
//! frame may only be `ready` once the GPU has finished it. The render's (or readback's)
//! `sync_file` goes into the event loop, and [`Skarn::capture_gpu_done`] finishes the frame when
//! it is readable: it copies an shm frame into its buffer, then sends `ready` with the probe's
//! damage and the time the output's frame is shown. Until then the frame keeps its target and
//! the scene it was drawn from: the scene's elements hold the client buffers, whose explicit-sync
//! release points must not fire while the GPU still reads them.
//!
//! Whatever fails after the probe found something (a dma-buf the driver refuses: the frame fails
//! with `buffer_constraints`; a failed render, readback or copy: `unknown`) drops the session's
//! pipeline, so its next frame is drawn and reported whole, and makes that frame urgent.

use std::{os::fd::OwnedFd, rc::Rc, time::Duration};

use smithay::{
    backend::{
        allocator::{dmabuf::Dmabuf, Fourcc},
        drm::DrmNode,
        renderer::{sync::SyncPoint, Bind, Color32F, ExportMem, Offscreen, Texture},
    },
    reexports::{
        calloop::{generic::Generic, Interest, Mode, PostAction},
        drm::control::crtc,
        wayland_protocols::ext::image_copy_capture::v1::server::ext_image_copy_capture_frame_v1::FailureReason,
        wayland_server::{
            protocol::{wl_buffer::WlBuffer, wl_shm},
            Resource,
        },
    },
    utils::{Buffer, Physical, Rectangle, Scale, Size},
    wayland::shm::{with_buffer_contents_mut, BufferData},
};
use rustix::event::{poll, PollFd, PollFlags};
use tracing::{debug, trace, warn};

use super::{
    pipeline::ScenePipeline,
    scene::{self, CapturePointer, CaptureScene},
    session::{CaptureBuffer, FrameId, PendingFrame, SessionId},
    source::CaptureSource,
    CaptureState,
};
use crate::{
    backend::render_elements::SkarnRenderElement,
    color::OutputColorState,
    render::{PendingReadback, VulkanError, VulkanRenderer, VulkanTexture, VulkanTextureMapping},
    state::Skarn,
};

/// Identifies a capture the GPU is drawing.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct InFlightId(u64);

/// What the renderer keeps for a session between its frames.
#[derive(Debug)]
pub struct SessionRender {
    pipeline: ScenePipeline,
    /// Where frames for shm buffers are drawn before they are read back.
    staging: Option<Staging>,
}

impl SessionRender {
    fn new(size: Size<i32, Physical>, scale: Scale<f64>) -> Self {
        SessionRender {
            pipeline: ScenePipeline::new(size, scale),
            staging: None,
        }
    }
}

/// A session's staging texture for shm buffers.
#[derive(Debug)]
struct Staging {
    texture: VulkanTexture,
    fourcc: Fourcc,
    /// The texture holds the painter's last frame; not so when it is new, or when the last
    /// frame went into a dma-buf.
    current: bool,
}

/// A capture the GPU is drawing.
#[derive(Debug)]
pub struct InFlight {
    frame: FrameId,
    session: SessionId,
    /// The device that draws it.
    node: DrmNode,
    /// What changed since the session's last frame.
    damage: Vec<Rectangle<i32, Buffer>>,
    /// When the content is shown (`CLOCK_MONOTONIC`).
    presented: Duration,
    target: Target,
    /// The scene it was drawn from. Its elements hold the client buffers it samples, which are
    /// released (and their release points signalled) only when the GPU is done.
    _scene: Rc<CaptureScene>,
}

/// Where a capture is drawn.
#[derive(Debug)]
enum Target {
    /// Straight into the client's dma-buf, held until the GPU is done with it.
    Dmabuf { _dmabuf: Dmabuf },
    /// Into the staging texture, then `region` of it read back into `readback`, to be copied
    /// into the client's shm `buffer`.
    Shm {
        buffer: WlBuffer,
        region: Rectangle<i32, Buffer>,
        readback: VulkanTextureMapping,
    },
}

/// Why a frame could not be drawn.
enum Failure {
    /// The client's dma-buf cannot be rendered into (a layout the driver refuses).
    Bind(VulkanError),
    /// Anything else.
    Render(VulkanError),
}

/// One output repaint's worth of captures.
struct OutputPass {
    node: DrmNode,
    scene: Rc<CaptureScene>,
    size: Size<i32, Physical>,
    scale: Scale<f64>,
    /// When the repainted frame is shown.
    presented: Duration,
}

impl Skarn {
    /// The output hook: `render_surface` calls it for the output of `node`/`crtc` once the
    /// output's frame is queued (or failed to be, unless the session is inactive). Draws the
    /// pending frames of the sessions capturing that output that have something new to show;
    /// their content is the frame shown at `frame_target`.
    pub fn capture_after_output_render(&mut self, node: DrmNode, crtc: crtc::Handle, frame_target: Duration) {
        let Some(output) = self
            .backend
            .devices
            .get(&node)
            .and_then(|device| device.surfaces.get(&crtc))
            .map(|surface| surface.output.clone())
        else {
            return;
        };
        let sessions = self.capture.output_sessions(&output);
        if sessions.is_empty() {
            return;
        }
        let mut frames: Vec<PendingFrame> = Vec::new();
        for session in sessions {
            match self.capture.pending_frame(session) {
                Some(frame) => frames.push(frame),
                // What this repaint changed is new to the session's next frame, which may be
                // captured once the output has gone idle: that one must not wait for a change.
                None => self.capture.mark_stale(session),
            }
        }
        if frames.is_empty() {
            return;
        }
        let (Some(geometry), Some(area)) = (
            self.capture_geometry(&CaptureSource::Output(output.downgrade())),
            self.space.output_geometry(&output),
        ) else {
            return;
        };
        // A frame captured under constraints the output no longer has (a new mode) waits for
        // the capture pass, which sends the new ones and fails it. The frame the client captures
        // into its new buffers must not wait for the output to change again.
        let size = geometry.buffer_size();
        let (frames, outdated): (Vec<PendingFrame>, Vec<PendingFrame>) = frames.into_iter().partition(|frame| {
            let constraints = self.capture.session(frame.session).and_then(|session| session.constraints.as_ref());
            constraints.is_some_and(|constraints| constraints.size == size)
        });
        for frame in outdated {
            self.capture.mark_stale(frame.session);
        }
        if frames.is_empty() {
            return;
        }

        let pointer = CapturePointer {
            cursor: &self.backend.cursor,
            status: &self.cursor_status,
            location: self.pointer.current_location(),
            dnd_icon: self.dnd_icon.as_ref(),
            now: self.clock.now().into(),
        };
        let Some(device) = self.backend.devices.get_mut(&node) else {
            return;
        };
        let renderer = &mut device.renderer;
        // Captures are sRGB SDR whatever the output shows; the output's next frame sets its
        // own state again, but nothing else should find the renderer changed behind its back.
        let display_color = renderer.output_color();
        renderer.set_output_color(OutputColorState::SDR);
        let scene = scene::output_scene(
            renderer,
            &output,
            area,
            &self.space,
            &mut self.decorations,
            &pointer,
            geometry.scale,
        );
        let pass = OutputPass {
            node,
            scene: Rc::new(scene),
            size: geometry.size,
            scale: geometry.scale,
            presented: frame_target,
        };
        let submitted: Vec<(InFlightId, Option<OwnedFd>)> = frames
            .into_iter()
            .filter_map(|frame| draw_frame(&mut self.capture, renderer, &pass, frame))
            .collect();
        renderer.set_output_color(display_color);
        for (id, fence) in submitted {
            self.capture_watch(id, fence);
        }
    }

    /// Finishes capture `id` ([`Skarn::capture_gpu_done`]) once `fence` is readable, from the
    /// event loop, so the compositor never waits on the GPU; at once without a fence (the GPU
    /// is done already). Not through an idle callback: this may run in one, and calloop would
    /// then only run the new one after the next event, however long that takes on an idle
    /// screen.
    fn capture_watch(&mut self, id: InFlightId, fence: Option<OwnedFd>) {
        if let Some(fence) = fence {
            let source = Generic::new(fence, Interest::READ, Mode::OneShot);
            let inserted = self.handle.insert_source(source, move |_, _, state| {
                state.capture_gpu_done(id);
                Ok(PostAction::Remove)
            });
            let Err(err) = inserted else {
                return;
            };
            // `ready` must never come before the GPU is done: wait here instead.
            warn!("cannot watch a capture fence, waiting for it: {}", err.error);
            let fence = err.inserted.unwrap();
            let mut fds = [PollFd::new(&fence, PollFlags::IN)];
            if let Err(err) = poll(&mut fds, None) {
                warn!("waiting for a capture fence failed: {err}");
            }
        }
        self.capture_gpu_done(id);
    }

    /// The GPU finished capture `id`: an shm frame is copied into its buffer, and the frame is
    /// `ready`, or fails when that did not work. Dropping the entry releases what it held.
    fn capture_gpu_done(&mut self, id: InFlightId) {
        let Some(entry) = self.capture.in_flight.remove(&id) else {
            return;
        };
        let copied = match &entry.target {
            Target::Dmabuf { .. } => Ok(()),
            // The copy is made even for a frame the client destroyed meanwhile: the buffer's
            // history counts it as holding this frame.
            Target::Shm {
                buffer,
                region,
                readback,
            } => match self.backend.devices.get_mut(&entry.node) {
                Some(device) => copy_into_shm(&mut device.renderer, readback, buffer, *region),
                None => Err("the GPU is gone".to_owned()),
            },
        };
        match copied {
            Ok(()) => {
                trace!(session = entry.session.0, "capture frame done");
                self.capture.frame_ready(entry.frame, &entry.damage, entry.presented);
            }
            Err(err) => {
                debug!(session = entry.session.0, "capture into an shm buffer failed: {err}");
                // The buffer does not hold what the session's history says it does.
                self.capture.renders.remove(&entry.session);
                self.capture.mark_stale(entry.session);
                self.capture.frame_failed(entry.frame, FailureReason::Unknown);
            }
        }
    }
}

/// Draws `frame` from `pass`'s scene if the scene shows something the session has not
/// delivered yet, and hands it to the GPU: the capture to watch and its fence (`None` when the
/// GPU is done already). Fails the frame when that goes wrong.
fn draw_frame(
    capture: &mut CaptureState,
    renderer: &mut VulkanRenderer,
    pass: &OutputPass,
    frame: PendingFrame,
) -> Option<(InFlightId, Option<OwnedFd>)> {
    if !frame.buffer.is_alive() {
        // Destroyed after `capture`: a runtime error the client may retry with another buffer.
        capture.frame_failed(frame.frame, FailureReason::Unknown);
        return None;
    }
    let render = capture
        .renders
        .entry(frame.session)
        .or_insert_with(|| SessionRender::new(pass.size, pass.scale));
    if !render.pipeline.fits(pass.size, pass.scale) {
        *render = SessionRender::new(pass.size, pass.scale);
    }
    let elements = pass.scene.elements(frame.paint_cursors);
    let clear = pass.scene.clear();
    // Nothing new: the frame waits for the output to change.
    let new = render.pipeline.probe(elements, clear)?;
    let client: Vec<Rectangle<i32, Physical>> = frame.damage.iter().copied().map(as_physical).collect();
    let buffer_id = frame.buffer.id();
    let stale = render.pipeline.history.stale(&buffer_id, &client, &new);
    let drawn = match &frame.target {
        CaptureBuffer::Dmabuf(dmabuf) => draw_dmabuf(renderer, render, dmabuf, elements, clear, stale),
        CaptureBuffer::Shm(format) => draw_shm(renderer, render, &frame.buffer, *format, elements, clear, stale),
    };
    match drawn {
        Ok((target, fence)) => {
            render.pipeline.history.record(buffer_id, new.clone());
            capture.frame_in_flight(frame.frame);
            let id = InFlightId(capture.next_id());
            let entry = InFlight {
                frame: frame.frame,
                session: frame.session,
                node: pass.node,
                damage: new.into_iter().map(as_buffer).collect(),
                presented: pass.presented,
                target,
                _scene: pass.scene.clone(),
            };
            capture.in_flight.insert(id, entry);
            Some((id, fence))
        }
        Err(failure) => {
            capture.renders.remove(&frame.session);
            capture.mark_stale(frame.session);
            let reason = match failure {
                Failure::Bind(err) => {
                    debug!(session = frame.session.0, "cannot render into the capture dma-buf: {err}");
                    FailureReason::BufferConstraints
                }
                Failure::Render(err) => {
                    warn!(session = frame.session.0, "capture failed: {err}");
                    FailureReason::Unknown
                }
            };
            capture.frame_failed(frame.frame, reason);
            None
        }
    }
}

/// Renders into the client's `dmabuf`, redrawing `stale` besides what changed since the
/// session's last frame. Returns the target to keep and the fence to wait for.
fn draw_dmabuf(
    renderer: &mut VulkanRenderer,
    render: &mut SessionRender,
    dmabuf: &Dmabuf,
    elements: &[SkarnRenderElement],
    clear: Color32F,
    stale: Vec<Rectangle<i32, Physical>>,
) -> Result<(Target, Option<OwnedFd>), Failure> {
    let mut dmabuf = dmabuf.clone();
    let sync = {
        let mut target = renderer.bind(&mut dmabuf).map_err(Failure::Bind)?;
        render
            .pipeline
            .paint(renderer, &mut target, elements, clear, stale)
            .map_err(Failure::Render)?
    };
    // The painter moved on without the staging texture.
    if let Some(staging) = &mut render.staging {
        staging.current = false;
    }
    Ok((Target::Dmabuf { _dmabuf: dmabuf }, fence_fd(&sync)))
}

/// Renders into the session's staging texture and reads back the part of it `buffer` lacks
/// (`stale`). Returns the target to keep and the fence to wait for.
fn draw_shm(
    renderer: &mut VulkanRenderer,
    render: &mut SessionRender,
    buffer: &WlBuffer,
    format: wl_shm::Format,
    elements: &[SkarnRenderElement],
    clear: Color32F,
    stale: Vec<Rectangle<i32, Physical>>,
) -> Result<(Target, Option<OwnedFd>), Failure> {
    let Some((fourcc, read_as)) = shm_fourccs(format) else {
        return Err(Failure::Render(VulkanError::UnsupportedShmFormat(format)));
    };
    let size = render.pipeline.size();
    let texture_size: Size<i32, Buffer> = (size.w, size.h).into();
    let mut staging = match render.staging.take() {
        Some(staging) if staging.fourcc == fourcc && staging.texture.size() == texture_size => staging,
        _ => Staging {
            texture: renderer.create_buffer(fourcc, texture_size).map_err(Failure::Render)?,
            fourcc,
            current: false,
        },
    };
    // A texture that does not hold the last frame is drawn whole.
    let inject = if staging.current {
        Vec::new()
    } else {
        vec![Rectangle::from_size(size)]
    };
    {
        let mut target = renderer.bind(&mut staging.texture).map_err(Failure::Render)?;
        // The readback waits for the render on the GPU (the texture's layout barriers order
        // them), so only its fence matters.
        let _ = render
            .pipeline
            .paint(renderer, &mut target, elements, clear, inject)
            .map_err(Failure::Render)?;
    }
    staging.current = true;
    let region = stale
        .into_iter()
        .reduce(Rectangle::merge)
        .map_or_else(|| Rectangle::from_size(texture_size), as_buffer);
    let PendingReadback { mapping, fence } = renderer
        .copy_texture_async(&staging.texture, region, read_as)
        .map_err(Failure::Render)?;
    render.staging = Some(staging);
    let target = Target::Shm {
        buffer: buffer.clone(),
        region,
        readback: mapping,
    };
    Ok((target, fence))
}

/// The staging texture fourcc for an shm buffer of `format`, and the fourcc to read it back as:
/// the texture has the buffer's byte order, with alpha (offscreen textures always have it), and
/// an `X` buffer reads its `A` sibling as it is.
fn shm_fourccs(format: wl_shm::Format) -> Option<(Fourcc, Fourcc)> {
    match format {
        wl_shm::Format::Argb8888 => Some((Fourcc::Argb8888, Fourcc::Argb8888)),
        wl_shm::Format::Xrgb8888 => Some((Fourcc::Argb8888, Fourcc::Xrgb8888)),
        wl_shm::Format::Abgr8888 => Some((Fourcc::Abgr8888, Fourcc::Abgr8888)),
        wl_shm::Format::Xbgr8888 => Some((Fourcc::Abgr8888, Fourcc::Xbgr8888)),
        _ => None,
    }
}

/// The fd that becomes readable when `sync` is reached; `None` when it is already, or when it
/// cannot be exported (then it has been waited for here).
fn fence_fd(sync: &SyncPoint) -> Option<OwnedFd> {
    if sync.is_reached() {
        return None;
    }
    let fd = sync.export();
    if fd.is_none() && sync.wait().is_err() {
        warn!("interrupted while waiting for a capture render");
    }
    fd
}

/// Copies `region` of the capture read back into `readback` into the shm `buffer`.
fn copy_into_shm(
    renderer: &mut VulkanRenderer,
    readback: &VulkanTextureMapping,
    buffer: &WlBuffer,
    region: Rectangle<i32, Buffer>,
) -> Result<(), String> {
    // The fence was readable (or there was none): this does not wait.
    let pixels = renderer.map_texture(readback).map_err(|err| err.to_string())?;
    let copied = with_buffer_contents_mut(buffer, |ptr, len, data| {
        // SAFETY: `with_buffer_contents_mut` maps the pool for the duration of the closure and
        // guarantees `ptr` points to `len` writable bytes; the slice does not outlive it.
        let pool = unsafe { std::slice::from_raw_parts_mut(ptr, len) };
        copy_rows(pool, &data, region, pixels)
    });
    match copied {
        Ok(true) => Ok(()),
        Ok(false) => Err("the region does not fit the buffer".to_owned()),
        Err(err) => Err(format!("the buffer cannot be written: {err}")),
    }
}

/// Copies the tightly packed, top-down rows of `pixels` (4 bytes per pixel) to `region` of the
/// buffer `data` describes in `pool`. `false`, copying nothing, when anything does not fit.
fn copy_rows(pool: &mut [u8], data: &BufferData, region: Rectangle<i32, Buffer>, pixels: &[u8]) -> bool {
    let bounds = Rectangle::<i32, Buffer>::from_size((data.width, data.height).into());
    if region.is_empty() || !bounds.contains_rect(region) || data.offset < 0 || data.stride < data.width * 4 {
        return false;
    }
    let (offset, stride) = (data.offset as usize, data.stride as usize);
    let (x, y, w, h) = (
        region.loc.x as usize,
        region.loc.y as usize,
        region.size.w as usize,
        region.size.h as usize,
    );
    let row = w * 4;
    let last = offset + (y + h - 1) * stride + x * 4 + row;
    if pixels.len() < row * h || last > pool.len() {
        return false;
    }
    for (line, source) in pixels.chunks_exact(row).take(h).enumerate() {
        let start = offset + (y + line) * stride + x * 4;
        pool[start..start + row].copy_from_slice(source);
    }
    true
}

/// A rectangle of an upright capture in buffer coordinates, as the trackers see it.
fn as_physical(rect: Rectangle<i32, Buffer>) -> Rectangle<i32, Physical> {
    Rectangle::new((rect.loc.x, rect.loc.y).into(), (rect.size.w, rect.size.h).into())
}

/// A rectangle of an upright capture as the protocol reports it.
fn as_buffer(rect: Rectangle<i32, Physical>) -> Rectangle<i32, Buffer> {
    Rectangle::new((rect.loc.x, rect.loc.y).into(), (rect.size.w, rect.size.h).into())
}

#[cfg(test)]
mod tests {
    use smithay::backend::renderer::{
        element::{solid::SolidColorRenderElement, Id, Kind},
        utils::CommitCounter,
    };

    use super::*;
    use crate::{backend::render_elements::ColorManaged, capture::pipeline::DamageHistory, color::ImageDescription};

    fn data(width: i32, height: i32, stride: i32, offset: i32) -> BufferData {
        BufferData {
            offset,
            width,
            height,
            stride,
            format: wl_shm::Format::Xrgb8888,
        }
    }

    fn rect(x: i32, y: i32, w: i32, h: i32) -> Rectangle<i32, Buffer> {
        Rectangle::new((x, y).into(), (w, h).into())
    }

    #[test]
    fn rows_land_at_the_region_in_the_buffer() {
        // A 4 × 3 buffer with a stride of 5 pixels, 8 bytes into the pool.
        let mut pool = vec![0u8; 8 + 5 * 4 * 3];
        let pixels: Vec<u8> = (1..=16).collect(); // 2 × 2 pixels
        assert!(copy_rows(&mut pool, &data(4, 3, 20, 8), rect(1, 1, 2, 2), &pixels));
        let at = |x: usize, y: usize| &pool[8 + y * 20 + x * 4..8 + y * 20 + x * 4 + 4];
        assert_eq!(at(1, 1), [1, 2, 3, 4]);
        assert_eq!(at(2, 1), [5, 6, 7, 8]);
        assert_eq!(at(1, 2), [9, 10, 11, 12]);
        assert_eq!(at(2, 2), [13, 14, 15, 16]);
        // Nothing else was touched.
        let touched: usize = pool.iter().filter(|byte| **byte != 0).count();
        assert_eq!(touched, 16);
    }

    #[test]
    fn a_region_that_does_not_fit_copies_nothing() {
        let mut pool = vec![0u8; 4 * 4 * 4];
        let pixels = vec![0xffu8; 4 * 4 * 4];
        let square = data(4, 4, 16, 0);
        assert!(!copy_rows(&mut pool, &square, rect(2, 2, 4, 1), &pixels), "outside the buffer");
        assert!(!copy_rows(&mut pool, &square, rect(0, 0, 0, 0), &pixels), "empty");
        assert!(!copy_rows(&mut pool, &square, rect(0, 0, 4, 4), &pixels[..16]), "too few pixels");
        assert!(!copy_rows(&mut pool, &data(4, 4, 16, 4), rect(0, 0, 4, 4), &pixels), "past the pool");
        assert!(!copy_rows(&mut pool, &data(4, 4, 8, 0), rect(0, 0, 1, 1), &pixels), "stride too short");
        assert!(pool.iter().all(|byte| *byte == 0));
        assert!(copy_rows(&mut pool, &square, rect(0, 0, 4, 4), &pixels), "exactly fitting");
    }

    /// Where the moving square of [`gpu_scene`] is in `frame`.
    fn square_at(frame: i32) -> (i32, i32) {
        (frame * 7 % 50, frame * 5 % 36)
    }

    /// A red 10 × 10 square that moves every frame, in front of a blue background.
    fn gpu_scene(frame: i32, square: &Id, background: &Id) -> Vec<SkarnRenderElement> {
        let solid = |id: &Id, rect: Rectangle<i32, Physical>, color| {
            let commit = CommitCounter::default();
            let element = SolidColorRenderElement::new(id.clone(), rect, commit, color, Kind::Unspecified);
            SkarnRenderElement::Solid(ColorManaged::new(element, ImageDescription::SDR_SRGB, &OutputColorState::SDR))
        };
        let (x, y) = square_at(frame);
        vec![
            solid(square, Rectangle::new((x, y).into(), (10, 10).into()), Color32F::new(1.0, 0.0, 0.0, 1.0)),
            solid(background, Rectangle::from_size((64, 48).into()), Color32F::new(0.0, 0.0, 1.0, 1.0)),
        ]
    }

    /// Checks that `rows` (`stride` bytes apart, 4 bytes per pixel in memory order B, G, R, A)
    /// show frame `frame` of [`gpu_scene`].
    fn check_frame(rows: &[u8], stride: usize, frame: i32, what: &str) {
        let (sx, sy) = square_at(frame);
        for y in 0..48 {
            for x in 0..64 {
                let at = y as usize * stride + x as usize * 4;
                let inside = (sx..sx + 10).contains(&x) && (sy..sy + 10).contains(&y);
                let expected: [u8; 4] = if inside { [0, 0, 255, 255] } else { [255, 0, 0, 255] };
                let pixel = &rows[at..at + 4];
                let close = pixel.iter().zip(expected).all(|(got, want)| got.abs_diff(want) <= 1);
                assert!(close, "{what}, frame {frame}: pixel ({x}, {y}) is {pixel:?}, expected {expected:?}");
            }
        }
    }

    /// The pipeline on the GPU: frames drawn into a rotation of targets (as into a client's
    /// dma-bufs) come out exactly like the scene, and so do shm buffers that get only the region
    /// they lack from a staging texture that always holds the last frame.
    #[test]
    #[ignore = "needs a Vulkan device: cargo test -- --ignored"]
    fn rotating_targets_and_shm_buffers_are_exact_on_the_gpu() {
        let mut renderer = VulkanRenderer::new_for_any_device().expect("a Vulkan device");
        renderer.set_output_color(OutputColorState::SDR);
        let size: Size<i32, Physical> = (64, 48).into();
        let texture_size: Size<i32, Buffer> = (64, 48).into();
        let clear = Color32F::new(0.0, 0.0, 0.0, 1.0);
        let (square, background) = (Id::new(), Id::new());

        // Three targets in turn: each is brought up to date from whatever frame it holds.
        let mut pipeline = ScenePipeline::new(size, Scale::from(1.0));
        let mut history = DamageHistory::<usize>::new(size);
        let mut targets: Vec<VulkanTexture> = (0..3)
            .map(|_| renderer.create_buffer(Fourcc::Argb8888, texture_size).unwrap())
            .collect();
        for frame in 0..12 {
            let elements = gpu_scene(frame, &square, &background);
            let new = pipeline.probe(&elements, clear).expect("the square moved");
            let index = frame as usize % targets.len();
            let stale = history.stale(&index, &[], &new);
            {
                let mut target = renderer.bind(&mut targets[index]).unwrap();
                let _ = pipeline.paint(&mut renderer, &mut target, &elements, clear, stale).unwrap();
            }
            history.record(index, new);
            let whole = Rectangle::from_size(texture_size);
            let mapping = renderer.copy_texture(&targets[index], whole, Fourcc::Argb8888).unwrap();
            check_frame(renderer.map_texture(&mapping).unwrap(), 64 * 4, frame, "target");
            assert_eq!(pipeline.probe(&elements, clear), None, "frame {frame} is not new twice");
        }

        // Two shm buffers in turn, with padded rows, fed from one staging texture.
        let mut pipeline = ScenePipeline::new(size, Scale::from(1.0));
        let mut history = DamageHistory::<usize>::new(size);
        let mut staging = renderer.create_buffer(Fourcc::Argb8888, texture_size).unwrap();
        let stride = 64 * 4 + 16;
        let mut pools = vec![vec![0u8; stride * 48]; 2];
        let layout = data(64, 48, stride as i32, 0);
        for frame in 0..12 {
            let elements = gpu_scene(frame, &square, &background);
            let new = pipeline.probe(&elements, clear).expect("the square moved");
            let index = frame as usize % pools.len();
            let stale = history.stale(&index, &[], &new);
            let inject = if frame == 0 { vec![Rectangle::from_size(size)] } else { Vec::new() };
            {
                let mut target = renderer.bind(&mut staging).unwrap();
                let _ = pipeline.paint(&mut renderer, &mut target, &elements, clear, inject).unwrap();
            }
            history.record(index, new);
            let region = stale.into_iter().reduce(Rectangle::merge).map(as_buffer).unwrap();
            let PendingReadback { mapping, fence } =
                renderer.copy_texture_async(&staging, region, Fourcc::Xrgb8888).unwrap();
            if let Some(fence) = fence {
                let mut fds = [PollFd::new(&fence, PollFlags::IN)];
                poll(&mut fds, None).unwrap();
            }
            let pixels = renderer.map_texture(&mapping).unwrap();
            assert!(copy_rows(&mut pools[index], &layout, region, pixels));
            check_frame(&pools[index], stride, frame, "shm buffer");
            // Past its first use a buffer gets only the part it lacks.
            let whole = Rectangle::from_size(texture_size);
            assert_eq!(region == whole, frame < pools.len() as i32, "frame {frame} read back {region:?}");
        }
    }

    #[test]
    fn staging_textures_have_the_shm_byte_order_with_alpha() {
        use wl_shm::Format;
        assert_eq!(shm_fourccs(Format::Xrgb8888), Some((Fourcc::Argb8888, Fourcc::Xrgb8888)));
        assert_eq!(shm_fourccs(Format::Argb8888), Some((Fourcc::Argb8888, Fourcc::Argb8888)));
        assert_eq!(shm_fourccs(Format::Xbgr8888), Some((Fourcc::Abgr8888, Fourcc::Xbgr8888)));
        assert_eq!(shm_fourccs(Format::Abgr8888), Some((Fourcc::Abgr8888, Fourcc::Abgr8888)));
        assert_eq!(shm_fourccs(Format::Rgb565), None);
        // Every format a session offers has one.
        for format in super::super::session::IMAGE_SHM_FORMATS {
            assert!(shm_fourccs(format).is_some(), "{format:?}");
        }
    }
}
