//! wlr-screencopy-unstable-v1 (version 3): frames of an output, or of a part of one. grim,
//! wf-recorder, wayshot, wl-mirror, OBS's wlroots capture and their like take their pictures
//! through it.
//!
//! Like hyprland-toplevel-export ([`super::export`]), whose frame object was modelled on this
//! protocol's, it has no session object: a client asks for one frame at a time, is told what
//! buffer the frame wants (`buffer`, and from version 3 `linux_dmabuf` and `buffer_done`), copies
//! the frame into one and gets `flags`, the damage and `ready`, or `failed`. What the capture
//! machinery keeps between frames lives in the same *streams* as the exports': an export
//! session per manager, output, region and cursor option, pruned when it had no frame for
//! [`IDLE_STREAM`](super::export::IDLE_STREAM). A frame is drawn with the output's next repaint,
//! exactly like an ext-image-copy-capture output frame.
//!
//! | Request                 | What happens                                                        |
//! |-------------------------|---------------------------------------------------------------------|
//! | `capture_output`        | the frame's buffer parameters, or `failed` at once (see below)      |
//! | `capture_output_region` | the same for a part of the output, in its logical coordinates       |
//! | frame `copy`            | the whole frame as soon as the output is drawn, which it is at once |
//! | frame `copy_with_damage` | the frame once the output shows something new, with what changed    |
//! | a second `copy`         | protocol error `already_used`                                       |
//! | a buffer that does not fit | protocol error `invalid_buffer` (the frame gave size and format)  |
//! | manager `destroy`       | its streams go; frames outlive them                                 |
//!
//! A frame fails at once when its output is gone, its client may not capture (`[capture]
//! clients`), its region lies outside the output, or its stream was stopped (the user ended all
//! sharing: a stopped stream never captures again). Later it fails when the output goes or
//! changes its size before the frame is drawn (the client asks again and is told the new one),
//! when its dma-buf cannot be rendered into, or when a render fails.
//!
//! # What a frame holds
//!
//! The protocol has no event for a transform: its clients take a frame to be the picture as
//! the monitor is wired, and turn it upright themselves by the `wl_output`'s transform. So does
//! a frame here: of a turned or mirrored output it is the capture (which is upright) turned
//! back, on the CPU, as it is copied into the client's shm buffer. The same path cuts a region
//! out. Such frames ([`Shape`]) are therefore shm only, and always copied whole; a frame of a
//! whole, upright output also takes a dma-buf, which is rendered into directly.
//!
//! One shm format is offered (XRGB8888), and one dma-buf fourcc: the protocol sends each event
//! once, and clients act on the first.
//!
//! # Sharing
//!
//! A stream shows an output: it lights the sharing indicator and is listed by the IPC while it
//! lives, and the user's "stop sharing" ends it, whatever `[capture] indicator_previews` says
//! (that key is about window previews).
//!
//! # Who sees the manager
//!
//! It is a capture global ([`CaptureGlobalData`]): the portal, and regular clients under
//! `[capture] clients = "unsandboxed"`.

use std::sync::Arc;

use smithay::{
    backend::allocator::Fourcc,
    output::Output,
    reexports::{
        wayland_protocols_wlr::screencopy::v1::server::{
            zwlr_screencopy_frame_v1::{self, Flags, ZwlrScreencopyFrameV1},
            zwlr_screencopy_manager_v1::{self, ZwlrScreencopyManagerV1},
        },
        wayland_server::{
            backend::ClientId,
            protocol::{wl_buffer::WlBuffer, wl_output::WlOutput, wl_shm},
            Client, DataInit, Dispatch, DisplayHandle, GlobalDispatch, New, Resource,
        },
    },
    utils::{Buffer, Rectangle, Size},
};
use tracing::{debug, info};

use super::{
    export::{dmabuf_offered, is_client_error, StreamKey, StreamTarget},
    policy::{client_class, CaptureGlobalData, ClientClass, PolicyCell},
    protocol::CaptureHandler,
    session::{
        check_buffer, Captured, Constraints, DmabufConstraints, ExportFrame, FrameId, FrameRecord, FrameState,
        SessionKind, Shape,
    },
    source::CaptureSource,
    CaptureState,
};
use crate::state::Skarn;

/// Version of `zwlr_screencopy_manager_v1`.
pub const VERSION: u32 = 3;

/// The one shm format frames are offered in.
pub const SHM_FORMAT: wl_shm::Format = wl_shm::Format::Xrgb8888;

/// What the protocol needs from the compositor state: the capture protocols' handler.
pub trait ScreencopyHandler:
    CaptureHandler
    + GlobalDispatch<ZwlrScreencopyManagerV1, CaptureGlobalData>
    + Dispatch<ZwlrScreencopyManagerV1, ()>
    + Dispatch<ZwlrScreencopyFrameV1, ScreencopyFrameData>
{
}

/// User data of a `zwlr_screencopy_frame_v1`.
#[derive(Debug)]
pub struct ScreencopyFrameData {
    /// The frame in [`CaptureState`]; `None` for a frame that failed as it was made.
    id: Option<FrameId>,
}

/// Creates the `zwlr_screencopy_manager_v1` global, shown to whom `policy` allows at the time
/// of asking.
pub fn create_global<D: ScreencopyHandler>(dh: &DisplayHandle, policy: &Arc<PolicyCell>) {
    dh.create_global::<D, ZwlrScreencopyManagerV1, _>(VERSION, CaptureGlobalData { policy: policy.clone() });
}

impl ExportFrame for ZwlrScreencopyFrameV1 {
    fn is_alive(&self) -> bool {
        Resource::is_alive(self)
    }

    fn flags(&self, flags: u32) {
        ZwlrScreencopyFrameV1::flags(self, Flags::from_bits_truncate(flags));
    }

    /// Only frames copied with `copy_with_damage` are told their damage, and that request is
    /// as new as the event (version 2).
    fn damage(&self, x: u32, y: u32, width: u32, height: u32) {
        if self.version() >= 2 {
            ZwlrScreencopyFrameV1::damage(self, x, y, width, height);
        }
    }

    fn ready(&self, tv_sec_hi: u32, tv_sec_lo: u32, tv_nsec: u32) {
        ZwlrScreencopyFrameV1::ready(self, tv_sec_hi, tv_sec_lo, tv_nsec);
    }

    fn failed(&self) {
        ZwlrScreencopyFrameV1::failed(self);
    }
}

/// The part of captures of `source` size that the region `(x, y, width, height)` of an output
/// at `scale` is: the region is in the output's logical coordinates, as the client sent it (any
/// numbers at all), the captures in its pixels. Clipped to the output; `None` when nothing of
/// it is on the output.
pub fn crop_of(region: (i32, i32, i32, i32), scale: f64, source: Size<i32, Buffer>) -> Option<Rectangle<i32, Buffer>> {
    let edge = |logical: f64, limit: i32| ((logical * scale).round().clamp(0.0, f64::from(limit))) as i32;
    let (x, y, width, height) = region;
    let (x, y) = (f64::from(x), f64::from(y));
    let (left, top) = (edge(x, source.w), edge(y, source.h));
    let right = edge(x + f64::from(width), source.w);
    let bottom = edge(y + f64::from(height), source.h);
    (right > left && bottom > top).then(|| Rectangle::new((left, top).into(), (right - left, bottom - top).into()))
}

/// What a frame is told and its buffer checked against: of `source`'s constraints (the whole
/// output, upright), XRGB8888 at the frame's size and, for a frame without a `shape` and a
/// client that hears of dma-bufs (`dmabufs`), one dma-buf fourcc.
fn frame_constraints(source: &Constraints, shape: Option<Shape>, dmabufs: bool) -> Constraints {
    let dmabuf = source.dmabuf.as_ref().filter(|_| shape.is_none() && dmabufs).and_then(|dmabuf| {
        let formats = &dmabuf.formats;
        let offered = formats.iter().find(|(fourcc, _)| *fourcc == Fourcc::Xrgb8888).or(formats.first())?;
        Some(Arc::new(DmabufConstraints {
            device: dmabuf.device,
            formats: vec![offered.clone()],
        }))
    });
    Constraints {
        size: shape.map_or(source.size, |shape| shape.buffer_size()),
        shm: vec![SHM_FORMAT],
        dmabuf,
    }
}

/// Sends `constraints` to a new frame: `buffer`, and from version 3 `linux_dmabuf` (if any) and
/// `buffer_done`.
fn send_constraints(frame: &ZwlrScreencopyFrameV1, constraints: &Constraints) {
    let (width, height) = (constraints.size.w as u32, constraints.size.h as u32);
    frame.buffer(SHM_FORMAT, width, height, width * 4);
    if frame.version() >= 3 {
        if let Some((fourcc, _)) = constraints.dmabuf.as_ref().and_then(|dmabuf| dmabuf.formats.first()) {
            frame.linux_dmabuf(*fourcc as u32, width, height);
        }
        frame.buffer_done();
    }
}

/// What a client asks a frame to show.
struct Asked {
    output: WlOutput,
    /// With the pointer (`overlay_cursor`).
    paint_cursors: bool,
    /// The part of the output, as sent (`capture_output_region`); `None` for all of it.
    region: Option<(i32, i32, i32, i32)>,
}

/// Answers `capture_output` and `capture_output_region`: the frame is told its buffer and
/// waits for `copy`, or fails at once.
fn open_frame<D: ScreencopyHandler>(
    state: &mut D,
    client: &Client,
    manager: &ZwlrScreencopyManagerV1,
    frame: New<ZwlrScreencopyFrameV1>,
    asked: Asked,
    data_init: &mut DataInit<'_, D>,
) {
    let Asked {
        output,
        paint_cursors,
        region,
    } = asked;
    let output = &output;
    let output = Output::from_resource(output);
    let allowed = state.capture_state().may_capture(client);
    let source = output.as_ref().map(|output| CaptureSource::Output(output.downgrade()));
    let kind = SessionKind::Image { paint_cursors };
    // `None` too when the output is no longer shown.
    let constraints = source
        .as_ref()
        .filter(|_| allowed)
        .and_then(|source| state.capture_constraints(source, &kind));
    let (Some(output), Some(source), Some(mut constraints)) = (output, source, constraints) else {
        debug!(client = ?client.id(), allowed, "screencopy of an output that is gone, or not allowed");
        data_init.init(frame, ScreencopyFrameData { id: None }).failed();
        return;
    };
    if !dmabuf_offered() {
        constraints.dmabuf = None;
    }
    let whole = Rectangle::from_size(constraints.size);
    let crop = match region {
        Some(region) => crop_of(region, output.current_scale().fractional_scale(), constraints.size),
        None => Some(whole),
    };
    let Some(crop) = crop else {
        debug!(client = ?client.id(), ?region, "screencopy of a region outside its output");
        data_init.init(frame, ScreencopyFrameData { id: None }).failed();
        return;
    };
    let shape = Shape::new(constraints.size, crop, output.current_transform());
    let key = StreamKey {
        manager: manager.id(),
        target: StreamTarget::Output {
            name: output.name(),
            crop: (crop != whole).then_some((crop.loc.x, crop.loc.y, crop.size.w, crop.size.h)),
        },
        paint_cursors,
    };
    let capture = state.capture_state();
    // The stream's session captures the whole output; the frame has its own constraints.
    let Some(session) = capture.export_session_for(key, &source, client, &constraints, true) else {
        debug!(client = ?client.id(), "screencopy on a stopped stream");
        data_init.init(frame, ScreencopyFrameData { id: None }).failed();
        return;
    };
    let id = FrameId(capture.next_id());
    let resource = data_init.init(frame, ScreencopyFrameData { id: Some(id) });
    let constraints = frame_constraints(&constraints, shape, resource.version() >= 3);
    send_constraints(&resource, &constraints);
    let record = FrameRecord::export(Box::new(resource), session, constraints).shaped(shape);
    let added = capture.add_frame(id, record);
    debug_assert!(added, "a stream takes a frame only when it has none unfinished");
    capture.export_frame_added(session);
}

/// Answers `copy` and `copy_with_damage`: checks the buffer against what the frame was told and
/// captures the frame.
fn copy_frame<D: ScreencopyHandler>(
    state: &mut D,
    frame: &ZwlrScreencopyFrameV1,
    id: FrameId,
    buffer: WlBuffer,
    with_damage: bool,
) {
    let capture = state.capture_state();
    let Some(record) = capture.frames.get(&id) else {
        return;
    };
    if record.state != FrameState::Building {
        frame.post_error(zwlr_screencopy_frame_v1::Error::AlreadyUsed, "the frame was copied already");
        return;
    }
    if let Some(constraints) = &record.constraints {
        if let Err(mismatch) = check_buffer(&buffer, constraints) {
            if is_client_error(&mismatch, constraints) {
                frame.post_error(
                    zwlr_screencopy_frame_v1::Error::InvalidBuffer,
                    format!("a buffer the frame did not ask for: {mismatch}"),
                );
                return;
            }
        }
    }
    let session = record.session;
    if let Some(record) = capture.frames.get_mut(&id) {
        record.buffer = Some(buffer);
        record.ignore_damage = !with_damage;
    }
    // `copy` wants the whole frame as soon as possible, whether the output changed or not:
    // the stream's damage tracking starts over, and the output is drawn now.
    if !with_damage {
        if let Some(render) = capture.renders.get_mut(&session) {
            render.restart();
        }
    }
    match capture.capture_frame(id) {
        Ok(Captured::Pending { session, urgent }) => state.capture_frame_pending(session, urgent || !with_damage),
        Ok(Captured::Failed) => {}
        // Checked above.
        Err(_) => {}
    }
}

/*
 * zwlr_screencopy_manager_v1
 */

impl<D: ScreencopyHandler> GlobalDispatch<ZwlrScreencopyManagerV1, CaptureGlobalData, D> for CaptureState {
    fn bind(
        _state: &mut D,
        _dh: &DisplayHandle,
        client: &Client,
        resource: New<ZwlrScreencopyManagerV1>,
        _global_data: &CaptureGlobalData,
        data_init: &mut DataInit<'_, D>,
    ) {
        data_init.init(resource, ());
        let program = client
            .get_data::<crate::client::ClientState>()
            .and_then(|state| state.program.as_deref());
        match client_class(client) {
            ClientClass::Portal => debug!(client = ?client.id(), "screencopy manager bound by the portal"),
            class => info!(client = ?client.id(), program, ?class, "screencopy manager bound"),
        }
    }

    fn can_view(client: Client, global_data: &CaptureGlobalData) -> bool {
        global_data.can_view(&client)
    }
}

impl<D: ScreencopyHandler> Dispatch<ZwlrScreencopyManagerV1, (), D> for CaptureState {
    fn request(
        state: &mut D,
        client: &Client,
        manager: &ZwlrScreencopyManagerV1,
        request: zwlr_screencopy_manager_v1::Request,
        _data: &(),
        _dh: &DisplayHandle,
        data_init: &mut DataInit<'_, D>,
    ) {
        use zwlr_screencopy_manager_v1::Request;
        match request {
            Request::CaptureOutput {
                frame,
                overlay_cursor,
                output,
            } => {
                let asked = Asked {
                    output,
                    paint_cursors: overlay_cursor != 0,
                    region: None,
                };
                open_frame(state, client, manager, frame, asked, data_init);
            }
            Request::CaptureOutputRegion {
                frame,
                overlay_cursor,
                output,
                x,
                y,
                width,
                height,
            } => {
                let asked = Asked {
                    output,
                    paint_cursors: overlay_cursor != 0,
                    region: Some((x, y, width, height)),
                };
                open_frame(state, client, manager, frame, asked, data_init);
            }
            // Its streams go in `destroyed`, which a disconnect reaches as well.
            Request::Destroy => {}
            _ => {}
        }
    }

    fn destroyed(state: &mut D, _client: ClientId, manager: &ZwlrScreencopyManagerV1, _data: &()) {
        state.capture_state().export_manager_destroyed(&manager.id());
    }
}

/*
 * zwlr_screencopy_frame_v1
 */

impl<D: ScreencopyHandler> Dispatch<ZwlrScreencopyFrameV1, ScreencopyFrameData, D> for CaptureState {
    fn request(
        state: &mut D,
        _client: &Client,
        frame: &ZwlrScreencopyFrameV1,
        request: zwlr_screencopy_frame_v1::Request,
        data: &ScreencopyFrameData,
        _dh: &DisplayHandle,
        _data_init: &mut DataInit<'_, D>,
    ) {
        use zwlr_screencopy_frame_v1::Request;
        // A frame without an id was sent `failed`: there is nothing to copy.
        match request {
            Request::Copy { buffer } => {
                if let Some(id) = data.id {
                    copy_frame(state, frame, id, buffer, false);
                }
            }
            Request::CopyWithDamage { buffer } => {
                if let Some(id) = data.id {
                    copy_frame(state, frame, id, buffer, true);
                }
            }
            // Cleaned up in `destroyed`, which a disconnect reaches as well.
            Request::Destroy => {}
            _ => {}
        }
    }

    fn destroyed(state: &mut D, _client: ClientId, _frame: &ZwlrScreencopyFrameV1, data: &ScreencopyFrameData) {
        if let Some(id) = data.id {
            state.capture_state().export_frame_destroyed(id);
        }
    }
}

/// Delegates `wlr-screencopy-unstable-v1` of a compositor state to [`CaptureState`]; the state
/// implements [`ScreencopyHandler`].
#[macro_export]
macro_rules! delegate_screencopy {
    ($ty: ty) => {
        ::smithay::reexports::wayland_server::delegate_global_dispatch!($ty: [
            ::smithay::reexports::wayland_protocols_wlr::screencopy::v1::server::zwlr_screencopy_manager_v1::ZwlrScreencopyManagerV1: $crate::capture::policy::CaptureGlobalData
        ] => $crate::capture::CaptureState);
        ::smithay::reexports::wayland_server::delegate_dispatch!($ty: [
            ::smithay::reexports::wayland_protocols_wlr::screencopy::v1::server::zwlr_screencopy_manager_v1::ZwlrScreencopyManagerV1: ()
        ] => $crate::capture::CaptureState);
        ::smithay::reexports::wayland_server::delegate_dispatch!($ty: [
            ::smithay::reexports::wayland_protocols_wlr::screencopy::v1::server::zwlr_screencopy_frame_v1::ZwlrScreencopyFrameV1: $crate::capture::screencopy::ScreencopyFrameData
        ] => $crate::capture::CaptureState);
    };
}

impl ScreencopyHandler for Skarn {}

crate::delegate_screencopy!(Skarn);
