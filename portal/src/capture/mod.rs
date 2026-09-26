//! The capture engine: ext-image-copy-capture sessions on the media thread.
//!
//! A capture is one `ext_image_copy_capture_session_v1` on one source, an output, a window or
//! the workspace (every output as laid out), and the buffers it captures into. It runs through
//! these states:
//!
//! ```text
//! awaiting constraints ──done──▶ idle ──capture──▶ in flight ──ready──▶ idle (frame to the owner)
//!   (3 s, then Timeout)          ▲ │                   │
//!                                │ └ paced to max_fps  ├─failed(unknown)───────────▶ retry in 100 ms
//!                                │                     ├─failed(buffer_constraints)─▶ new buffers
//!                                └──── new constraints ┘                              (see below)
//! session stopped, failed(stopped), constraints that cannot be used ──▶ ended (Ended to the owner)
//! ```
//!
//! The compositor sends the buffer constraints first ([`constraints`]); the capture asks for a
//! frame whenever it has a buffer that fits them, none is in flight and the [`Pacer`] allows it.
//! Skarn holds a capture until its source changes (except the session's first), so an idle
//! source produces no frames and costs nothing, and a changing one produces them at the pace.
//! An owner that needs a frame of an idle source again [restarts](CaptureEngine::restart) the
//! capture: a new session, whose first frame comes at once.
//! Every buffer carries its own damage ([`buffers`]): all of it on its first use, then what
//! changed since it was last written, which is what the frame request names.
//!
//! Failures: `stopped` ends the capture. `unknown` is retried after [`RETRY_DELAY`], up to
//! [`MAX_FAILURES`] in a row. `buffer_constraints` means the buffer no longer fits: when new
//! constraints came first (Skarn sends them before it fails the frame), the capture goes on in
//! buffers that fit them; otherwise it waits [`NEW_CONSTRAINTS_TIMEOUT`] for new ones, then
//! tries once more in fresh buffers, and ends if they are refused as well.
//!
//! Buffers come from one of two places ([`Allocation`]). The engine allocates its own shm
//! buffers for each set of constraints for the debug tools; a PipeWire stream allocates its
//! buffers itself when it negotiated them, memfds or dma-bufs ([`dmabuf`]), and adds them to the
//! capture ([`cast`]). A dma-buf waits until Skarn imported it; a failed import is its owner's
//! news. Either way the owner of the capture holds a frame's buffer from the
//! [`CaptureEvent::Frame`] until it releases it.
//!
//! The pointer's image in the Metadata cursor mode is a capture too ([`cursor`]): the one
//! capture session a cursor session hands out, captured into own shm buffers like the debug
//! tools' but never restarted (a cursor session hands out no second session), and only while
//! the image is no larger than [`cursor::MAX_IMAGE_SIZE`] a side: the engine allocates what
//! the constraints say, and a larger image waits, uncaptured, for constraints that fit. So is a
//! screenshot ([`still`]): one frame into an own shm buffer, then the capture goes.
//!
//! The engine runs on the media thread's time: its owner calls [`CaptureEngine::tick`] after
//! every dispatch, sleeps no longer than [`CaptureEngine::next_wakeup`], and takes what happened
//! with [`CaptureEngine::take_events`]; on the media thread's loop that is the casts' service,
//! which hands each event to the cast that owns the capture. An ended capture keeps its buffers
//! until its owner [stops](CaptureEngine::stop) it, so that a stream still using their memory
//! lets go first.

pub mod buffers;
pub mod cast;
pub mod constraints;
pub mod cursor;
pub mod dmabuf;
pub mod frame;
pub mod pacing;
pub mod shm;
pub mod still;

use std::collections::{BTreeMap, VecDeque};
use std::fmt;
use std::time::{Duration, Instant};

use wayland_client::protocol::wl_buffer::WlBuffer;
use wayland_client::protocol::wl_output::Transform;
use wayland_client::protocol::wl_shm::{Format, WlShm};
use wayland_client::{Connection, Dispatch, QueueHandle};
use wayland_protocols::ext::image_capture_source::v1::client::ext_image_capture_source_v1::ExtImageCaptureSourceV1;
use wayland_protocols::ext::image_copy_capture::v1::client::ext_image_copy_capture_cursor_session_v1::ExtImageCopyCaptureCursorSessionV1;
use wayland_protocols::ext::image_copy_capture::v1::client::ext_image_copy_capture_frame_v1;
use wayland_protocols::ext::image_copy_capture::v1::client::ext_image_copy_capture_manager_v1::{
    ExtImageCopyCaptureManagerV1, Options,
};
use wayland_protocols::ext::image_copy_capture::v1::client::ext_image_copy_capture_session_v1::{
    self, ExtImageCopyCaptureSessionV1,
};
use wayland_protocols::wp::linux_dmabuf::zv1::client::zwp_linux_dmabuf_v1::ZwpLinuxDmabufV1;

use crate::media::MediaState;
use crate::media::api::{CastError, SourceRef};
use buffers::{BufferSlot, Memory, Rect, SlotKey, Slots};
use constraints::{Constraints, ConstraintsBuilder};
use dmabuf::{DmabufBuffer, ImportData};
use frame::{Failure, Frame, FrameData, InFlight, Outcome};
use pacing::Pacer;
use shm::ShmBuffer;

/// One capture, numbered by the engine.
pub type CaptureId = u64;

/// How long the compositor has to send a new session's first constraints.
pub const CONSTRAINTS_TIMEOUT: Duration = Duration::from_secs(3);

/// How long a capture waits for new constraints after the compositor refused a buffer that fits
/// the current ones.
pub const NEW_CONSTRAINTS_TIMEOUT: Duration = Duration::from_secs(1);

/// How long a capture waits before it tries again after a frame failed in the compositor.
pub const RETRY_DELAY: Duration = Duration::from_millis(100);

/// Frames failing in the compositor in a row that end a capture.
pub const MAX_FAILURES: u32 = 5;

/// Where the buffers of a capture come from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Allocation {
    /// The engine allocates `count` shm buffers that fit each new set of constraints, and drops
    /// those that no longer fit when they come back.
    Own { count: usize },
    /// The owner adds and removes the buffers ([`CaptureEngine::add_buffer`]), as a PipeWire
    /// stream does once it negotiated them. After new constraints
    /// ([`CaptureEvent::Constraints`]) it must bring buffers that fit them; the others are not
    /// captured into.
    External,
}

/// How to capture.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CaptureOptions {
    /// Draw the pointer into the frames (ScreenCast's Embedded cursor mode).
    pub paint_cursors: bool,
    /// The most frames a second to ask for.
    pub max_fps: u32,
    pub buffers: Allocation,
}

/// What a capture tells its owner.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CaptureEvent {
    /// The compositor sent new constraints (the first ones, or a change). With
    /// [`Allocation::Own`] the capture has fitting buffers already.
    Constraints(Constraints),
    /// A frame is ready. Its buffer is the owner's until it releases it.
    Frame(Frame),
    /// Skarn refused to import the dma-buf of this buffer ([`CaptureEngine::add_dmabuf`]),
    /// which is never captured into.
    ImportFailed(SlotKey),
    /// The capture ended; the owner stops it once nothing uses its buffers any more.
    Ended(CaptureEnd),
}

/// Why a capture ended.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CaptureEnd {
    /// The compositor stopped the session: the output went away, the window closed, or the
    /// client may no longer capture.
    Stopped,
    /// Frames kept failing, the constraints could not be used, or buffers could not be made.
    Failed(String),
    /// The compositor sent no constraints in time.
    Timeout,
}

impl fmt::Display for CaptureEnd {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            CaptureEnd::Stopped => f.write_str("Skarn stopped the capture: its source went away"),
            CaptureEnd::Failed(reason) => f.write_str(reason),
            CaptureEnd::Timeout => write!(f, "Skarn sent no buffer constraints within {CONSTRAINTS_TIMEOUT:?}"),
        }
    }
}

/// What a capture waits for before it asks for the next frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Wait {
    /// The session's first constraints, until the deadline.
    Constraints(Instant),
    /// New constraints after the compositor refused a buffer that fits the current ones, until
    /// the deadline.
    NewConstraints(Instant),
    /// The time to try again after a frame failed in the compositor.
    Retry(Instant),
}

impl Wait {
    fn deadline(self) -> Instant {
        match self {
            Wait::Constraints(at) | Wait::NewConstraints(at) | Wait::Retry(at) => at,
        }
    }
}

/// One capture.
#[derive(Debug)]
pub struct Capture {
    id: CaptureId,
    /// The source and its session, or the session alone for the pointer's image (its source is
    /// the cursor session's); `None` once the capture ended.
    objects: Option<(Option<ExtImageCaptureSourceV1>, ExtImageCopyCaptureSessionV1)>,
    /// What made the session, to make another when it restarts; `None` for the pointer's image,
    /// which cannot restart.
    manager: Option<ExtImageCopyCaptureManagerV1>,
    /// The session's options: whether it paints the pointer.
    options: Options,
    /// For the engine's own buffers.
    shm: Option<WlShm>,
    allocation: Allocation,
    /// The largest side of the own buffers it makes; constraints beyond it get none, and the
    /// capture waits for others ([`CaptureEngine::set_max_size`]).
    max_size: Option<u32>,
    /// The shm layouts to allocate own buffers in, the preferred first.
    formats: &'static [Format],
    /// The batch being received.
    pending: ConstraintsBuilder,
    /// The last complete batch.
    constraints: Option<Constraints>,
    slots: Slots,
    /// The buffers that may be captured into, oldest first; the others are in flight or held
    /// by the owner.
    free: VecDeque<SlotKey>,
    in_flight: Option<InFlight>,
    pacer: Pacer,
    wait: Option<Wait>,
    /// Frames that failed in the compositor in a row.
    failures: u32,
    /// A refused buffer was followed by a last try without new constraints.
    retried: bool,
    /// Frames asked for, which numbers them.
    requested: u64,
    /// Frames delivered.
    delivered: u64,
}

impl Capture {
    /// Capture `id` in `session`, made on `source` through `manager` unless it is the pointer's
    /// image, waiting for its first constraints from `now` on.
    #[allow(clippy::too_many_arguments)]
    fn new(
        id: CaptureId,
        (source, session): (Option<ExtImageCaptureSourceV1>, ExtImageCopyCaptureSessionV1),
        manager: Option<ExtImageCopyCaptureManagerV1>,
        flags: Options,
        shm: Option<WlShm>,
        formats: &'static [Format],
        options: CaptureOptions,
        now: Instant,
    ) -> Self {
        Capture {
            id,
            objects: Some((source, session)),
            manager,
            options: flags,
            shm,
            allocation: options.buffers,
            max_size: None,
            formats,
            pending: ConstraintsBuilder::default(),
            constraints: None,
            slots: Slots::default(),
            free: VecDeque::new(),
            in_flight: None,
            pacer: Pacer::new(options.max_fps),
            wait: Some(Wait::Constraints(now + CONSTRAINTS_TIMEOUT)),
            failures: 0,
            retried: false,
            requested: 0,
            delivered: 0,
        }
    }

    /// The source it captures, while it does; `None` for the pointer's image.
    pub fn source(&self) -> Option<&ExtImageCaptureSourceV1> {
        self.objects.as_ref().and_then(|(source, _)| source.as_ref())
    }

    /// The last complete constraints.
    pub fn constraints(&self) -> Option<&Constraints> {
        self.constraints.as_ref()
    }

    /// The buffer `key`.
    pub fn slot(&self, key: SlotKey) -> Option<&BufferSlot> {
        self.slots.get(key)
    }

    /// Every buffer.
    pub fn slots(&self) -> &Slots {
        &self.slots
    }

    /// How many frames were delivered.
    pub fn delivered(&self) -> u64 {
        self.delivered
    }

    /// Whether the capture ended; it no longer captures.
    pub fn is_ended(&self) -> bool {
        self.objects.is_none()
    }

    /// An event of the session.
    fn session_event(
        &mut self,
        event: ext_image_copy_capture_session_v1::Event,
        cx: &mut Cx,
    ) -> Result<(), CaptureEnd> {
        use ext_image_copy_capture_session_v1::Event;
        match event {
            Event::BufferSize { width, height } => self.pending.buffer_size(width, height),
            Event::ShmFormat { format } => self.pending.shm_format(format),
            Event::DmabufDevice { device } => self.pending.dmabuf_device(&device),
            Event::DmabufFormat { format, modifiers } => self.pending.dmabuf_format(format, &modifiers),
            Event::Done => return self.constraints_done(cx),
            Event::Stopped => return Err(CaptureEnd::Stopped),
            _ => {}
        }
        Ok(())
    }

    /// A batch of constraints is complete.
    fn constraints_done(&mut self, cx: &mut Cx) -> Result<(), CaptureEnd> {
        let constraints = self
            .pending
            .done()
            .map_err(|problem| CaptureEnd::Failed(format!("Skarn sent unusable constraints: {problem}")))?;
        // What a capture waits for after a refused buffer; a later refusal is judged afresh.
        if matches!(self.wait, Some(Wait::Constraints(_) | Wait::NewConstraints(_))) {
            self.wait = None;
        }
        self.retried = false;
        if self.constraints.as_ref() != Some(&constraints) {
            tracing::debug!(capture = self.id, "buffer constraints: {constraints}");
            self.constraints = Some(constraints.clone());
            if let Allocation::Own { count } = self.allocation {
                self.allocate(count, false, cx)?;
            }
            cx.events.push_back((self.id, CaptureEvent::Constraints(constraints)));
        }
        self.try_capture(cx);
        Ok(())
    }

    /// Makes own buffers up to `count` that fit the constraints, after dropping the free ones
    /// that do not, or all free ones when `fresh`. Buffers in flight or held by the owner are
    /// dropped when they come back if they do not fit.
    fn allocate(&mut self, count: usize, fresh: bool, cx: &mut Cx) -> Result<(), CaptureEnd> {
        let Some(constraints) = &self.constraints else {
            return Ok(());
        };
        let Some(format) = constraints.shm_format(self.formats) else {
            let offered: Vec<String> = constraints
                .shm_formats
                .iter()
                .map(|code| shm::shm_name(*code))
                .collect();
            return Err(CaptureEnd::Failed(format!(
                "Skarn offers no shm format the portal captures into (offered: {})",
                offered.join(" ")
            )));
        };
        let Some(shm) = &self.shm else {
            return Err(CaptureEnd::Failed("Skarn offers no wl_shm".into()));
        };
        let slots = &mut self.slots;
        let (width, height) = constraints.size;
        if let Some(max) = self.max_size.filter(|max| width > *max || height > *max) {
            // Nothing is captured until the constraints come within the limit again.
            tracing::warn!(
                capture = self.id,
                "{width}x{height} is larger than the {max}x{max} this capture takes: waiting for smaller constraints"
            );
            self.free.retain(|key| {
                slots.remove(*key);
                false
            });
            return Ok(());
        }
        self.free.retain(|key| {
            let keep = !fresh && slots.get(*key).is_some_and(|slot| slot.fits(constraints));
            if !keep {
                slots.remove(*key);
            }
            keep
        });
        let fitting = slots.iter().filter(|(_, slot)| slot.fits(constraints)).count();
        for _ in fitting..count {
            let buffer = ShmBuffer::new(width, height, format)
                .map_err(|err| CaptureEnd::Failed(format!("cannot make a {width}x{height} shm buffer: {err}")))?;
            let wl_buffer = buffer.create_wl_buffer(shm, cx.qh);
            let key = slots.insert(BufferSlot::shm(buffer, wl_buffer));
            self.free.push_back(key);
        }
        Ok(())
    }

    /// Whether a free buffer can be captured into.
    fn usable(&self, key: SlotKey) -> bool {
        let Some(constraints) = &self.constraints else {
            return false;
        };
        self.slots
            .get(key)
            .is_some_and(|slot| slot.wl_buffer().is_some() && slot.fits(constraints))
    }

    /// Asks for the next frame if nothing stands in the way: no frame in flight, nothing waited
    /// for, the pace allows it and a buffer is free.
    fn try_capture(&mut self, cx: &mut Cx) {
        if self.in_flight.is_some() || self.wait.is_some() || self.pacer.wait_until(cx.now).is_some() {
            return;
        }
        let Some((_, session)) = &self.objects else {
            return;
        };
        let Some(index) = self.free.iter().position(|key| self.usable(*key)) else {
            return;
        };
        let key = self.free.remove(index).expect("found above");
        let slot = self.slots.get(key).expect("usable buffers exist");
        let buffer = slot.wl_buffer().expect("usable buffers have a wl_buffer");
        self.requested += 1;
        let data = FrameData {
            capture: self.id,
            serial: self.requested,
        };
        let damage = slot.damage().rects(slot.size());
        self.in_flight = Some(InFlight::request(session, cx.qh, data, key, buffer, &damage, cx.now));
    }

    /// An event of the frame numbered `serial`.
    fn frame_event(
        &mut self,
        serial: u64,
        event: ext_image_copy_capture_frame_v1::Event,
        cx: &mut Cx,
    ) -> Result<(), CaptureEnd> {
        // A frame given up on may still have been answered.
        let Some(in_flight) = self.in_flight.as_mut().filter(|frame| frame.serial == serial) else {
            return Ok(());
        };
        match in_flight.events.record(event) {
            None => Ok(()),
            Some(Outcome::Ready) => {
                self.ready(cx);
                Ok(())
            }
            Some(Outcome::Failed(failure)) => self.failed(failure, cx),
        }
    }

    /// The frame in flight is ready: its buffer goes to the owner, and every other buffer now
    /// lacks what changed.
    fn ready(&mut self, cx: &mut Cx) {
        let InFlight {
            frame,
            slot,
            requested_at,
            events,
            ..
        } = self.in_flight.take().expect("a frame is in flight");
        frame.destroy();
        let size = self.slots.get(slot).map_or((0, 0), BufferSlot::size);
        let damage: Vec<Rect> = events.damage.iter().filter_map(|rect| rect.clip(size)).collect();
        self.slots.delivered(slot, &damage);
        self.pacer.delivered(requested_at);
        self.failures = 0;
        self.retried = false;
        let seq = self.delivered;
        self.delivered += 1;
        let (timestamp, presented) = match events.presented {
            Some(presented) => (presented, true),
            None => (frame::monotonic_now(), false),
        };
        let frame = Frame {
            slot,
            seq,
            size,
            damage,
            timestamp,
            presented,
            transform: events.transform.unwrap_or(Transform::Normal),
            requested_at,
            ready_at: cx.now,
        };
        cx.events.push_back((self.id, CaptureEvent::Frame(frame)));
        self.try_capture(cx);
    }

    /// The frame in flight failed.
    fn failed(&mut self, failure: Failure, cx: &mut Cx) -> Result<(), CaptureEnd> {
        let in_flight = self.in_flight.take().expect("a frame is in flight");
        in_flight.frame.destroy();
        let slot = in_flight.slot;
        match failure {
            Failure::Stopped => Err(CaptureEnd::Stopped),
            Failure::Unknown => {
                self.failures += 1;
                self.give_back(slot, true);
                if self.failures >= MAX_FAILURES {
                    return Err(CaptureEnd::Failed(format!(
                        "{MAX_FAILURES} frames in a row failed in Skarn (its log says why)"
                    )));
                }
                tracing::debug!(
                    capture = self.id,
                    "a frame failed in Skarn; trying again in {RETRY_DELAY:?}"
                );
                self.wait = Some(Wait::Retry(cx.now + RETRY_DELAY));
                Ok(())
            }
            Failure::BufferConstraints => {
                let fits = self.usable(slot);
                self.give_back(slot, true);
                if !fits {
                    // New constraints came first, and with them buffers that fit (or the owner
                    // brings them).
                    self.try_capture(cx);
                    return Ok(());
                }
                if self.retried {
                    return Err(CaptureEnd::Failed(
                        "Skarn refused buffers that match its constraints, fresh ones as well".into(),
                    ));
                }
                tracing::debug!(
                    capture = self.id,
                    "Skarn refused a buffer that matches its constraints; waiting for new constraints"
                );
                self.wait = Some(Wait::NewConstraints(cx.now + NEW_CONSTRAINTS_TIMEOUT));
                Ok(())
            }
        }
    }

    /// Makes buffer `key` free again, first in line when `first` (a frame failed in it, and
    /// its damage is unchanged). An own buffer that no longer fits is dropped instead.
    fn give_back(&mut self, key: SlotKey, first: bool) {
        let Some(slot) = self.slots.get(key) else {
            return;
        };
        let fits = self
            .constraints
            .as_ref()
            .is_some_and(|constraints| slot.fits(constraints));
        if !fits && matches!(self.allocation, Allocation::Own { .. }) {
            self.slots.remove(key);
        } else if !self.free.contains(&key) {
            if first {
                self.free.push_front(key);
            } else {
                self.free.push_back(key);
            }
        }
    }

    /// Whatever is due at `cx.now`, then the next frame if it may go.
    fn tick(&mut self, cx: &mut Cx) -> Result<(), CaptureEnd> {
        match self.wait {
            Some(Wait::Constraints(deadline)) if cx.now >= deadline => return Err(CaptureEnd::Timeout),
            Some(Wait::NewConstraints(deadline)) if cx.now >= deadline => {
                // None came: one more try, in fresh buffers where they are the engine's.
                self.wait = None;
                self.retried = true;
                if let Allocation::Own { count } = self.allocation {
                    self.allocate(count, true, cx)?;
                }
            }
            Some(Wait::Retry(at)) if cx.now >= at => self.wait = None,
            _ => {}
        }
        self.try_capture(cx);
        Ok(())
    }

    /// When the capture next has something to do on its own.
    fn next_wakeup(&self) -> Option<Instant> {
        if self.is_ended() {
            return None;
        }
        match self.wait {
            Some(wait) => Some(wait.deadline()),
            // Paced: the next request waits for the pace, but only if it could go otherwise.
            None if self.in_flight.is_none() && self.free.iter().any(|key| self.usable(*key)) => {
                self.pacer.next_allowed()
            }
            None => None,
        }
    }

    /// Replaces the session with a new one on the same source with the same options, keeping
    /// the buffers, and waits for its constraints. A frame in flight is given up on: its buffer
    /// is free again, first in line, lacking what it lacked.
    fn restart(&mut self, cx: &mut Cx) {
        let Some(manager) = self.manager.clone() else {
            tracing::debug!(capture = self.id, "the pointer's image cannot restart");
            return;
        };
        let Some((Some(source), session)) = self.objects.take() else {
            return;
        };
        if let Some(in_flight) = self.in_flight.take() {
            in_flight.frame.destroy();
            self.give_back(in_flight.slot, true);
        }
        session.destroy();
        let session = manager.create_session(&source, self.options, cx.qh, self.id);
        self.objects = Some((Some(source), session));
        // Equal constraints are no news to the owner: the buffers it brought still fit.
        self.pending = ConstraintsBuilder::default();
        self.wait = Some(Wait::Constraints(cx.now + CONSTRAINTS_TIMEOUT));
        self.failures = 0;
        self.retried = false;
        tracing::debug!(capture = self.id, "capture session restarted");
    }

    /// Ends the capture for `reason`: its objects go, its buffers stay until it is stopped.
    fn end(&mut self, reason: CaptureEnd, cx: &mut Cx) {
        match &reason {
            CaptureEnd::Stopped => tracing::info!(capture = self.id, "{reason}"),
            _ => tracing::warn!(capture = self.id, "the capture ended: {reason}"),
        }
        self.teardown();
        self.wait = None;
        cx.events.push_back((self.id, CaptureEvent::Ended(reason)));
    }

    /// Destroys the frame in flight, the session and the source.
    fn teardown(&mut self) {
        if let Some(in_flight) = self.in_flight.take() {
            in_flight.frame.destroy();
        }
        if let Some((source, session)) = self.objects.take() {
            session.destroy();
            if let Some(source) = source {
                source.destroy();
            }
        }
    }
}

impl Drop for Capture {
    /// The protocol objects go before the buffers (dropped with the fields after this).
    fn drop(&mut self) {
        self.teardown();
    }
}

/// What a capture needs from the engine while it acts.
struct Cx<'a> {
    qh: &'a QueueHandle<MediaState>,
    events: &'a mut VecDeque<(CaptureId, CaptureEvent)>,
    now: Instant,
}

/// Every capture of the media thread.
#[derive(Debug)]
pub struct CaptureEngine {
    qh: QueueHandle<MediaState>,
    captures: BTreeMap<CaptureId, Capture>,
    last_id: CaptureId,
    /// What happened, for the owners.
    events: VecDeque<(CaptureId, CaptureEvent)>,
}

impl CaptureEngine {
    /// An engine whose objects are made on `qh`.
    pub(crate) fn new(qh: QueueHandle<MediaState>) -> Self {
        CaptureEngine {
            qh,
            captures: BTreeMap::new(),
            last_id: 0,
            events: VecDeque::new(),
        }
    }

    /// The queue the engine's objects are made on.
    pub fn queue_handle(&self) -> &QueueHandle<MediaState> {
        &self.qh
    }

    /// Starts capturing `source` through `manager`, with own buffers made through `shm` in the
    /// first of `formats` the compositor accepts. The capture then waits for its constraints.
    pub fn start(
        &mut self,
        source: ExtImageCaptureSourceV1,
        manager: &ExtImageCopyCaptureManagerV1,
        shm: Option<WlShm>,
        formats: &'static [Format],
        options: CaptureOptions,
        now: Instant,
    ) -> CaptureId {
        self.last_id += 1;
        let id = self.last_id;
        let flags = if options.paint_cursors {
            Options::PaintCursors
        } else {
            Options::empty()
        };
        let session = manager.create_session(&source, flags, &self.qh, id);
        tracing::debug!(
            capture = id,
            paint_cursors = options.paint_cursors,
            max_fps = options.max_fps,
            "capture session created"
        );
        let objects = (Some(source), session);
        let capture = Capture::new(id, objects, Some(manager.clone()), flags, shm, formats, options, now);
        self.captures.insert(id, capture);
        id
    }

    /// Starts capturing the pointer's image through the capture session `cursor` hands out, with
    /// own buffers made through `shm` in the first of `formats` Skarn accepts (`paint_cursors`
    /// means nothing here). The capture then waits for its constraints; a cursor session hands
    /// out only one session, so it never restarts.
    pub fn start_cursor(
        &mut self,
        cursor: &ExtImageCopyCaptureCursorSessionV1,
        shm: Option<WlShm>,
        formats: &'static [Format],
        options: CaptureOptions,
        now: Instant,
    ) -> CaptureId {
        self.last_id += 1;
        let id = self.last_id;
        let session = cursor.get_capture_session(&self.qh, id);
        tracing::debug!(
            capture = id,
            max_fps = options.max_fps,
            "capture session of the pointer created"
        );
        let mut capture = Capture::new(id, (None, session), None, Options::empty(), shm, formats, options, now);
        capture.max_size = Some(cursor::MAX_IMAGE_SIZE);
        self.captures.insert(id, capture);
        id
    }

    /// Makes capture `id` take no constraints larger than `max` pixels a side into its own
    /// buffers: beyond it, it makes none and captures nothing until smaller constraints come.
    /// The capture of the pointer's image has [`cursor::MAX_IMAGE_SIZE`] from the start.
    pub fn set_max_size(&mut self, id: CaptureId, max: u32) {
        if let Some(capture) = self.captures.get_mut(&id) {
            capture.max_size = Some(max);
        }
    }

    /// Starts capture `id` afresh, with a new session on the same source and the same options,
    /// keeping its buffers; it goes on once the new session sent its constraints. Skarn draws a
    /// session's first frame at once and whole, and later ones only once the source changed:
    /// this gets a frame of an idle source into buffers that replaced those it had, whose
    /// frame waiting for a change went with them.
    pub fn restart(&mut self, id: CaptureId, now: Instant) {
        self.act(id, now, |capture, cx| {
            capture.restart(cx);
            Ok(())
        });
    }

    /// Stops capture `id` for good and drops it with its buffers, without an event; what it
    /// had not reported yet is dropped too. Returns whether it existed.
    pub fn stop(&mut self, id: CaptureId) -> bool {
        self.events.retain(|(event_id, _)| *event_id != id);
        self.captures.remove(&id).is_some()
    }

    /// Capture `id`, ended or not, until it is stopped.
    pub fn capture(&self, id: CaptureId) -> Option<&Capture> {
        self.captures.get(&id)
    }

    /// Hands back the buffer of a frame of capture `id`, or one the owner took otherwise: it
    /// may be captured into again.
    pub fn release(&mut self, id: CaptureId, key: SlotKey, now: Instant) {
        self.act(id, now, |capture, cx| {
            if capture.in_flight.as_ref().is_some_and(|frame| frame.slot == key) {
                tracing::warn!(
                    capture = capture.id,
                    "{key} was released while a frame is captured into it"
                );
                return Ok(());
            }
            capture.give_back(key, false);
            capture.try_capture(cx);
            Ok(())
        });
    }

    /// Takes a free buffer out of capture `id` without capturing into it, the one freed last: the
    /// owner uses it otherwise for a while (a stream sends the pointer alone in it) and
    /// [releases](CaptureEngine::release) it, lacking what it lacked. `None` while none is free.
    pub fn take_free(&mut self, id: CaptureId) -> Option<SlotKey> {
        let capture = self.captures.get_mut(&id).filter(|capture| !capture.is_ended())?;
        capture.free.pop_back()
    }

    /// Adds a buffer the owner made to capture `id` ([`Allocation::External`]); it is free.
    pub fn add_buffer(&mut self, id: CaptureId, slot: BufferSlot, now: Instant) -> Option<SlotKey> {
        let capture = self.captures.get_mut(&id)?;
        let key = capture.slots.insert(slot);
        capture.free.push_back(key);
        self.act(id, now, |capture, cx| {
            capture.try_capture(cx);
            Ok(())
        });
        Some(key)
    }

    /// Adds a dma-buf the owner allocated to capture `id` ([`Allocation::External`]) and asks
    /// Skarn to import it through `linux_dmabuf`: it is free, but captured into only once Skarn
    /// made its `wl_buffer`. A failed import is reported ([`CaptureEvent::ImportFailed`]).
    pub fn add_dmabuf(
        &mut self,
        id: CaptureId,
        buffer: DmabufBuffer,
        linux_dmabuf: &ZwpLinuxDmabufV1,
        now: Instant,
    ) -> Option<SlotKey> {
        let key = self.add_buffer(id, BufferSlot::dmabuf(buffer), now)?;
        let slot = self.captures.get(&id)?.slots.get(key)?;
        if let Memory::Dmabuf(buffer) = slot.memory() {
            buffer.import(linux_dmabuf, &self.qh, ImportData { capture: id, slot: key });
        }
        Some(key)
    }

    /// Skarn answered the import of a dma-buf ([`CaptureEngine::add_dmabuf`]): with its
    /// `wl_buffer`, which may be captured into from now on, or with `None`, which is news for
    /// the owner. A buffer taken out meanwhile has its `wl_buffer` destroyed at once.
    pub(crate) fn imported(&mut self, data: ImportData, wl_buffer: Option<WlBuffer>, now: Instant) {
        let ImportData { capture: id, slot: key } = data;
        let slot = self
            .captures
            .get_mut(&id)
            .filter(|capture| !capture.is_ended())
            .and_then(|capture| capture.slots.get_mut(key));
        match (slot, wl_buffer) {
            (Some(slot), Some(wl_buffer)) => {
                slot.set_wl_buffer(wl_buffer);
                self.act(id, now, |capture, cx| {
                    capture.try_capture(cx);
                    Ok(())
                });
            }
            (None, Some(wl_buffer)) => wl_buffer.destroy(),
            (Some(_), None) => {
                tracing::debug!(capture = id, "Skarn refused to import {key}");
                self.events.push_back((id, CaptureEvent::ImportFailed(key)));
            }
            (None, None) => {}
        }
    }

    /// Takes buffer `key` out of capture `id`, giving up on a frame captured into it.
    pub fn remove_buffer(&mut self, id: CaptureId, key: SlotKey, now: Instant) -> Option<BufferSlot> {
        let capture = self.captures.get_mut(&id)?;
        if capture.in_flight.as_ref().is_some_and(|frame| frame.slot == key) {
            // Skarn reports what the frame would have changed with the next one.
            let in_flight = capture.in_flight.take().expect("checked above");
            in_flight.frame.destroy();
        }
        capture.free.retain(|free| *free != key);
        let slot = capture.slots.remove(key);
        self.act(id, now, |capture, cx| {
            capture.try_capture(cx);
            Ok(())
        });
        slot
    }

    /// Changes the pace of capture `id`, e.g. to what a consumer negotiated.
    pub fn set_max_fps(&mut self, id: CaptureId, max_fps: u32) {
        if let Some(capture) = self.captures.get_mut(&id) {
            capture.pacer.set_max_fps(max_fps);
        }
    }

    /// Does what is due at `now`: deadlines that passed, frames the pace held back.
    pub fn tick(&mut self, now: Instant) {
        let ids: Vec<CaptureId> = self.captures.keys().copied().collect();
        for id in ids {
            self.act(id, now, Capture::tick);
        }
    }

    /// When [`tick`](CaptureEngine::tick) next has something to do, if ever without an event.
    pub fn next_wakeup(&self) -> Option<Instant> {
        self.captures.values().filter_map(Capture::next_wakeup).min()
    }

    /// What happened since the last call, in order.
    pub fn take_events(&mut self) -> Vec<(CaptureId, CaptureEvent)> {
        self.events.drain(..).collect()
    }

    /// What happened to the captures `mine` says are the caller's since the last call, in order;
    /// the events of the others stay for their owners (the casts' and the screenshots' captures
    /// share the engine).
    pub fn take_events_of(&mut self, mine: impl Fn(CaptureId) -> bool) -> Vec<(CaptureId, CaptureEvent)> {
        let (taken, kept): (Vec<_>, Vec<_>) = self.events.drain(..).partition(|(id, _)| mine(*id));
        self.events = kept.into();
        taken
    }

    /// An event of the session of capture `id`.
    fn session_event(&mut self, id: CaptureId, event: ext_image_copy_capture_session_v1::Event, now: Instant) {
        self.act(id, now, |capture, cx| capture.session_event(event, cx));
    }

    /// An event of a frame.
    fn frame_event(&mut self, data: FrameData, event: ext_image_copy_capture_frame_v1::Event, now: Instant) {
        self.act(data.capture, now, |capture, cx| {
            capture.frame_event(data.serial, event, cx)
        });
    }

    /// Runs `action` on capture `id` if it still captures, and ends it if that fails.
    fn act(
        &mut self,
        id: CaptureId,
        now: Instant,
        action: impl FnOnce(&mut Capture, &mut Cx) -> Result<(), CaptureEnd>,
    ) {
        let CaptureEngine {
            qh, captures, events, ..
        } = self;
        let Some(capture) = captures.get_mut(&id).filter(|capture| !capture.is_ended()) else {
            return;
        };
        let mut cx = Cx { qh, events, now };
        if let Err(reason) = action(capture, &mut cx) {
            capture.end(reason, &mut cx);
        }
    }
}

impl MediaState {
    /// Starts capturing `source` ([`CaptureEngine::start`]): an output by its name, a window
    /// by its identifier, or the workspace, all outputs as laid out, through Skarn's portal
    /// manager. Own buffers are in an opaque layout for an output and the workspace, whose gaps
    /// Skarn fills black, and in one with alpha for a window. Fails when the source is gone (a
    /// workspace without outputs is nothing) or the compositor does not offer what it takes.
    pub fn start_capture(&mut self, source: &SourceRef, options: CaptureOptions) -> Result<CaptureId, CastError> {
        let wayland = self.wayland();
        let manager = wayland.copy_capture.clone().ok_or(CastError::Unsupported)?;
        let qh = self.capture().queue_handle();
        let (image_source, formats) = match source {
            SourceRef::Output { name } => {
                let sources = wayland.output_sources.as_ref().ok_or(CastError::Unsupported)?;
                let output = self.wl_output(name).ok_or(CastError::SourceGone)?;
                (sources.create_source(output, qh, ()), shm::OPAQUE_FIRST)
            }
            SourceRef::Toplevel { identifier } => {
                let sources = wayland.toplevel_sources.as_ref().ok_or(CastError::Unsupported)?;
                let handle = self.toplevel_handle(identifier).ok_or(CastError::SourceGone)?;
                (sources.create_source(handle, qh, ()), shm::ALPHA_FIRST)
            }
            SourceRef::Workspace => {
                if self.model().outputs().next().is_none() {
                    return Err(CastError::SourceGone);
                }
                let source = self
                    .portal()
                    .create_workspace_source(qh)
                    .ok_or(CastError::Unsupported)?;
                (source, shm::OPAQUE_FIRST)
            }
        };
        let shm = wayland.shm.clone();
        let id = self
            .capture_mut()
            .start(image_source, &manager, shm, formats, options, Instant::now());
        tracing::info!(capture = id, "capturing {source:?}");
        Ok(id)
    }
}

/// The user data is the capture's id.
impl Dispatch<ExtImageCopyCaptureSessionV1, CaptureId> for MediaState {
    fn event(
        state: &mut MediaState,
        _session: &ExtImageCopyCaptureSessionV1,
        event: ext_image_copy_capture_session_v1::Event,
        id: &CaptureId,
        _conn: &Connection,
        _qh: &QueueHandle<MediaState>,
    ) {
        state.capture_mut().session_event(*id, event, Instant::now());
    }
}

// A source has no events: it only names what a session captures.
wayland_client::delegate_noop!(MediaState: ExtImageCaptureSourceV1);
