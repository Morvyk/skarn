//! Capture sessions and their frames: what [`super::protocol`] creates for the clients, and the
//! API the capture renderer answers frames through.
//!
//! A session captures one source for one client. It carries the buffer constraints it last sent
//! (the size, the shm formats, the dma-buf device and formats), how many frames it delivered and
//! the damage it still owes the client. At most one frame object exists per session at a time; a
//! frame collects a buffer and the client's damage, is captured once, and ends `ready` or
//! `failed`:
//!
//! ```text
//! Building ──capture──▶ Pending ──renderer takes it──▶ InFlight ──▶ ready / failed
//!    │                    │                              │
//!    └── stopped session, └── source gone, constraints   └── session stopped: failed(stopped)
//!        buffer mismatch:     changed and the buffer no
//!        failed at once       longer matches, session
//!                             stopped or destroyed: failed
//! ```
//!
//! The renderer finds frames to draw with [`CaptureState::pending_frame`], marks one it submitted
//! with [`CaptureState::frame_in_flight`] and ends it with [`CaptureState::frame_ready`] or
//! [`CaptureState::frame_failed`]. A client may destroy a frame at any time. If it does while the
//! frame is rendered, the result is thrown away, and the session starts over: the probe that
//! found what that frame shows took it as delivered, so the renderer's damage tracking for the
//! session goes and its next frame is urgent, drawn and reported whole even if the source never
//! changes again. The damage the frame would have reported is carried to the session's next
//! `ready` as well.
//!
//! A frame outlives its session: destroying a session does not affect its frames. One still being
//! built fails with `stopped` when it is captured, one waiting for the renderer fails with
//! `stopped` at once (the renderer finds pending frames only through their session), and one
//! being rendered is delivered.
//!
//! A stopped session never captures again: it sent `stopped`, its unfinished frames failed with
//! `stopped`, and every later capture on it fails the same way. Sessions stop when their source
//! goes away, when their client loses access to capturing (a stricter `[capture] clients`), or on
//! request ([`CaptureState::stop_all`]).
//!
//! The request holds on: a session opened later on a source object whose sessions it stopped
//! opens stopped, for as long as that object exists ([`CaptureState::stop_holds`]). A client can
//! have a replacement on its way when the user stops sharing (the portal restarts a capture with
//! a new session on the same source, a destroy and a create in one flush, and never hears the
//! `stopped` of a session it destroyed), and that must not take sharing up again. A new share
//! makes a new source object, and captures.
//!
//! # Export sessions
//!
//! hyprland-toplevel-export-v1 streams frames of a window without session objects: each frame
//! carries its own buffer constraints, and there is no `stopped`. Its frames reuse this machinery
//! through a second kind of session ([`SessionResource::Export`]) and of frame
//! ([`FrameResource::Export`]): such a session sends nothing itself, keeps the constraints only
//! so the next frame can be given them, and fails its frames where an ext session would send
//! `stopped`. A pending export frame is drawn letterboxed into the buffer it was given however
//! the window changes afterwards, so new constraints never fail it. Export sessions are panel
//! previews: they light the sharing indicator only when [`Session::counts_as_sharing`] says so
//! (`[capture] indicator_previews`).

use std::{collections::HashMap, fmt, sync::Arc, time::Duration};

use smithay::{
    backend::allocator::{dmabuf::Dmabuf, format::FormatSet, Buffer as _, Format, Fourcc, Modifier},
    reexports::{
        wayland_protocols::ext::{
            image_capture_source::v1::server::ext_image_capture_source_v1::ExtImageCaptureSourceV1,
            image_copy_capture::v1::server::{
                ext_image_copy_capture_frame_v1::{ExtImageCopyCaptureFrameV1, FailureReason},
                ext_image_copy_capture_session_v1::ExtImageCopyCaptureSessionV1,
            },
        },
        wayland_server::{
            protocol::{wl_buffer::WlBuffer, wl_output, wl_shm},
            backend::ObjectId,
            Client, Resource,
        },
    },
    utils::{Buffer, Clock, Monotonic, Rectangle, Size, Transform},
    wayland::{
        dmabuf::get_dmabuf,
        shm::{with_buffer_contents, BufferAccessError, BufferData},
    },
};
use tracing::debug;

use super::{geometry::merge_damage, source::CaptureSource, CaptureState};

/// The shm formats image sessions accept, in the order they are offered. All four are formats of
/// Skarn's `wl_shm`, and a staging texture of the matching byte order reads back into each.
pub const IMAGE_SHM_FORMATS: [wl_shm::Format; 4] = [
    wl_shm::Format::Xrgb8888,
    wl_shm::Format::Argb8888,
    wl_shm::Format::Xbgr8888,
    wl_shm::Format::Abgr8888,
];

/// The dma-buf fourccs image sessions accept, in the order they are offered: the same four
/// layouts as [`IMAGE_SHM_FORMATS`].
pub const IMAGE_FOURCCS: [Fourcc; 4] = [Fourcc::Xrgb8888, Fourcc::Argb8888, Fourcc::Xbgr8888, Fourcc::Abgr8888];

/// The shm format the capture sessions of cursor sessions accept: the pointer's image needs its
/// alpha, and ARGB8888 is the layout of the compositor's cursor images and of client cursors.
pub const CURSOR_SHM_FORMATS: [wl_shm::Format; 1] = [wl_shm::Format::Argb8888];

/// Identifies a capture session (image or cursor capture session) in [`CaptureState`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct SessionId(pub(super) u64);

/// Identifies a frame object.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct FrameId(pub(super) u64);

/// Identifies a cursor session (`ext_image_copy_capture_cursor_session_v1`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct CursorSessionId(pub(super) u64);

/// What a session captures of its source.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SessionKind {
    /// Images of the source; `paint_cursors`: with the pointer drawn in when it is over the
    /// source (the `paint_cursors` option of `create_session`).
    Image { paint_cursors: bool },
    /// The pointer's image, for the cursor session (`get_capture_session`).
    Cursor(CursorSessionId),
}

/// The buffer constraints of a session: what the client must allocate its buffers as.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Constraints {
    /// `buffer_size`: every buffer must have exactly this size.
    pub size: Size<i32, Buffer>,
    /// `shm_format`s, in the order they are sent.
    pub shm: Vec<wl_shm::Format>,
    /// `dmabuf_device` and `dmabuf_format`s; `None` offers shm only (no renderer yet).
    pub dmabuf: Option<Arc<DmabufConstraints>>,
}

impl Constraints {
    /// The constraints of an image session whose source is `size` pixels large, with the
    /// renderer's `dmabuf` constraints when it has any.
    pub fn image(size: Size<i32, Buffer>, dmabuf: Option<Arc<DmabufConstraints>>) -> Self {
        Constraints {
            size,
            shm: IMAGE_SHM_FORMATS.to_vec(),
            dmabuf,
        }
    }

    /// The constraints of a cursor session's capture session whose image is `size` pixels
    /// large: ARGB8888 only, in shm or, when the renderer has any, in `dmabuf` (the renderer's
    /// constraints for that fourcc, [`DmabufConstraints::with_alpha`]).
    pub fn cursor(size: Size<i32, Buffer>, dmabuf: Option<Arc<DmabufConstraints>>) -> Self {
        Constraints {
            size,
            shm: CURSOR_SHM_FORMATS.to_vec(),
            dmabuf,
        }
    }

    /// Sends the constraints to `session` as one batch: `buffer_size`, every `shm_format`,
    /// `dmabuf_device` and every `dmabuf_format`, then `done`.
    fn send(&self, session: &ExtImageCopyCaptureSessionV1) {
        session.buffer_size(self.size.w as u32, self.size.h as u32);
        for format in &self.shm {
            session.shm_format(*format);
        }
        if let Some(dmabuf) = &self.dmabuf {
            session.dmabuf_device(dmabuf.device.to_ne_bytes().to_vec());
            for (fourcc, modifiers) in &dmabuf.formats {
                let modifiers = modifiers.iter().flat_map(|modifier| u64::from(*modifier).to_ne_bytes()).collect();
                session.dmabuf_format(*fourcc as u32, modifiers);
            }
        }
        session.done();
    }
}

/// Where dma-bufs for captures are allocated and in which layouts.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DmabufConstraints {
    /// The renderer's render node (`dmabuf_device`), the node the default dma-buf feedback names.
    pub device: libc::dev_t,
    /// For each fourcc of [`IMAGE_FOURCCS`] the renderer can render into, the modifiers it can
    /// render into it with.
    pub formats: Vec<(Fourcc, Vec<Modifier>)>,
}

impl DmabufConstraints {
    /// The constraints for a renderer on `device` that renders into `formats`; `None` when it
    /// renders into none of the capture fourccs.
    ///
    /// `Modifier::Invalid` ("whatever the allocator picks") is never offered: a buffer allocated
    /// with an implicit modifier has a layout the renderer cannot know. NVIDIA's GBM reports
    /// `Invalid` for linear allocations, so a client must name `LINEAR` explicitly when it
    /// imports such a buffer.
    pub fn new(device: libc::dev_t, formats: &FormatSet) -> Option<Self> {
        let formats: Vec<(Fourcc, Vec<Modifier>)> = IMAGE_FOURCCS
            .iter()
            .map(|fourcc| {
                let modifiers = formats
                    .iter()
                    .filter(|format| format.code == *fourcc && format.modifier != Modifier::Invalid)
                    .map(|format| format.modifier)
                    .collect();
                (*fourcc, modifiers)
            })
            .filter(|(_, modifiers): &(Fourcc, Vec<Modifier>)| !modifiers.is_empty())
            .collect();
        (!formats.is_empty()).then_some(DmabufConstraints { device, formats })
    }

    /// These constraints for images with alpha (the pointer's): ARGB8888 alone; `None` when the
    /// renderer does not render into it.
    pub fn with_alpha(&self) -> Option<Self> {
        let formats: Vec<(Fourcc, Vec<Modifier>)> = self
            .formats
            .iter()
            .filter(|(fourcc, _)| *fourcc == Fourcc::Argb8888)
            .cloned()
            .collect();
        (!formats.is_empty()).then_some(DmabufConstraints {
            device: self.device,
            formats,
        })
    }

    /// Whether a buffer of `format` may be captured into.
    fn allows(&self, format: Format) -> bool {
        self.formats
            .iter()
            .any(|(fourcc, modifiers)| *fourcc == format.code && modifiers.contains(&format.modifier))
    }
}

/// A client buffer that matched its session's constraints when its frame was captured.
#[derive(Clone, Debug)]
pub enum CaptureBuffer {
    /// A dma-buf, rendered into directly.
    Dmabuf(Dmabuf),
    /// An shm buffer of this format, read back into.
    Shm(wl_shm::Format),
}

/// Why a buffer cannot be captured into.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Mismatch {
    /// The buffer is gone: the client destroyed it, or its pool cannot be read.
    Destroyed,
    /// Neither an shm buffer nor a dma-buf (a single-pixel buffer, say).
    Unsupported,
    /// Not the size of the constraints.
    Size(Size<i32, Buffer>),
    /// An shm format the constraints do not offer.
    ShmFormat(wl_shm::Format),
    /// An shm buffer whose rows do not fit its stride or pool.
    Layout,
    /// A dma-buf, but the constraints offer none (there is no renderer).
    NoDmabuf,
    /// A dma-buf fourcc and modifier the constraints do not offer.
    DmabufFormat(Format),
    /// A dma-buf with more than one plane (the renderer renders into single-plane ones only).
    Planes(usize),
    /// A dma-buf flagged `y_invert`: captures are always upright.
    YInverted,
}

impl Mismatch {
    /// The reason the frame fails with: a destroyed buffer is a runtime error the client may
    /// retry with another buffer, everything else a buffer to reallocate.
    pub fn reason(&self) -> FailureReason {
        match self {
            Mismatch::Destroyed => FailureReason::Unknown,
            _ => FailureReason::BufferConstraints,
        }
    }
}

impl fmt::Display for Mismatch {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Mismatch::Destroyed => f.write_str("the buffer was destroyed"),
            Mismatch::Unsupported => f.write_str("neither an shm buffer nor a dma-buf"),
            Mismatch::Size(size) => write!(f, "buffer size {}x{}", size.w, size.h),
            Mismatch::ShmFormat(format) => write!(f, "shm format {format:?}"),
            Mismatch::Layout => f.write_str("the rows do not fit the stride or the pool"),
            Mismatch::NoDmabuf => f.write_str("a dma-buf, but only shm is offered"),
            Mismatch::DmabufFormat(format) => {
                write!(f, "dma-buf format {:?} modifier {:?}", format.code, format.modifier)
            }
            Mismatch::Planes(planes) => write!(f, "a dma-buf with {planes} planes"),
            Mismatch::YInverted => f.write_str("a y-inverted dma-buf"),
        }
    }
}

/// Whether `buffer` can be captured into under `constraints`.
pub fn check_buffer(buffer: &WlBuffer, constraints: &Constraints) -> Result<CaptureBuffer, Mismatch> {
    if !buffer.is_alive() {
        return Err(Mismatch::Destroyed);
    }
    if let Ok(dmabuf) = get_dmabuf(buffer) {
        return check_dmabuf(dmabuf, constraints).map(|()| CaptureBuffer::Dmabuf(dmabuf.clone()));
    }
    match with_buffer_contents(buffer, |_, len, data| check_shm(len, data, constraints)) {
        Ok(checked) => checked.map(CaptureBuffer::Shm),
        Err(BufferAccessError::NotManaged) => Err(Mismatch::Unsupported),
        // The pool could not be read, which killed the client already.
        Err(_) => Err(Mismatch::Destroyed),
    }
}

/// Whether a dma-buf can be captured into under `constraints`.
fn check_dmabuf(dmabuf: &Dmabuf, constraints: &Constraints) -> Result<(), Mismatch> {
    let Some(allowed) = &constraints.dmabuf else {
        return Err(Mismatch::NoDmabuf);
    };
    if dmabuf.size() != constraints.size {
        return Err(Mismatch::Size(dmabuf.size()));
    }
    if dmabuf.num_planes() != 1 {
        return Err(Mismatch::Planes(dmabuf.num_planes()));
    }
    if dmabuf.y_inverted() {
        return Err(Mismatch::YInverted);
    }
    if !allowed.allows(dmabuf.format()) {
        return Err(Mismatch::DmabufFormat(dmabuf.format()));
    }
    Ok(())
}

/// Whether an shm buffer described by `data` in a pool of `len` bytes can be captured into.
fn check_shm(len: usize, data: BufferData, constraints: &Constraints) -> Result<wl_shm::Format, Mismatch> {
    let size: Size<i32, Buffer> = (data.width, data.height).into();
    if size != constraints.size {
        return Err(Mismatch::Size(size));
    }
    if !constraints.shm.contains(&data.format) {
        return Err(Mismatch::ShmFormat(data.format));
    }
    // wl_shm checked the layout against the pool when the buffer was created, and pools only
    // grow. The copy into the buffer relies on it, though, so it is checked again here.
    let row = i64::from(data.width) * 4;
    let end = i64::from(data.offset) + i64::from(data.stride) * i64::from(data.height - 1) + row;
    if i64::from(data.stride) < row || data.offset < 0 || end > len as i64 {
        return Err(Mismatch::Layout);
    }
    Ok(data.format)
}

/// The protocol object behind a session.
#[derive(Debug)]
pub enum SessionResource {
    /// An `ext_image_copy_capture_session_v1`, which is sent the constraints and `stopped`.
    Ext(ExtImageCopyCaptureSessionV1),
    /// A stream of hyprland export frames: `manager` is the export manager object that asks, of
    /// `client`. It has no object of its own, so nothing is sent to it: its frames carry the
    /// constraints.
    Export { manager: ObjectId, client: Client },
}

impl SessionResource {
    /// The client whose session it is (for `[capture] clients`); `None` once it is gone.
    pub fn client(&self) -> Option<Client> {
        match self {
            SessionResource::Ext(session) => session.client(),
            SessionResource::Export { client, .. } => Some(client.clone()),
        }
    }
}

/// The events a hyprland export frame is sent when it ends, as that protocol's frame object
/// implements them. A trait rather than the generated type, so the session machinery does not
/// depend on the protocol module that creates such frames, and its tests can watch a fake one.
pub trait ExportFrame: fmt::Debug {
    /// Whether the client still has the object.
    fn is_alive(&self) -> bool;
    /// `flags`.
    fn flags(&self, flags: u32);
    /// `damage`, in buffer coordinates.
    fn damage(&self, x: u32, y: u32, width: u32, height: u32);
    /// `ready`, with the presentation time (`CLOCK_MONOTONIC`).
    fn ready(&self, tv_sec_hi: u32, tv_sec_lo: u32, tv_nsec: u32);
    /// `failed` (the protocol gives no reason).
    fn failed(&self);
}

/// The protocol object behind a frame.
#[derive(Debug)]
pub enum FrameResource {
    Ext(ExtImageCopyCaptureFrameV1),
    Export(Box<dyn ExportFrame>),
}

impl FrameResource {
    /// Whether the client still has the object.
    pub fn is_alive(&self) -> bool {
        match self {
            FrameResource::Ext(frame) => frame.is_alive(),
            FrameResource::Export(frame) => frame.is_alive(),
        }
    }

    /// Delivers the frame: `damage` changed since the session's last frame, and the content is
    /// what is shown at `presented`. An ext frame is sent `transform`, the damage,
    /// `presentation_time` and `ready`; an export frame `flags` (none), the damage unless
    /// `send_damage` is false (the client asked to `ignore_damage`) and `ready`.
    fn ready(&self, damage: &[Rectangle<i32, Buffer>], presented: Duration, send_damage: bool) {
        let secs = presented.as_secs();
        let (hi, lo, nsec) = ((secs >> 32) as u32, secs as u32, presented.subsec_nanos());
        match self {
            FrameResource::Ext(frame) => {
                frame.transform(wl_output::Transform::Normal);
                for rect in damage {
                    frame.damage(rect.loc.x, rect.loc.y, rect.size.w, rect.size.h);
                }
                frame.presentation_time(hi, lo, nsec);
                frame.ready();
            }
            FrameResource::Export(frame) => {
                frame.flags(0);
                if send_damage {
                    // Merged damage lies within the buffer, so it is never negative.
                    for rect in damage {
                        let (x, y) = (rect.loc.x.max(0) as u32, rect.loc.y.max(0) as u32);
                        frame.damage(x, y, rect.size.w.max(0) as u32, rect.size.h.max(0) as u32);
                    }
                }
                frame.ready(hi, lo, nsec);
            }
        }
    }

    /// Fails the frame: `failed(reason)` for an ext frame, `failed` for an export frame.
    fn failed(&self, reason: FailureReason) {
        match self {
            FrameResource::Ext(frame) => frame.failed(reason),
            FrameResource::Export(frame) => frame.failed(),
        }
    }
}

/// A capture session: an `ext_image_copy_capture_session_v1` (image sessions and the capture
/// sessions of cursor sessions alike) or a stream of hyprland export frames.
#[derive(Debug)]
pub struct Session {
    /// Its id.
    pub id: SessionId,
    /// The protocol object.
    pub resource: SessionResource,
    /// What it captures (a copy: the source object may be gone).
    pub source: CaptureSource,
    /// The source object it was opened on (a cursor session's, for its capture session), which
    /// [`CaptureState::stop_all`] holds stopped; export sessions have none.
    pub(super) origin: Option<ExtImageCaptureSourceV1>,
    /// Whether it lights the sharing indicator ([`CaptureState::active_sessions`]) and is
    /// ended by [`CaptureState::stop_all`]: always for ext sessions, as `[capture]
    /// indicator_previews` says for export sessions (panel previews).
    pub counts_as_sharing: bool,
    /// Images (with or without the pointer) or cursor images.
    pub kind: SessionKind,
    /// The constraints last sent; `None` once stopped.
    pub constraints: Option<Constraints>,
    /// `stopped` was sent: the session never captures again.
    pub stopped: bool,
    /// Its one frame object, if the client has one.
    pub frame: Option<FrameId>,
    /// How many frames reached `ready`.
    pub delivered: u64,
    /// The source may have changed while no frame was pending: the next capture is urgent.
    pub stale: bool,
    /// Damage of frames the client destroyed while they were rendered, reported with the next
    /// `ready`.
    pub carry_damage: Vec<Rectangle<i32, Buffer>>,
    /// When it was created, on the compositor's monotonic clock (the IPC's `since_ms`).
    pub started: Duration,
}

/// Now on the monotonic clock Skarn's `clock` reads, which the IPC's `time_ms` is.
fn monotonic_now() -> Duration {
    Clock::<Monotonic>::new().now().into()
}

impl Session {
    /// A new, not yet announced session, opened on the source object `origin`.
    pub(super) fn new(
        id: SessionId,
        resource: ExtImageCopyCaptureSessionV1,
        source: CaptureSource,
        origin: ExtImageCaptureSourceV1,
        kind: SessionKind,
    ) -> Self {
        Session {
            id,
            resource: SessionResource::Ext(resource),
            source,
            origin: Some(origin),
            counts_as_sharing: true,
            kind,
            constraints: None,
            stopped: false,
            frame: None,
            delivered: 0,
            stale: false,
            carry_damage: Vec::new(),
            started: monotonic_now(),
        }
    }

    /// A new, not yet announced export session of the export manager `manager` of `client`,
    /// lighting the sharing indicator when `counts_as_sharing`.
    pub(super) fn export(
        id: SessionId,
        manager: ObjectId,
        client: Client,
        source: CaptureSource,
        kind: SessionKind,
        counts_as_sharing: bool,
    ) -> Self {
        Session {
            id,
            resource: SessionResource::Export { manager, client },
            source,
            origin: None,
            counts_as_sharing,
            kind,
            constraints: None,
            stopped: false,
            frame: None,
            delivered: 0,
            stale: false,
            carry_damage: Vec::new(),
            started: monotonic_now(),
        }
    }

    /// A session of hyprland export frames.
    pub fn is_export(&self) -> bool {
        matches!(self.resource, SessionResource::Export { .. })
    }

    /// An image session (not the capture session of a cursor session).
    pub fn is_image(&self) -> bool {
        matches!(self.kind, SessionKind::Image { .. })
    }

    /// Whether the session still captures: an image session that has not stopped.
    pub fn is_live(&self) -> bool {
        self.is_image() && !self.stopped
    }

    /// Whether it counts for the sharing indicator: a live session that
    /// [`counts_as_sharing`](Session::counts_as_sharing).
    pub fn is_sharing(&self) -> bool {
        self.is_live() && self.counts_as_sharing
    }

    /// Whether adding, stopping or removing it changes what the handler is told of
    /// ([`CaptureHandler::capture_sessions_changed`](super::protocol::CaptureHandler)).
    fn reported(&self) -> bool {
        self.is_image() && self.counts_as_sharing
    }
}

/// How a frame's buffer differs from its session's captures, which are the whole source,
/// upright. wlr-screencopy frames have one when they show a part of an output
/// (`capture_output_region`), or an output that is turned or mirrored: that protocol has no
/// event for a transform, and its clients take the picture to be as the monitor is wired (they
/// turn it upright themselves, by the `wl_output`'s transform).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Shape {
    /// The buffer size of the source's captures when the frame was made.
    pub source: Size<i32, Buffer>,
    /// The part of a capture the frame shows.
    pub crop: Rectangle<i32, Buffer>,
    /// How that part is turned on its way into the frame's buffer.
    pub transform: Transform,
}

impl Shape {
    /// The shape of a frame showing `crop` of captures of `source` size, turned by `transform`;
    /// `None` for a frame that is simply the whole capture, upright.
    pub fn new(source: Size<i32, Buffer>, crop: Rectangle<i32, Buffer>, transform: Transform) -> Option<Shape> {
        let plain = crop == Rectangle::from_size(source) && transform == Transform::Normal;
        (!plain).then_some(Shape {
            source,
            crop,
            transform,
        })
    }

    /// The size of the frame's buffer.
    pub fn buffer_size(&self) -> Size<i32, Buffer> {
        self.transform.transform_size(self.crop.size)
    }

    /// Where `rect` of a capture is in the frame's buffer; `None` when the frame shows none of
    /// it.
    pub fn place(&self, rect: Rectangle<i32, Buffer>) -> Option<Rectangle<i32, Buffer>> {
        let part = rect.intersection(self.crop)?;
        let local = Rectangle::new(part.loc - self.crop.loc, part.size);
        Some(self.transform.transform_rect_in(local, &self.crop.size))
    }
}

/// Where a frame is in its life.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FrameState {
    /// Collecting a buffer and damage; `capture` not sent yet.
    Building,
    /// Captured, waiting for the renderer.
    Pending,
    /// Submitted by the renderer, waiting for the GPU.
    InFlight,
    /// `ready` or `failed` was sent.
    Finished,
}

/// An `ext_image_copy_capture_frame_v1` or a hyprland export frame.
#[derive(Debug)]
pub struct FrameRecord {
    /// The protocol object.
    pub resource: FrameResource,
    /// The session that created it (which may be gone: frames outlive their session).
    pub session: SessionId,
    /// The buffer attached last.
    pub buffer: Option<WlBuffer>,
    /// The buffer as checked by `capture`.
    pub capture: Option<CaptureBuffer>,
    /// The buffer size the frame was captured at.
    pub size: Size<i32, Buffer>,
    /// The client's `damage_buffer` rectangles.
    pub damage: Vec<Rectangle<i32, Buffer>>,
    /// Where it is in its life.
    pub state: FrameState,
    /// An export frame whose client asked not to be told the damage (`copy`'s `ignore_damage`).
    pub ignore_damage: bool,
    /// An export frame's own constraints, sent in its `buffer` events: its buffer is checked
    /// against them rather than its session's, which may change before it is captured.
    pub constraints: Option<Constraints>,
    /// How its buffer differs from the session's captures (some wlr-screencopy frames).
    pub shape: Option<Shape>,
}

impl FrameRecord {
    /// A frame the client just created on `session`.
    pub(super) fn new(resource: ExtImageCopyCaptureFrameV1, session: SessionId) -> Self {
        FrameRecord::with(FrameResource::Ext(resource), session, None)
    }

    /// An export frame just created on `session`, which was sent `constraints`.
    pub(super) fn export(resource: Box<dyn ExportFrame>, session: SessionId, constraints: Constraints) -> Self {
        FrameRecord::with(FrameResource::Export(resource), session, Some(constraints))
    }

    /// The frame with `shape`, which its constraints were made for.
    pub(super) fn shaped(mut self, shape: Option<Shape>) -> Self {
        self.shape = shape;
        self
    }

    fn with(resource: FrameResource, session: SessionId, constraints: Option<Constraints>) -> Self {
        FrameRecord {
            resource,
            session,
            buffer: None,
            capture: None,
            size: Size::default(),
            damage: Vec::new(),
            state: FrameState::Building,
            ignore_damage: false,
            constraints,
            shape: None,
        }
    }

    /// Sends `failed` and ends the frame.
    fn fail(&mut self, reason: FailureReason) {
        self.resource.failed(reason);
        self.state = FrameState::Finished;
    }
}

/// A captured frame the renderer has to draw.
#[derive(Clone, Debug)]
pub struct PendingFrame {
    /// The frame.
    pub frame: FrameId,
    /// Its session.
    pub session: SessionId,
    /// The buffer to draw into.
    pub buffer: WlBuffer,
    /// What kind of buffer it is.
    pub target: CaptureBuffer,
    /// The damage the client reported for the buffer (what it may have changed since it last
    /// held a capture).
    pub damage: Vec<Rectangle<i32, Buffer>>,
    /// Draw the pointer when it is over the source.
    pub paint_cursors: bool,
    /// The size of its buffer: its session's at the time it was captured.
    pub size: Size<i32, Buffer>,
    /// How its buffer differs from the session's captures ([`FrameRecord::shape`]).
    pub shape: Option<Shape>,
}

impl PendingFrame {
    /// Whether the frame's buffer is one for captures of `source` size: no longer so when the
    /// source changed its size after the frame was captured.
    pub fn fits(&self, source: Size<i32, Buffer>) -> bool {
        match self.shape {
            Some(shape) => shape.source == source,
            None => self.size == source,
        }
    }
}

/// How `capture` went for a frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Captured {
    /// The frame waits for the renderer; `urgent`: it must be produced even if the source does
    /// not change (the session's first frame, or the source changed while no frame was pending).
    Pending { session: SessionId, urgent: bool },
    /// The frame failed at once.
    Failed,
}

/// A request a frame may not receive in its current state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum FrameMisuse {
    /// `attach_buffer`, `damage_buffer` or `capture` after `capture`.
    AlreadyCaptured,
    /// `capture` without a buffer.
    NoBuffer,
}

/*
 * What the protocol layer does to sessions and frames.
 */

impl CaptureState {
    /// A fresh id for a session, frame or cursor session.
    pub(super) fn next_id(&mut self) -> u64 {
        self.last_id += 1;
        self.last_id
    }

    /// Adds `session` and announces it: `constraints`, or `stopped` when there are none (its
    /// source is gone or its client may not capture).
    pub(super) fn add_session(&mut self, mut session: Session, constraints: Option<Constraints>) {
        match constraints {
            Some(constraints) => {
                if let SessionResource::Ext(resource) = &session.resource {
                    constraints.send(resource);
                }
                session.constraints = Some(constraints);
            }
            None => {
                if let SessionResource::Ext(resource) = &session.resource {
                    resource.stopped();
                }
                session.stopped = true;
            }
        }
        if session.reported() {
            self.sessions_changed = true;
        }
        self.sessions.insert(session.id, session);
    }

    /// The client destroyed `session` (or disconnected). Its frames stay: one still being built
    /// fails with `stopped` when it is captured, one waiting for the renderer fails with `stopped`
    /// now (nothing would ever find it again), and one being rendered is delivered.
    pub(super) fn remove_session(&mut self, session: SessionId) {
        if let Some(removed) = self.sessions.remove(&session) {
            if removed.reported() {
                self.sessions_changed = true;
            }
        }
        for record in self.frames.values_mut() {
            if record.session == session && record.state == FrameState::Pending {
                record.fail(FailureReason::Stopped);
            }
        }
    }

    /// The frame `frame` was created on `session`. `false` when the session already has one
    /// (`duplicate_frame`).
    pub(super) fn add_frame(&mut self, frame: FrameId, record: FrameRecord) -> bool {
        let session = record.session;
        if let Some(session) = self.sessions.get_mut(&session) {
            if session.frame.is_some() {
                return false;
            }
            session.frame = Some(frame);
        }
        self.frames.insert(frame, record);
        true
    }

    /// `attach_buffer`.
    pub(super) fn attach_buffer(&mut self, frame: FrameId, buffer: WlBuffer) -> Result<(), FrameMisuse> {
        let record = building(&mut self.frames, frame)?;
        record.buffer = Some(buffer);
        Ok(())
    }

    /// `damage_buffer` (already checked for a valid rectangle).
    pub(super) fn damage_buffer(&mut self, frame: FrameId, damage: Rectangle<i32, Buffer>) -> Result<(), FrameMisuse> {
        let record = building(&mut self.frames, frame)?;
        record.damage.push(damage);
        Ok(())
    }

    /// `capture`: the frame fails at once on a stopped (or destroyed) session or with a buffer
    /// that does not match the constraints, and waits for the renderer otherwise.
    pub(super) fn capture_frame(&mut self, frame: FrameId) -> Result<Captured, FrameMisuse> {
        let record = building(&mut self.frames, frame)?;
        let buffer = record.buffer.clone().ok_or(FrameMisuse::NoBuffer)?;
        let Some(session) = self.sessions.get_mut(&record.session).filter(|session| !session.stopped) else {
            record.fail(FailureReason::Stopped);
            return Ok(Captured::Failed);
        };
        // A live session always has constraints; an export frame has its own.
        let Some(constraints) = record.constraints.as_ref().or(session.constraints.as_ref()) else {
            record.fail(FailureReason::Stopped);
            return Ok(Captured::Failed);
        };
        match check_buffer(&buffer, constraints) {
            Ok(target) => {
                record.capture = Some(target);
                record.size = constraints.size;
                record.state = FrameState::Pending;
                let urgent = session.delivered == 0 || session.stale;
                session.stale = false;
                Ok(Captured::Pending {
                    session: session.id,
                    urgent,
                })
            }
            Err(mismatch) => {
                debug!(session = session.id.0, "capture into an unsuitable buffer: {mismatch}");
                record.fail(mismatch.reason());
                Ok(Captured::Failed)
            }
        }
    }

    /// The client destroyed `frame` (or disconnected). A frame being rendered is kept until the
    /// renderer is done with it, so its damage can be carried over, and its session starts over:
    /// the probe that drew the frame took what changed as delivered, and on a source that no
    /// longer changes the next frame would wait for a change forever, even as the session's first
    /// one. The renderer's state for the session goes, so that frame is drawn and reported whole,
    /// and it is urgent. The next frame's `capture` always comes after this: a session has one
    /// frame object at a time.
    pub(super) fn remove_frame(&mut self, frame: FrameId) {
        let Some(record) = self.frames.get(&frame) else {
            return;
        };
        let (session, in_flight) = (record.session, record.state == FrameState::InFlight);
        if let Some(entry) = self.sessions.get_mut(&session) {
            if entry.frame == Some(frame) {
                entry.frame = None;
            }
            if in_flight {
                entry.stale = true;
            }
        }
        if in_flight {
            self.renders.remove(&session);
        } else {
            self.frames.remove(&frame);
        }
    }

    /// Whether any image session still captures.
    pub(super) fn has_live_sessions(&self) -> bool {
        self.sessions.values().any(Session::is_live)
    }

    /// Takes the "image sessions changed" mark.
    pub(super) fn take_sessions_changed(&mut self) -> bool {
        std::mem::take(&mut self.sessions_changed)
    }
}

/// The frame `frame` of `frames` if it has not been captured yet.
fn building(frames: &mut HashMap<FrameId, FrameRecord>, frame: FrameId) -> Result<&mut FrameRecord, FrameMisuse> {
    match frames.get_mut(&frame) {
        Some(record) if record.state == FrameState::Building => Ok(record),
        _ => Err(FrameMisuse::AlreadyCaptured),
    }
}

/*
 * The renderer's side.
 */

// Partly for consumers that do not exist yet (the sharing indicator, a "stop sharing" binding).
#[cfg_attr(not(test), allow(dead_code))]
impl CaptureState {
    /// The session `session`.
    pub fn session(&self, session: SessionId) -> Option<&Session> {
        self.sessions.get(&session)
    }

    /// Every session (image sessions and the capture sessions of cursor sessions).
    pub fn sessions(&self) -> impl Iterator<Item = &Session> + '_ {
        self.sessions.values()
    }

    /// The captured frame of `session` that waits for the renderer.
    pub fn pending_frame(&self, session: SessionId) -> Option<PendingFrame> {
        let session = self.sessions.get(&session)?;
        let frame = session.frame?;
        let record = self.frames.get(&frame).filter(|record| record.state == FrameState::Pending)?;
        Some(PendingFrame {
            frame,
            session: session.id,
            buffer: record.buffer.clone()?,
            target: record.capture.clone()?,
            damage: record.damage.clone(),
            paint_cursors: matches!(session.kind, SessionKind::Image { paint_cursors: true }),
            size: record.size,
            shape: record.shape,
        })
    }

    /// Whether the renderer still delivers `frame` once the GPU is done with it: it is in flight,
    /// and neither failed meanwhile (its session stopped) nor was destroyed by its client. Only
    /// such a frame's buffer may still be written: a client may reuse its buffer once the frame
    /// failed or it destroyed the frame.
    pub fn delivers(&self, frame: FrameId) -> bool {
        self.frames
            .get(&frame)
            .is_some_and(|record| record.state == FrameState::InFlight && record.resource.is_alive())
    }

    /// The renderer submitted `frame`: it is no longer pending, and is delivered even if the
    /// constraints change before the GPU is done. A frame of a cursor session's capture session
    /// shows the pointer's image as the cursor session last saw it.
    pub fn frame_in_flight(&mut self, frame: FrameId) {
        if let Some(record) = self.frames.get_mut(&frame).filter(|record| record.state == FrameState::Pending) {
            record.state = FrameState::InFlight;
            if let Some(SessionKind::Cursor(cursor)) = self.sessions.get(&record.session).map(|session| session.kind) {
                if let Some(cursor) = self.cursor_sessions.get_mut(&cursor) {
                    cursor.frame_in_flight(frame);
                }
            }
        }
    }

    /// The renderer finished `frame`: `damage` changed since the session's last delivered frame
    /// (full damage for its first frame), and the content is what is shown at `presented`
    /// (`CLOCK_MONOTONIC`). Sends `transform`, the damage (with what cancelled frames left
    /// over), `presentation_time` and `ready` (an export frame: `flags`, the damage unless it
    /// ignores it, and `ready`); for a cursor session's capture session, the
    /// cursor session's `hotspot` comes first when its client does not know the image's. A frame
    /// the client destroyed meanwhile leaves its damage to the session's next frame.
    pub fn frame_ready(&mut self, frame: FrameId, damage: &[Rectangle<i32, Buffer>], presented: Duration) {
        let Some(record) = self.frames.get_mut(&frame) else {
            return;
        };
        let session = self.sessions.get_mut(&record.session);
        if !record.resource.is_alive() {
            // Destroyed while it was rendered (unless its session stopped meanwhile, which
            // ended the frame and needs no damage).
            if let Some(session) = session.filter(|_| record.state == FrameState::InFlight) {
                let carried = session.carry_damage.drain(..).chain(damage.iter().copied());
                session.carry_damage = merge_damage(carried, record.size);
            }
            self.frames.remove(&frame);
            return;
        }
        if !matches!(record.state, FrameState::Pending | FrameState::InFlight) {
            return;
        }

        let full = Rectangle::from_size(record.size);
        let damage = match session {
            // The first frame of a session always carries full damage.
            Some(session) if session.delivered == 0 => vec![full],
            Some(session) => merge_damage(session.carry_damage.drain(..).chain(damage.iter().copied()), record.size),
            // The client destroyed the session while the frame was rendered.
            None => merge_damage(damage.iter().copied(), record.size),
        };
        if let Some(session) = self.sessions.get_mut(&record.session) {
            session.delivered += 1;
            session.carry_damage.clear();
            if let SessionKind::Cursor(cursor) = session.kind {
                if let Some(cursor) = self.cursor_sessions.get_mut(&cursor) {
                    cursor.frame_ready(frame);
                }
            }
        }

        record.resource.ready(&damage, presented, !record.ignore_damage);
        record.state = FrameState::Finished;
    }

    /// The renderer could not produce `frame`: sends `failed(reason)`. `buffer_constraints` when
    /// the buffer turned out unusable (a dma-buf the driver refuses to bind), `unknown` for a
    /// runtime error the client may retry.
    pub fn frame_failed(&mut self, frame: FrameId, reason: FailureReason) {
        let Some(record) = self.frames.get_mut(&frame) else {
            return;
        };
        if !record.resource.is_alive() {
            self.frames.remove(&frame);
            return;
        }
        if matches!(record.state, FrameState::Pending | FrameState::InFlight) {
            record.fail(reason);
        }
    }

    /// The source of `session` may have changed while no frame was pending: its next capture is
    /// produced at once rather than when the source next changes.
    pub fn mark_stale(&mut self, session: SessionId) {
        if let Some(session) = self.sessions.get_mut(&session) {
            session.stale = true;
        }
    }

    /// The constraints of `session` are `constraints` now; `None` stops the session (its source
    /// is gone). New constraints are sent as a batch, and a pending frame whose buffer does not
    /// match them fails with `buffer_constraints`. A frame being rendered is still delivered: its
    /// buffer matched when it was drawn. An export session only keeps them for its next frame:
    /// its pending frame is drawn letterboxed into the buffer it has.
    pub fn update_constraints(&mut self, session: SessionId, constraints: Option<Constraints>) {
        let Some(constraints) = constraints else {
            self.stop_session(session);
            return;
        };
        let Some(entry) = self.sessions.get_mut(&session) else {
            return;
        };
        if entry.stopped || entry.constraints.as_ref() == Some(&constraints) {
            return;
        }
        let size = constraints.size;
        debug!(session = session.0, source = %entry.source, width = size.w, height = size.h, "capture constraints changed");
        let SessionResource::Ext(resource) = &entry.resource else {
            entry.constraints = Some(constraints);
            return;
        };
        constraints.send(resource);
        let pending = entry.frame.and_then(|frame| self.frames.get_mut(&frame));
        if let Some(record) = pending.filter(|record| record.state == FrameState::Pending) {
            let still_fits = record
                .buffer
                .as_ref()
                .is_some_and(|buffer| check_buffer(buffer, &constraints).is_ok());
            if !still_fits {
                record.fail(FailureReason::BufferConstraints);
            }
        }
        entry.constraints = Some(constraints);
    }

    /// Stops `session`: sends `stopped` (an export session has no such event), and its captured
    /// frames fail with `stopped`.
    pub fn stop_session(&mut self, session: SessionId) {
        let Some(entry) = self.sessions.get_mut(&session) else {
            return;
        };
        if entry.stopped {
            return;
        }
        debug!(session = session.0, source = %entry.source, "capture session stopped");
        if let SessionResource::Ext(resource) = &entry.resource {
            resource.stopped();
        }
        entry.stopped = true;
        entry.constraints = None;
        if entry.reported() {
            self.sessions_changed = true;
        }
        for record in self.frames.values_mut() {
            if record.session == session && matches!(record.state, FrameState::Pending | FrameState::InFlight) {
                record.fail(FailureReason::Stopped);
            }
        }
    }

    /// Stops every image session that counts as sharing and ends every cursor session (the user
    /// ends all screen sharing); previews the indicator does not show go on. The source objects
    /// they were opened on stay stopped: a session opened on one later opens stopped
    /// ([`CaptureState::stop_holds`]).
    pub fn stop_all(&mut self) {
        self.stop_holds.retain(Resource::is_alive);
        let live: Vec<SessionId> = self.sessions.values().filter(|s| s.is_sharing()).map(|s| s.id).collect();
        for session in live {
            if let Some(origin) = self.sessions[&session].origin.clone() {
                self.hold_stopped(origin);
            }
            self.stop_session(session);
        }
        let cursors: Vec<ExtImageCaptureSourceV1> = self
            .cursor_sessions
            .values()
            .filter(|cursor| !cursor.ended)
            .map(|cursor| cursor.origin.clone())
            .collect();
        for origin in cursors {
            self.hold_stopped(origin);
        }
        self.end_cursor_sessions();
    }

    /// Keeps the source object `origin` stopped, for as long as it exists.
    fn hold_stopped(&mut self, origin: ExtImageCaptureSourceV1) {
        if origin.is_alive() && !self.stop_holds.contains(&origin) {
            self.stop_holds.push(origin);
        }
    }

    /// Whether [`CaptureState::stop_all`] stopped the sessions of the source object `origin`: a
    /// session or cursor session opened on it opens stopped (ended). The portal restarts a
    /// capture with a new session on the same source object; a new share makes a new one.
    pub(super) fn stop_holds(&self, origin: &ExtImageCaptureSourceV1) -> bool {
        self.stop_holds.contains(origin)
    }

    /// How many image sessions capture right now (not the capture sessions of cursor sessions,
    /// not thumbnails, not previews unless `[capture] indicator_previews`): what a "screen is
    /// being shared" indicator shows.
    pub fn active_sessions(&self) -> usize {
        self.sessions.values().filter(|session| session.is_sharing()).count()
    }

    /// Whether an image session captures `source`.
    pub fn is_capturing(&self, source: &CaptureSource) -> bool {
        self.sessions
            .values()
            .any(|session| session.is_live() && session.source == *source)
    }
}

#[cfg(test)]
mod tests {
    use smithay::backend::allocator::dmabuf::DmabufFlags;

    use super::*;

    fn formats(list: &[(Fourcc, Modifier)]) -> FormatSet {
        list.iter()
            .map(|(code, modifier)| Format {
                code: *code,
                modifier: *modifier,
            })
            .collect()
    }

    /// A dma-buf over a memfd: enough for everything but the GPU.
    fn dmabuf(size: (i32, i32), fourcc: Fourcc, modifier: Modifier, planes: u32, flags: DmabufFlags) -> Dmabuf {
        let mut builder = Dmabuf::builder(size, fourcc, modifier, flags);
        for _ in 0..planes {
            let fd = rustix::fs::memfd_create("skarn-test-dmabuf", rustix::fs::MemfdFlags::CLOEXEC).unwrap();
            builder.add_plane(fd, 0, size.0 as u32 * 4);
        }
        builder.build().unwrap()
    }

    #[test]
    fn dmabuf_constraints_group_modifiers_by_fourcc_without_invalid() {
        const NV_BLOCK: Modifier = Modifier::Unrecognized(0x0300_0000_0060_6014);
        let renderer = formats(&[
            (Fourcc::Argb8888, Modifier::Linear),
            (Fourcc::Argb8888, Modifier::Invalid),
            (Fourcc::Argb8888, NV_BLOCK),
            (Fourcc::Xrgb8888, Modifier::Linear),
            (Fourcc::Xrgb2101010, Modifier::Linear), // not a capture fourcc
            (Fourcc::Abgr8888, Modifier::Invalid),   // nothing but Invalid: not offered
        ]);
        let constraints = DmabufConstraints::new(0xe280, &renderer).unwrap();
        assert_eq!(constraints.device, 0xe280);
        assert_eq!(
            constraints.formats,
            [
                (Fourcc::Xrgb8888, vec![Modifier::Linear]),
                (Fourcc::Argb8888, vec![Modifier::Linear, NV_BLOCK]),
            ]
        );
        assert!(DmabufConstraints::new(0xe280, &formats(&[(Fourcc::Argb8888, Modifier::Invalid)])).is_none());
    }

    #[test]
    fn image_constraints_offer_the_four_shm_formats_in_order() {
        let constraints = Constraints::image((640, 480).into(), None);
        assert_eq!(constraints.shm, IMAGE_SHM_FORMATS);
        assert_eq!(constraints.shm[0], wl_shm::Format::Xrgb8888);
    }

    #[test]
    fn dmabufs_must_match_size_layout_and_format() {
        let renderer = formats(&[(Fourcc::Xrgb8888, Modifier::Linear), (Fourcc::Argb8888, Modifier::Linear)]);
        let offered = Constraints::image((64, 32).into(), DmabufConstraints::new(1, &renderer).map(Arc::new));
        let none = DmabufFlags::empty();

        let good = dmabuf((64, 32), Fourcc::Xrgb8888, Modifier::Linear, 1, none);
        assert_eq!(check_dmabuf(&good, &offered), Ok(()));

        let small = dmabuf((32, 32), Fourcc::Xrgb8888, Modifier::Linear, 1, none);
        assert_eq!(check_dmabuf(&small, &offered), Err(Mismatch::Size((32, 32).into())));
        let implicit = dmabuf((64, 32), Fourcc::Xrgb8888, Modifier::Invalid, 1, none);
        assert!(matches!(check_dmabuf(&implicit, &offered), Err(Mismatch::DmabufFormat(_))));
        let tiled = dmabuf((64, 32), Fourcc::Argb8888, Modifier::I915_x_tiled, 1, none);
        assert!(matches!(check_dmabuf(&tiled, &offered), Err(Mismatch::DmabufFormat(_))));
        let other = dmabuf((64, 32), Fourcc::Abgr8888, Modifier::Linear, 1, none);
        assert!(matches!(check_dmabuf(&other, &offered), Err(Mismatch::DmabufFormat(_))));
        let planar = dmabuf((64, 32), Fourcc::Xrgb8888, Modifier::Linear, 2, none);
        assert_eq!(check_dmabuf(&planar, &offered), Err(Mismatch::Planes(2)));
        let inverted = dmabuf((64, 32), Fourcc::Xrgb8888, Modifier::Linear, 1, DmabufFlags::Y_INVERT);
        assert_eq!(check_dmabuf(&inverted, &offered), Err(Mismatch::YInverted));

        // No renderer: shm only.
        let shm_only = Constraints::image((64, 32).into(), None);
        assert_eq!(check_dmabuf(&good, &shm_only), Err(Mismatch::NoDmabuf));
    }

    #[test]
    fn shm_buffers_must_match_size_format_and_fit_their_pool() {
        let constraints = Constraints::image((64, 32).into(), None);
        let data = |width, height, stride, offset, format| BufferData {
            offset,
            width,
            height,
            stride,
            format,
        };
        let len = 64 * 4 * 32;
        assert_eq!(
            check_shm(len, data(64, 32, 256, 0, wl_shm::Format::Argb8888), &constraints),
            Ok(wl_shm::Format::Argb8888)
        );
        assert_eq!(
            check_shm(len, data(64, 31, 256, 0, wl_shm::Format::Argb8888), &constraints),
            Err(Mismatch::Size((64, 31).into()))
        );
        assert_eq!(
            check_shm(len, data(64, 32, 256, 0, wl_shm::Format::Rgb565), &constraints),
            Err(Mismatch::ShmFormat(wl_shm::Format::Rgb565))
        );
        assert_eq!(
            check_shm(len, data(64, 32, 128, 0, wl_shm::Format::Xrgb8888), &constraints),
            Err(Mismatch::Layout)
        );
        assert_eq!(
            check_shm(len, data(64, 32, 256, 4, wl_shm::Format::Xrgb8888), &constraints),
            Err(Mismatch::Layout)
        );
    }

    #[test]
    fn only_a_destroyed_buffer_is_a_runtime_error() {
        assert_eq!(Mismatch::Destroyed.reason(), FailureReason::Unknown);
        for mismatch in [Mismatch::Unsupported, Mismatch::Layout, Mismatch::NoDmabuf, Mismatch::YInverted] {
            assert_eq!(mismatch.reason(), FailureReason::BufferConstraints, "{mismatch}");
        }
    }
}
