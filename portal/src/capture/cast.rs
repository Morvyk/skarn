//! Casts: captures published as PipeWire streams, which is what ScreenCast's Start starts.
//!
//! A cast is one capture of one source ([`CaptureEngine`], with the buffers coming from the
//! stream) and the PipeWire stream that publishes it:
//!
//! ```text
//! StartCasts ─▶ capture ──first constraints──▶ stream offering their size ──Paused──▶ node id
//!   (Start answered) ─▶ a consumer chooses a format ─▶ buffers (dma-bufs or memfds)
//!   ─▶ Streaming ─▶ frames
//! ```
//!
//! A stream offers the layouts Skarn renders into as dma-bufs first, with the modifiers a test
//! allocation on Skarn's render node proved (`dmabuf.rs`), then those it accepts in shm as
//! memfds: a consumer that takes dma-bufs gets them, any other memfds. Every PipeWire buffer is
//! one `wl_buffer` of the capture: the stream allocates its memory when PipeWire adds the
//! buffer, and the capture gets it as a buffer of its own the first time the stream dequeues it
//! (a dma-buf once Skarn imported it). The capture only ever writes into buffers the stream
//! holds; a frame goes to the consumer with its metadata (the presentation time, the damage, the
//! transform), and when the consumer gives the buffer back, the capture may write into it again.
//! A frame queued while the consumer was still reading the one before waits in the stream for
//! another graph cycle, which the cast runs every frame interval for as long as the stream says
//! that a buffer waits, and ever more rarely after the first few; none while nothing waits.
//! A buffer the consumer gave back reaches the stream only in exchange for a later one (see
//! `stream.rs`), so a cast that has none left ([`Cast::out_of_buffers`]: every buffer is
//! PipeWire's, or the pointer waits for one) gets none back: a consumer that keeps the last
//! frame, as a GStreamer sink does, got three frames and no more. Such a cast has the stream
//! replace its buffers by one more, a frame interval after the last buffer went and no more
//! often than it renegotiates otherwise.
//! While no consumer runs the stream (none linked yet, or it paused), what comes back and the
//! frames the capture finishes are kept, so the capture soon has nothing to write into and
//! stops. Once a consumer runs the stream again, the newest frame kept goes to it at once: Skarn
//! would not draw another before the source changes. The damage of frames the consumer never got
//! goes with the next one it gets. New buffers (a consumer that came after another one, or chose
//! a format again) get no frame of an idle source either, save the first of a session: the cast
//! then restarts the capture. So it does when a consumer runs the stream again and no frame was
//! kept: that consumer may be a new one, which PipeWire linked to the format and buffers the last
//! one had, without new ones, because it came before the node was paused; it has no frame.
//!
//! In the Metadata cursor mode the frames come without the pointer, and the cast follows it
//! through a cursor session instead (`cursor.rs`): every buffer it queues says where the pointer
//! is, and the first one after a new image of it carries the image. When only the pointer
//! changed, the cast sends it alone, in a buffer the capture has free, queued without a frame
//! ([`Stream::queue_pointer`]); Skarn's capture of an idle source goes on waiting. That buffer
//! goes a frame interval after the one before and two after the last frame: while the source
//! changes, its frames carry the pointer, and a buffer of the pointer alone between two of them
//! would hold the next back.
//!
//! When dma-bufs fail, a cast gives up on them for good and offers memfds only, which makes
//! PipeWire and the consumer replace the buffers: when no buffer can be allocated in the layout
//! and with the modifiers the consumer took, or when Skarn refuses to import one
//! (`SKARN_PORTAL_TEST_FAIL_IMPORT=1` makes every import fail). `SKARN_PORTAL_FORCE_SHM=1` keeps
//! dma-bufs out of every offer.
//!
//! New constraints (a mode or scale change, a resized window, an output plugged in beside the
//! others) make the stream offer the new size, at most every [`Throttle::RENEGOTIATION`]: a
//! window being resized updates four times a second instead of flooding PipeWire. The capture
//! meanwhile writes only into buffers of the new size, which come with the new format. The
//! stream's rate is its source's refresh (the fastest output's for a window or all outputs),
//! capped by `SKARN_PORTAL_MAX_FPS`; the capture is paced to what the consumer chose.
//!
//! Start reports each stream as ScreenCast describes it (D21): a monitor at its logical place
//! and size; all outputs, whose node is called [`ALL_OUTPUTS_DESCRIPTION`], as a monitor at the
//! logical bounding box of every output, whatever the pixel size of its buffers; a window at the
//! logical size the picker saw, without a place. A window restored without the picker has its
//! logical size from Skarn (`query_toplevel`), which Start waits for; without an answer (no
//! portal manager) it is reported at the size of its buffers.
//!
//! Start is answered once every cast of the request has its node, or with an error when one
//! fails or does not get a node within [`NODE_TIMEOUT`] of its stream; the casts of a failed
//! request all go. A started cast ends when its source goes away, its capture keeps failing,
//! its stream fails or the PipeWire daemon goes away: the D-Bus side hears of it
//! ([`MediaEvent::CastEnded`]), and closes the session when it was the last. A cast goes stream
//! first, then capture (03 §5.4 rule 4): PipeWire lets go of the memfds before they close.

use std::collections::{BTreeMap, HashMap};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use tokio::sync::oneshot;
use wayland_client::protocol::wl_output::Transform;
use wayland_client::protocol::wl_shm::{Format, WlShm};
use wayland_protocols::ext::image_copy_capture::v1::client::ext_image_copy_capture_cursor_session_v1;
use wayland_protocols::wp::linux_dmabuf::zv1::client::zwp_linux_dmabuf_v1::ZwpLinuxDmabufV1;

use super::buffers::{BufferSlot, Damage, Memory, SlotKey};
use super::constraints::Constraints;
use super::cursor::{self, Cursor};
use super::dmabuf::{Devices, FAIL_IMPORT_ENV};
use super::frame::{self, Frame};
use super::pacing::{self, MAX_FPS, Throttle};
use super::shm;
use super::{Allocation, CaptureEnd, CaptureEngine, CaptureEvent, CaptureId, CaptureOptions};
use crate::media::MediaState;
use crate::media::api::{
    CastError, CastId, CastRequest, CursorMode, CursorModes, EndReason, EventSender, MediaEvent, PersistedSource,
    SessionKey, SourceRef, SourceTypes, StreamInfo,
};
use crate::media::model::Model;
use crate::media::restore_match;
use crate::pipewire::PipeWire;
use crate::pipewire::formats;
use crate::pipewire::meta::FrameMeta;
use crate::pipewire::params::{DmabufOffer, Offer};
use crate::pipewire::stream::{BufferId, Change, Node, State, Stream};

/// How long a new stream has to get its node in PipeWire's graph before Start gives up.
pub const NODE_TIMEOUT: Duration = Duration::from_secs(3);

/// The variable that caps the frame rate streams offer (`SKARN_PORTAL_MAX_FPS=30`).
pub const MAX_FPS_ENV: &str = "SKARN_PORTAL_MAX_FPS";

/// The node description of the all-outputs stream: the name of its tile in the picker (D22).
pub const ALL_OUTPUTS_DESCRIPTION: &str = "All monitors";

/// The `mapping_id` of the all-outputs stream (D21); it keeps the name it had before S1, which
/// applications may have stored.
pub const ALL_OUTPUTS_MAPPING_ID: &str = "skarn-workspace";

/// How many times one service goes round (streams, capture, events) before it leaves the rest
/// for the next dispatch.
const ROUNDS: usize = 8;

/// How many cycles the stream runs a frame interval apart for a buffer that waits in it, before
/// it waits twice as long before each next one ([`retry_wait`]).
const RETRIES_AT_RATE: u32 = 4;

/// The longest wait between two of those cycles.
const MAX_RETRY_WAIT: Duration = Duration::from_secs(1);

/// Where Start's answer goes.
pub type StartReply = oneshot::Sender<Result<Vec<StreamInfo>, CastError>>;

/// The cap `value` (of [`MAX_FPS_ENV`]) puts on the rate streams offer: a positive number of
/// frames a second, or none (with a warning for anything else but unset or empty).
pub fn parse_max_fps(value: Option<&str>) -> Option<u32> {
    let value = value.map(str::trim).filter(|value| !value.is_empty())?;
    match value.parse() {
        Ok(fps) if fps > 0 => Some(fps),
        _ => {
            tracing::warn!("{MAX_FPS_ENV}={value:?} is not a positive number of frames a second; ignoring it");
            None
        }
    }
}

/// The cap of [`MAX_FPS_ENV`], read once.
fn max_fps_cap() -> Option<u32> {
    static CAP: OnceLock<Option<u32>> = OnceLock::new();
    *CAP.get_or_init(|| parse_max_fps(std::env::var(MAX_FPS_ENV).ok().as_deref()))
}

/// The rate a stream of a source refreshing at `refresh_fps` offers, under `cap`.
pub fn offered_fps(refresh_fps: u32, cap: Option<u32>) -> u32 {
    cap.map_or(refresh_fps, |cap| refresh_fps.min(cap)).clamp(1, MAX_FPS)
}

/// How long after the last cycle the stream runs another for a buffer that waits in it,
/// `retries` cycles after the buffer was queued: the frame `interval` for the first
/// [`RETRIES_AT_RATE`], then twice as long each time, up to [`MAX_RETRY_WAIT`] (or the interval,
/// should that be longer).
///
/// A consumer that is slow for a moment gets the frame a frame interval after it is done, or,
/// once it took longer than a few, as long after as it took, and one that keeps a frame for long
/// costs a cycle a second rather than one every frame interval. A frame of a change to the
/// source runs its own cycle, whatever the wait.
fn retry_wait(interval: Duration, retries: u32) -> Duration {
    let doublings = retries.saturating_add(1).saturating_sub(RETRIES_AT_RATE).min(16);
    interval
        .saturating_mul(1 << doublings)
        .min(MAX_RETRY_WAIT.max(interval))
}

/// Where all outputs lie in the global layout, as its stream reports it: the logical
/// bounding box of `model`'s outputs, as its top-left corner (the smallest x and y of them) and
/// its size. `None` without outputs.
fn all_outputs_bounds(model: &Model) -> Option<((i32, i32), (i32, i32))> {
    let (left, top, right, bottom) = model
        .outputs()
        .map(|output| {
            let (x, y) = output.info.position;
            let (width, height) = output.info.logical_size;
            (x, y, x + width, y + height)
        })
        .reduce(|(left, top, right, bottom), (x, y, x_end, y_end)| {
            (left.min(x), top.min(y), right.max(x_end), bottom.max(y_end))
        })?;
    Some(((left, top), (right - left, bottom - top)))
}

/// Where a PipeWire buffer is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Place {
    /// PipeWire's: new, or queued for the consumer.
    Stream,
    /// Taken back while no consumer runs the stream: kept until one does.
    Parked,
    /// The capture's: free, written into, or holding a frame not routed yet.
    Capture,
}

/// The newest frame that came while no consumer ran the stream, kept in its buffer: what the
/// consumer gets first once one runs it again.
#[derive(Debug)]
struct ParkedFrame {
    buffer: BufferId,
    /// The buffer's width and height.
    size: (u32, u32),
    /// Its metadata, without damage: the frame's own is in what the consumer missed.
    meta: FrameMeta,
}

/// One PipeWire buffer of a cast.
#[derive(Debug)]
struct PwBuffer {
    /// The memory, until the capture has it as a buffer of its own.
    memory: Option<Memory>,
    /// The capture's buffer, once it has it.
    slot: Option<SlotKey>,
    place: Place,
}

/// Why a cast ends: what the D-Bus side hears once it started, the error Start answers with
/// before, and what the log says.
#[derive(Clone, Debug)]
struct Ending {
    reason: EndReason,
    error: CastError,
    message: String,
}

impl Ending {
    fn capture(end: CaptureEnd) -> Self {
        let message = end.to_string();
        let (reason, error) = match end {
            CaptureEnd::Stopped => (EndReason::SourceGone, CastError::SourceGone),
            CaptureEnd::Timeout => (EndReason::CaptureFailed, CastError::Timeout("constraints")),
            CaptureEnd::Failed(reason) => (EndReason::CaptureFailed, CastError::Wayland(reason)),
        };
        Ending { reason, error, message }
    }

    fn stream(message: String) -> Self {
        Ending {
            reason: EndReason::StreamFailed,
            error: CastError::NoPipeWire(message.clone()),
            message,
        }
    }

    fn pipewire_gone() -> Self {
        let message = "the PipeWire daemon went away".to_owned();
        Ending {
            reason: EndReason::PipeWireGone,
            error: CastError::NoPipeWire(message.clone()),
            message,
        }
    }
}

/// One cast.
#[derive(Debug)]
struct Cast {
    id: CastId,
    session: SessionKey,
    request: CastRequest,
    capture: CaptureId,
    /// The shm layouts to offer, the preferred first.
    preference: &'static [Format],
    /// The highest rate to offer.
    max_fps: u32,
    /// The node's description.
    description: String,
    stream: Option<Stream>,
    /// When the stream was made: its node is due within [`NODE_TIMEOUT`].
    created_at: Option<Instant>,
    /// The offer the newest constraints ask for, waiting for the throttle.
    next_offer: Option<Offer>,
    throttle: Throttle,
    buffers: HashMap<BufferId, PwBuffer>,
    /// A consumer runs the stream.
    streaming: bool,
    /// A buffer queued waits in the stream for a cycle that hands it to the consumer: the stream
    /// said so when the cast last looked ([`Stream::waiting`]), or one was queued since.
    undelivered: bool,
    /// When the stream last ran a cycle.
    cycled_at: Option<Instant>,
    /// The cycles it ran again since the last buffer was queued, for that one ([`retry_wait`]).
    retries: u32,
    /// The time between two frames at the rate the consumer chose.
    frame_interval: Duration,
    /// What changed in frames the consumer did not get.
    missed: Damage,
    /// The newest frame kept while no consumer ran the stream.
    parked: Option<ParkedFrame>,
    /// The capture delivered a frame since its session began: Skarn draws the next one only
    /// once the source changed.
    captured: bool,
    /// The pointer beside the frames (the Metadata cursor mode).
    cursor: Option<Cursor>,
    /// When the stream last got a buffer, and a frame, since its buffers came: the pointer goes
    /// alone only after both ([`Cast::pointer_due`]).
    queued_at: Option<Instant>,
    framed_at: Option<Instant>,
    /// The sequence number and transform of the last frame queued, which a buffer of the pointer
    /// alone repeats: it brings no new frame.
    last_frame: (u64, Transform),
    /// No buffer was at hand for the pointer alone: it waits for one to come back.
    pointer_starved: bool,
    /// The cast ran out of buffers: its next offer is for new ones ([`Cast::retry`]).
    renew_buffers: bool,
    /// Start was answered with this cast: its end is news for the D-Bus side.
    started: bool,
    /// Skarn is still to tell the logical size of the window captured (`query_toplevel`), which
    /// Start waits for: a window restored without the picker comes without one.
    sizing: bool,
    /// dma-bufs failed: the stream offers memfds only.
    dmabuf_broken: bool,
}

/// What the casts act on besides themselves.
pub struct CastCx<'a> {
    pub capture: &'a mut CaptureEngine,
    /// `None` without a PipeWire loop.
    pub pipewire: Option<&'a mut PipeWire>,
    pub shm: Option<&'a WlShm>,
    /// What Skarn imports dma-bufs through; `None`: memfds only.
    pub linux_dmabuf: Option<&'a ZwpLinuxDmabufV1>,
    /// Where dma-bufs are allocated.
    pub dmabuf: &'a mut Devices,
    pub model: &'a Model,
    pub events: &'a EventSender,
    pub now: Instant,
}

impl Cast {
    /// The stream's size, once it offers one.
    fn size(&self) -> Option<(u32, u32)> {
        self.stream.as_ref().map(|stream| stream.offer().size)
    }

    /// Gives up on dma-bufs for good, for `reason`: the stream offers memfds only from now on,
    /// which makes PipeWire replace its buffers.
    fn fall_back_to_shm(&mut self, reason: &str) -> Result<(), Ending> {
        if self.dmabuf_broken {
            return Ok(());
        }
        self.dmabuf_broken = true;
        tracing::warn!(cast = self.id, "dma-bufs failed, streaming memfds instead: {reason}");
        if let Some(offer) = &mut self.next_offer {
            offer.dmabuf = None;
        }
        let Some(stream) = &mut self.stream else {
            return Ok(());
        };
        let offer = stream.offer();
        if offer.dmabuf.is_none() {
            return Ok(());
        }
        if offer.shm.is_empty() {
            return Err(Ending::capture(CaptureEnd::Failed(format!(
                "dma-bufs failed ({reason}), and Skarn offers no shm format the portal streams"
            ))));
        }
        stream
            .set_offer(offer.shm_only())
            .map_err(|err| Ending::stream(format!("PipeWire refused the memfd formats: {err}")))
    }

    /// Whether the stream exists without a node yet.
    fn node_missing(&self) -> bool {
        self.stream.as_ref().is_some_and(|stream| stream.node().is_none())
    }

    /// Whether the cast has no buffer left while a consumer runs the stream: every one is
    /// PipeWire's, so that the capture has none to write the next frame into, or the pointer
    /// waits for one to go alone in.
    fn out_of_buffers(&self) -> bool {
        let all_out = !self.buffers.is_empty() && self.buffers.values().all(|buffer| buffer.place == Place::Stream);
        self.streaming && (self.pointer_starved || all_out)
    }

    /// When the cast next does something about the buffers it sent, while a consumer runs the
    /// stream: run another cycle for one that waits in the stream, or, with none waiting and none
    /// left ([`Cast::out_of_buffers`]), ask for new ones. A frame interval after the last cycle
    /// at first, then later and later ([`retry_wait`]).
    fn retry_at(&self) -> Option<Instant> {
        let stuck = self.undelivered || (self.out_of_buffers() && self.next_offer.is_none());
        let cycled_at = self.cycled_at.filter(|_| self.streaming && stuck)?;
        Some(cycled_at + retry_wait(self.frame_interval, self.retries))
    }

    /// Whether that is due at `now`.
    fn retry_due(&self, now: Instant) -> bool {
        self.retry_at().is_some_and(|at| at <= now)
    }

    /// Runs another cycle for a buffer that waits in the stream, once that is due
    /// ([`Cast::retry_at`]): a buffer queued while the consumer was still reading the one before
    /// waits for a cycle that finds it done, and nothing else would run one (see `stream.rs`).
    /// With none waiting and none left, no cycle brings one back: the cast asks for new buffers
    /// instead, one more of them, which goes out with the next renegotiation
    /// ([`Cast::renegotiate`]).
    ///
    /// Called last in a round of [`Casts::service`], after what the round queued: a buffer
    /// queued ran its own cycle, which makes the retry wait again, rather than follow a retry
    /// cycle at once.
    fn retry(&mut self, now: Instant) {
        let Some(stream) = self.stream.as_ref().filter(|_| self.retry_due(now)) else {
            return;
        };
        self.cycled_at = Some(now);
        self.retries = self.retries.saturating_add(1);
        if self.undelivered {
            tracing::trace!(
                cast = self.id,
                retry = self.retries - 1,
                "a queued buffer waits for the consumer: running another cycle"
            );
            stream.retrigger();
        } else {
            tracing::debug!(
                cast = self.id,
                buffers = self.buffers.len(),
                "no buffer left and none coming back: asking for new ones"
            );
            self.renew_buffers = true;
            self.next_offer = Some(stream.offer());
            self.throttle.request(now);
        }
    }

    /// Takes what happened to the stream and the buffers the consumer gave back. Returns
    /// whether anything did.
    fn drain_stream(&mut self, cx: &mut CastCx) -> Result<bool, Ending> {
        let Some(stream) = &self.stream else {
            return Ok(false);
        };
        let changes = stream.take_changes();
        let mut busy = !changes.is_empty();
        for change in changes {
            self.change(change, cx)?;
        }
        let Some(stream) = &self.stream else {
            return Ok(busy);
        };
        // A buffer the consumer still reads is not handed out but put last in line, so a miss
        // does not mean that none is left: one try per buffer finds them all.
        let dequeued: Vec<BufferId> = (0..self.buffers.len()).filter_map(|_| stream.dequeue()).collect();
        busy |= !dequeued.is_empty();
        if !dequeued.is_empty() {
            self.pointer_starved = false;
        }
        // Whether a buffer queued waits for another cycle, as the stream tells. A consumer that
        // keeps the last buffer gives nothing back, but costs no cycle once it was handed over.
        self.undelivered = stream.waiting();
        for buffer in dequeued {
            let Some(entry) = self.buffers.get_mut(&buffer) else {
                tracing::warn!(cast = self.id, "PipeWire handed back a buffer it never added");
                continue;
            };
            entry.place = Place::Parked;
            if self.streaming {
                self.hand_to_capture(buffer, cx)?;
            }
        }
        Ok(busy)
    }

    /// Acts on one change of the stream.
    fn change(&mut self, change: Change, cx: &mut CastCx) -> Result<(), Ending> {
        match change {
            Change::State(State::Streaming) => {
                let resumed = !self.streaming;
                self.streaming = true;
                self.pointer_starved = false;
                // The consumer that runs the stream now may be a new one, which PipeWire linked
                // to the format and buffers the last one had, without a word, when it came
                // before the node was paused: it knows nothing of the pointer, and has no frame.
                if let Some(cursor) = self.cursor.as_mut().filter(|_| resumed) {
                    cursor.pointer.tell_again();
                }
                // The newest frame kept meanwhile goes to the consumer at once, with the damage
                // of everything it missed: Skarn holds the next one until the source changes
                // again.
                let mut sent = false;
                if let Some(parked) = self.parked.take() {
                    let kept = self
                        .buffers
                        .get(&parked.buffer)
                        .is_some_and(|buffer| buffer.place == Place::Parked);
                    // One the stream does not take goes to the capture with the others.
                    if kept {
                        sent = self.queue(parked.buffer, parked.size, parked.meta, cx.now);
                    }
                }
                // None was kept: the source stayed idle, and Skarn would draw no frame before it
                // changes. A new session of the capture draws one at once, and whole, which a
                // new consumer needs and one that only paused takes as the source is now.
                if resumed && !sent && std::mem::take(&mut self.captured) {
                    tracing::debug!(cast = self.id, "the stream runs again: restarting the capture");
                    self.missed = Damage::Full;
                    // The pointer waits for that frame, which tells the consumer everything.
                    self.queued_at = None;
                    self.framed_at = None;
                    cx.capture.restart(self.capture, cx.now);
                }
                // The capture gets the other buffers back.
                let parked: Vec<BufferId> = self
                    .buffers
                    .iter()
                    .filter(|(_, buffer)| buffer.place == Place::Parked)
                    .map(|(id, _)| *id)
                    .collect();
                for buffer in parked {
                    self.hand_to_capture(buffer, cx)?;
                }
            }
            Change::State(State::Paused) => self.streaming = false,
            Change::State(State::Connecting) => {}
            Change::State(State::Unconnected) => {
                return Err(Ending::stream("PipeWire disconnected the stream".into()));
            }
            Change::State(State::Error(message)) => {
                return Err(Ending::stream(format!("the PipeWire stream failed: {message}")));
            }
            Change::Format(negotiated) => {
                // Whatever the consumer had is of the old format, and what was queued or kept
                // goes with the old buffers.
                self.missed = Damage::Full;
                self.undelivered = false;
                self.parked = None;
                // The consumer of the new buffers knows nothing of the pointer: their first frame
                // tells it all.
                self.queued_at = None;
                self.framed_at = None;
                self.pointer_starved = false;
                // No cycle ran for the new buffers yet: none of them is overdue.
                self.cycled_at = None;
                self.retries = 0;
                if let Some(cursor) = &mut self.cursor {
                    cursor.pointer.tell_again();
                }
                if let Some(negotiated) = negotiated {
                    let max_fps = negotiated.max_fps.unwrap_or(self.max_fps).min(self.max_fps);
                    cx.capture.set_max_fps(self.capture, max_fps);
                    // The pointer's image (an animated one changes often) no faster either.
                    if let Some(cursor) = &self.cursor {
                        cx.capture.set_max_fps(cursor.capture(), max_fps);
                    }
                    self.frame_interval = pacing::interval(max_fps);
                    // New buffers come with the format (a consumer came after another, or
                    // chose again), and the frame the capture had asked for in an old one went
                    // with it. Skarn would draw the next only once the source changed: a new
                    // session gets the consumer a frame of an idle source at once, and whole.
                    if std::mem::take(&mut self.captured) {
                        tracing::debug!(cast = self.id, "new buffers: restarting the capture");
                        cx.capture.restart(self.capture, cx.now);
                    }
                }
            }
            Change::BufferAdded(buffer, memory) => {
                self.buffers.insert(
                    buffer,
                    PwBuffer {
                        memory: Some(memory),
                        slot: None,
                        place: Place::Stream,
                    },
                );
            }
            Change::BufferRemoved(buffer) => {
                if self.parked.as_ref().is_some_and(|parked| parked.buffer == buffer) {
                    self.parked = None;
                }
                if let Some(slot) = self.buffers.remove(&buffer).and_then(|buffer| buffer.slot) {
                    cx.capture.remove_buffer(self.capture, slot, cx.now);
                }
            }
            Change::DmabufFailed(reason) => return self.fall_back_to_shm(&reason),
            Change::Failed(reason) => return Err(Ending::stream(reason)),
        }
        Ok(())
    }

    /// Lets the capture write into `buffer`, which the stream holds: named to Skarn the first
    /// time (a dma-buf is imported, and written into once Skarn made its `wl_buffer`), released
    /// after that.
    fn hand_to_capture(&mut self, buffer: BufferId, cx: &mut CastCx) -> Result<(), Ending> {
        let Some(entry) = self.buffers.get_mut(&buffer) else {
            return Ok(());
        };
        match (entry.slot, entry.memory.take()) {
            (Some(slot), _) => cx.capture.release(self.capture, slot, cx.now),
            (None, Some(Memory::Shm(memory))) => {
                let shm = cx
                    .shm
                    .ok_or_else(|| Ending::capture(CaptureEnd::Failed("Skarn offers no wl_shm".into())))?;
                let wl_buffer = memory.create_wl_buffer(shm, cx.capture.queue_handle());
                entry.slot = cx
                    .capture
                    .add_buffer(self.capture, BufferSlot::shm(memory, wl_buffer), cx.now);
            }
            (None, Some(Memory::Dmabuf(dmabuf))) => {
                let linux_dmabuf = match cx.linux_dmabuf {
                    Some(linux_dmabuf) if !cx.dmabuf.fail_import() => linux_dmabuf,
                    refused => {
                        // Kept until PipeWire removes the buffer, which still names its fds.
                        entry.memory = Some(Memory::Dmabuf(dmabuf));
                        let reason = match refused {
                            Some(_) => format!("{FAIL_IMPORT_ENV} fails every import"),
                            None => "Skarn offers no linux-dmabuf to import it through".into(),
                        };
                        return self.fall_back_to_shm(&reason);
                    }
                };
                entry.slot = cx.capture.add_dmabuf(self.capture, dmabuf, linux_dmabuf, cx.now);
            }
            (None, None) => return Ok(()),
        }
        entry.place = Place::Capture;
        Ok(())
    }

    /// The layouts to offer as dma-bufs under `constraints`: those Skarn renders into, in the
    /// cast's order, each with the modifiers that allocate on its device. None when dma-bufs
    /// failed before or are forced off, or when Skarn cannot import them.
    fn dmabuf_offer(&self, constraints: &Constraints, cx: &mut CastCx) -> Option<DmabufOffer> {
        if self.dmabuf_broken || cx.linux_dmabuf.is_none() || constraints.dmabuf_formats.is_empty() {
            return None;
        }
        let device = cx.dmabuf.get(constraints.dmabuf_device?)?;
        let formats: Vec<_> = formats::dmabuf_order(self.preference)
            .into_iter()
            .filter_map(|format| {
                let offered = constraints.dmabuf_modifiers(format.fourcc);
                let modifiers = cx.dmabuf.allocatable(&device, format.fourcc, offered);
                (!modifiers.is_empty()).then_some((format, modifiers))
            })
            .collect();
        (!formats.is_empty()).then_some(DmabufOffer { device, formats })
    }

    /// The capture's constraints (the first or new ones): the stream is made with them, or
    /// offers them once the throttle lets it.
    fn constraints(&mut self, constraints: &Constraints, cx: &mut CastCx) -> Result<(), Ending> {
        let shm = formats::shm_formats(constraints, self.preference);
        let dmabuf = self.dmabuf_offer(constraints, cx);
        if shm.is_empty() && dmabuf.is_none() {
            let offered: Vec<String> = constraints
                .shm_formats
                .iter()
                .map(|code| shm::shm_name(*code))
                .collect();
            return Err(Ending::capture(CaptureEnd::Failed(format!(
                "Skarn offers no shm format the portal streams (offered: {}), and no dma-buf layout it can allocate",
                offered.join(" ")
            ))));
        }
        let offer = Offer {
            dmabuf,
            shm,
            size: constraints.size,
            max_fps: self.max_fps,
        };
        match &self.stream {
            None => {
                let pipewire = cx
                    .pipewire
                    .as_deref_mut()
                    .ok_or_else(|| Ending::stream("the media thread has no PipeWire loop".into()))?;
                let core = pipewire
                    .core()
                    .map_err(|err| Ending::stream(format!("cannot connect to PipeWire: {err}")))?;
                let stream = Stream::new(core, &self.description, offer, self.cursor.is_some())
                    .map_err(|err| Ending::stream(format!("cannot create the PipeWire stream: {err}")))?;
                self.stream = Some(stream);
                self.created_at = Some(cx.now);
                // Counts as a negotiation for the throttle.
                self.throttle.request(cx.now);
                self.throttle.fire(cx.now);
            }
            Some(stream) if stream.offer() != offer => {
                tracing::debug!(
                    cast = self.id,
                    "new constraints ({}x{}): renegotiating",
                    offer.size.0,
                    offer.size.1
                );
                self.next_offer = Some(offer);
                self.throttle.request(cx.now);
            }
            // Back to what the stream offers before the throttle let it change.
            Some(_) => self.next_offer = None,
        }
        Ok(())
    }

    /// A frame is ready: to the consumer when one runs the stream, else kept, the newest to go
    /// first once one does.
    fn frame(&mut self, frame: Frame, cx: &mut CastCx) {
        let Some((&buffer, entry)) = self
            .buffers
            .iter_mut()
            .find(|(_, buffer)| buffer.slot == Some(frame.slot))
        else {
            // PipeWire removed the buffer before the frame came round.
            return;
        };
        self.captured = true;
        let mut meta = FrameMeta {
            pts: frame.timestamp,
            seq: frame.seq,
            damage: frame.damage,
            transform: frame.transform,
        };
        if !self.streaming || self.stream.is_none() {
            entry.place = Place::Parked;
            for rect in std::mem::take(&mut meta.damage) {
                self.missed.add(rect, frame.size);
            }
            self.parked = Some(ParkedFrame {
                buffer,
                size: frame.size,
                meta,
            });
            return;
        }
        if !self.queue(buffer, frame.size, meta, cx.now) {
            // Not the stream's to take: give it back.
            cx.capture.release(self.capture, frame.slot, cx.now);
        }
    }

    /// Hands `buffer`, which holds a whole frame of `size`, to the consumer with `meta`, its
    /// damage grown by everything the consumer missed, and the pointer in the Metadata cursor
    /// mode. Returns false, and counts the damage as missed, when the stream does not take it.
    fn queue(&mut self, buffer: BufferId, size: (u32, u32), mut meta: FrameMeta, now: Instant) -> bool {
        let mut damage = std::mem::replace(&mut self.missed, Damage::none());
        for rect in &meta.damage {
            damage.add(*rect, size);
        }
        meta.damage = damage.rects(size);
        let pointer = self.cursor.as_ref().map(|cursor| cursor.pointer.meta());
        match (&self.stream, self.buffers.get_mut(&buffer)) {
            (Some(stream), Some(entry)) if stream.queue(buffer, &meta, pointer.as_ref()) => entry.place = Place::Stream,
            _ => {
                self.missed = damage;
                return false;
            }
        }
        if let Some(cursor) = &mut self.cursor {
            cursor.pointer.told();
        }
        self.last_frame = (meta.seq, meta.transform);
        self.queued_at = Some(now);
        self.framed_at = Some(now);
        self.undelivered = true;
        self.cycled_at = Some(now);
        self.retries = 0;
        tracing::trace!(cast = self.id, seq = meta.seq, pts = ?meta.pts, "frame queued");
        true
    }

    /// When the pointer is due to go to the consumer alone, if it is to: it changed since the
    /// consumer was last told, the consumer takes the pointer and runs the stream, and a frame
    /// went since the buffers came (that frame told it everything). It goes a frame interval
    /// after the last buffer, and two after the last frame (see the module documentation).
    ///
    /// One queued behind a buffer the consumer still reads waits in the stream, whose cycles the
    /// cast runs while it waits, and the capture's free buffers bound how many can wait. Without
    /// a free one the pointer waits for one to come back, or for new ones
    /// ([`Cast::out_of_buffers`]).
    fn pointer_due(&self) -> Option<Instant> {
        self.cursor.as_ref().filter(|cursor| cursor.pointer.changed())?;
        self.stream.as_ref().filter(|stream| stream.carries_pointer())?;
        if !self.streaming || self.pointer_starved {
            return None;
        }
        let queued = self.queued_at? + self.frame_interval;
        let framed = self.framed_at.map_or(queued, |at| at + 2 * self.frame_interval);
        Some(queued.max(framed))
    }

    /// Sends the pointer alone once it is due ([`Cast::pointer_due`]), in a buffer the capture
    /// has free. Returns whether it went.
    fn send_pointer(&mut self, cx: &mut CastCx) -> bool {
        if self.pointer_due().is_none_or(|at| at > cx.now) {
            return false;
        }
        let (Some(stream), Some(cursor)) = (&self.stream, &mut self.cursor) else {
            return false;
        };
        let Some(slot) = cx.capture.take_free(self.capture) else {
            self.pointer_starved = true;
            return false;
        };
        let meta = FrameMeta {
            pts: frame::monotonic_now(),
            seq: self.last_frame.0,
            damage: Vec::new(),
            transform: self.last_frame.1,
        };
        match self.buffers.iter_mut().find(|(_, entry)| entry.slot == Some(slot)) {
            Some((&id, entry)) if stream.queue_pointer(id, &meta, &cursor.pointer.meta()) => {
                entry.place = Place::Stream
            }
            _ => {
                // Not the stream's to take: the capture's again, and the pointer waits for another.
                cx.capture.release(self.capture, slot, cx.now);
                self.pointer_starved = true;
                return false;
            }
        }
        cursor.pointer.told();
        self.queued_at = Some(cx.now);
        self.undelivered = true;
        self.cycled_at = Some(cx.now);
        self.retries = 0;
        tracing::trace!(cast = self.id, "the pointer went alone");
        true
    }

    /// Whether `capture` is this cast's: the source's, or the pointer's image's.
    fn owns(&self, capture: CaptureId) -> bool {
        self.capture == capture || self.cursor.as_ref().is_some_and(|cursor| cursor.capture() == capture)
    }

    /// An event of the capture of the pointer's image: a new image, copied out of its buffer
    /// before the capture gets the buffer back. Its end costs the cast nothing but new images:
    /// when the source goes, Skarn stops the source's own capture as well.
    fn pointer_image(&mut self, event: CaptureEvent, cx: &mut CastCx) {
        let Some(cursor) = &mut self.cursor else {
            return;
        };
        match event {
            CaptureEvent::Frame(frame) => {
                match cursor::read_image(cx.capture, cursor.capture(), &frame) {
                    Ok(image) => {
                        tracing::trace!(
                            cast = self.id,
                            "a new pointer image of {}x{}",
                            image.size.0,
                            image.size.1
                        );
                        cursor.pointer.set_image(image);
                    }
                    Err(err) => tracing::warn!(cast = self.id, "{err}"),
                }
                cx.capture.release(cursor.capture(), frame.slot, cx.now);
            }
            CaptureEvent::Constraints(constraints) => {
                tracing::debug!(cast = self.id, "the pointer's image: {constraints}");
            }
            // Its buffers are shm buffers of the engine's own.
            CaptureEvent::ImportFailed(_) => {}
            // With its source, whose own capture ends the cast.
            CaptureEvent::Ended(CaptureEnd::Stopped) => {
                tracing::debug!(cast = self.id, "Skarn stopped the capture of the pointer's image");
            }
            CaptureEvent::Ended(end) => {
                tracing::warn!(cast = self.id, "the pointer's image is no longer captured: {end}");
            }
        }
    }

    /// Offers what new constraints asked for, once the throttle lets it; and when the cast ran
    /// out of buffers ([`Cast::retry`]), offers what it offered before for new buffers, one more
    /// of them. An offer of new constraints brings new buffers by itself.
    fn renegotiate(&mut self, now: Instant) -> Result<(), Ending> {
        if !self.throttle.fire(now) {
            return Ok(());
        }
        let (Some(offer), Some(stream)) = (self.next_offer.take(), self.stream.as_mut()) else {
            return Ok(());
        };
        let renew = std::mem::take(&mut self.renew_buffers) && offer == stream.offer();
        let offered = if renew { stream.renew_buffers() } else { stream.set_offer(offer) };
        offered.map_err(|err| Ending::stream(format!("PipeWire refused the new formats: {err}")))
    }

    /// When the cast next has something to do on its own: an offer to make, a node overdue, a
    /// cycle to run again.
    fn next_wakeup(&self) -> Option<Instant> {
        let offer = self.next_offer.as_ref().and(self.throttle.due());
        let node = self
            .created_at
            .filter(|_| !self.started && self.node_missing())
            .map(|created| created + NODE_TIMEOUT);
        offer
            .into_iter()
            .chain(node)
            .chain(self.retry_at())
            .chain(self.pointer_due())
            .min()
    }

    /// The stream as Start reports it, once its node exists.
    fn info(&self, node: Node, model: &Model) -> StreamInfo {
        let (width, height) = self.size().unwrap_or((0, 0));
        let buffer_size = (width as i32, height as i32);
        let (source_type, position, size, mapping_id, persisted) = match &self.request.source {
            SourceRef::Output { name } => {
                let output = model.output(name);
                (
                    SourceTypes::MONITOR,
                    output.map(|output| output.info.position),
                    output.map_or(buffer_size, |output| output.info.logical_size),
                    name.clone(),
                    restore_match::persisted_output(model, name),
                )
            }
            SourceRef::Toplevel { identifier } => {
                let window = model.toplevel(identifier);
                (
                    SourceTypes::WINDOW,
                    None,
                    self.request.logical_size.unwrap_or(buffer_size),
                    format!("window:{identifier}"),
                    PersistedSource::Window {
                        app_id: window.map(|window| window.app_id.clone()).unwrap_or_default(),
                        title: window.map(|window| window.title.clone()).unwrap_or_default(),
                        identifier: identifier.clone(),
                    },
                )
            }
            // A monitor as big as all of them: its buffers are at the largest output scale.
            SourceRef::AllOutputs => {
                let bounds = all_outputs_bounds(model);
                (
                    SourceTypes::MONITOR,
                    bounds.map(|(position, _)| position),
                    bounds.map_or(buffer_size, |(_, size)| size),
                    ALL_OUTPUTS_MAPPING_ID.into(),
                    PersistedSource::AllOutputs,
                )
            }
        };
        StreamInfo {
            cast: self.id,
            node_id: node.id,
            serial: node.serial,
            source_type,
            position,
            size,
            mapping_id,
            stream_id: self.request.stream_id.clone(),
            persisted,
        }
    }

    /// Takes the cast down: the stream first, so that PipeWire lets go of the memfds, then the
    /// capture with its buffers, then what follows the pointer.
    fn teardown(mut self, capture: &mut CaptureEngine) {
        drop(self.stream.take());
        capture.stop(self.capture);
        if let Some(cursor) = self.cursor.take() {
            cursor.stop(capture);
        }
    }
}

/// A Start waiting for its casts' nodes.
#[derive(Debug)]
struct PendingStart {
    session: SessionKey,
    casts: Vec<CastId>,
    reply: StartReply,
    /// Why one of its casts ended, which fails it.
    failure: Option<CastError>,
}

/// Every cast of the media thread, and the Starts waiting for theirs.
#[derive(Debug, Default)]
pub struct Casts {
    casts: BTreeMap<CastId, Cast>,
    last_id: CastId,
    starts: Vec<PendingStart>,
}

impl Casts {
    /// When the casts next have something to do on their own.
    pub fn next_wakeup(&self) -> Option<Instant> {
        self.casts.values().filter_map(Cast::next_wakeup).min()
    }

    /// Does what the streams, the captures and the clock ask for: the streams' changes and
    /// returned buffers, the captures' deadlines and events (constraints, frames, ends),
    /// renegotiations the throttle lets through, then the Starts that can be answered.
    pub fn service(&mut self, cx: &mut CastCx) {
        if cx.pipewire.as_ref().is_some_and(|pipewire| pipewire.is_gone()) {
            for id in self.casts.keys().copied().collect::<Vec<_>>() {
                self.end(id, Ending::pipewire_gone(), cx);
            }
            if let Some(pipewire) = cx.pipewire.as_deref_mut() {
                pipewire.disconnect();
            }
        }
        for _ in 0..ROUNDS {
            let mut busy = false;
            let mut ended = Vec::new();
            for (id, cast) in &mut self.casts {
                match cast.drain_stream(cx) {
                    Ok(drained) => busy |= drained,
                    Err(ending) => ended.push((*id, ending)),
                }
            }
            // Before their captures report more.
            for (id, ending) in ended.drain(..) {
                self.end(id, ending, cx);
            }
            cx.capture.tick(cx.now);
            // A screenshot's capture is not a cast's: its events stay for it.
            let casts = &self.casts;
            let mut events = cx
                .capture
                .take_events_of(|capture| casts.values().any(|cast| cast.owns(capture)));
            busy |= !events.is_empty();
            // New images of the pointer first: Skarn sends an image's hotspot right before its
            // frame, and a frame of the source handled in between would carry the old image
            // with the new hotspot.
            let pointers: Vec<CaptureId> = self
                .casts
                .values()
                .filter_map(|cast| cast.cursor.as_ref().map(Cursor::capture))
                .collect();
            events.sort_by_key(|(capture, _)| !pointers.contains(capture));
            for (capture, event) in events {
                let Some((id, cast)) = self.casts.iter_mut().find(|(_, cast)| cast.owns(capture)) else {
                    tracing::debug!(capture, "an event of a capture no cast owns: {event:?}");
                    continue;
                };
                if capture != cast.capture {
                    cast.pointer_image(event, cx);
                    continue;
                }
                let outcome = match event {
                    CaptureEvent::Constraints(constraints) => cast.constraints(&constraints, cx),
                    CaptureEvent::Frame(frame) => {
                        cast.frame(frame, cx);
                        Ok(())
                    }
                    CaptureEvent::ImportFailed(_) => cast.fall_back_to_shm("Skarn refused to import a dma-buf"),
                    CaptureEvent::Ended(end) => Err(Ending::capture(end)),
                };
                if let Err(ending) = outcome {
                    ended.push((*id, ending));
                }
            }
            for (id, ending) in ended {
                self.end(id, ending, cx);
            }
            for cast in self.casts.values_mut() {
                busy |= cast.send_pointer(cx);
                cast.retry(cx.now);
            }
            if !busy {
                break;
            }
        }
        let mut ended = Vec::new();
        for (id, cast) in &mut self.casts {
            if let Err(ending) = cast.renegotiate(cx.now) {
                ended.push((*id, ending));
            }
        }
        for (id, ending) in ended {
            self.end(id, ending, cx);
        }
        self.answer_starts(cx);
    }

    /// Ends cast `id` for `ending`: a started one tells the D-Bus side, one still starting fails
    /// its Start.
    fn end(&mut self, id: CastId, ending: Ending, cx: &mut CastCx) {
        let Some(cast) = self.casts.remove(&id) else {
            return;
        };
        match ending.reason {
            EndReason::SourceGone => tracing::info!(cast = id, "the cast ended: {}", ending.message),
            _ => tracing::warn!(cast = id, "the cast ended: {}", ending.message),
        }
        if cast.started {
            // The D-Bus side may have ended first.
            let _ = cx.events.send(MediaEvent::CastEnded {
                session: cast.session.clone(),
                cast: id,
                reason: ending.reason,
            });
        } else if let Some(start) = self.starts.iter_mut().find(|start| start.casts.contains(&id)) {
            start.failure.get_or_insert(ending.error);
        }
        cast.teardown(cx.capture);
    }

    /// Answers the Starts whose casts all have their nodes, or one of which failed or is late.
    fn answer_starts(&mut self, cx: &mut CastCx) {
        let now = cx.now;
        let mut index = 0;
        while index < self.starts.len() {
            let start = &mut self.starts[index];
            let late = start.casts.iter().any(|id| {
                self.casts.get(id).is_some_and(|cast| {
                    cast.node_missing() && cast.created_at.is_some_and(|created| now >= created + NODE_TIMEOUT)
                })
            });
            if late {
                start.failure.get_or_insert(CastError::Timeout("node"));
            }
            let outcome = if let Some(error) = start.failure.clone() {
                Err(error)
            } else {
                let infos: Option<Vec<StreamInfo>> = start
                    .casts
                    .iter()
                    .map(|id| {
                        let cast = self.casts.get(id).filter(|cast| !cast.sizing)?;
                        let node = cast.stream.as_ref()?.node()?;
                        Some(cast.info(node, cx.model))
                    })
                    .collect();
                match infos {
                    Some(infos) => Ok(infos),
                    None => {
                        index += 1;
                        continue;
                    }
                }
            };
            let start = self.starts.remove(index);
            match &outcome {
                Ok(infos) => {
                    for info in infos {
                        tracing::info!(
                            cast = info.cast,
                            node = info.node_id,
                            serial = info.serial,
                            "streaming {} as PipeWire node {}",
                            info.mapping_id,
                            info.node_id
                        );
                    }
                    for id in &start.casts {
                        if let Some(cast) = self.casts.get_mut(id) {
                            cast.started = true;
                        }
                    }
                }
                Err(error) => {
                    tracing::warn!("cannot start the casts of {}: {error}", start.session);
                    for id in &start.casts {
                        if let Some(cast) = self.casts.remove(id) {
                            cast.teardown(cx.capture);
                        }
                    }
                }
            }
            // The D-Bus side may have given up waiting.
            let _ = start.reply.send(outcome);
        }
    }

    /// Stops every cast of `session`, started or not, without telling anyone.
    fn stop_session(&mut self, session: &str, capture: &mut CaptureEngine) {
        // A Start still waiting is not answered: its session closed.
        self.starts.retain(|start| &*start.session != session);
        let ids: Vec<CastId> = self
            .casts
            .iter()
            .filter(|(_, cast)| &*cast.session == session)
            .map(|(id, _)| *id)
            .collect();
        for id in ids {
            if let Some(cast) = self.casts.remove(&id) {
                tracing::debug!(cast = id, "cast stopped");
                cast.teardown(capture);
            }
        }
    }
}

impl MediaState {
    /// Starts the casts of `requests` for `session` (`MediaCommand::StartCasts`) and answers
    /// `reply` once every one has its node (see the module documentation), or at once when one
    /// cannot start.
    pub fn start_casts(
        &mut self,
        session: SessionKey,
        requests: Vec<CastRequest>,
        cursor: CursorMode,
        reply: StartReply,
    ) {
        let now = Instant::now();
        // Without PipeWire nothing streams: said at once rather than after the captures.
        let connected = match self.cast_parts(now).1.pipewire {
            Some(pipewire) => pipewire.core().map(drop).map_err(|err| err.to_string()),
            None => Err("the media thread has no PipeWire loop".into()),
        };
        if let Err(err) = connected {
            tracing::warn!("cannot start casts: no PipeWire: {err}");
            let _ = reply.send(Err(CastError::NoPipeWire(err)));
            return;
        }
        let (paint_cursors, follow_pointer) = match cursor {
            CursorMode::Hidden => (false, false),
            CursorMode::Embedded => (true, false),
            CursorMode::Metadata if self.capabilities().cursor_modes.contains(CursorModes::METADATA) => (false, true),
            // Never offered then, so only a debug tool gets here: the pointer is not lost.
            CursorMode::Metadata => {
                tracing::warn!("the Metadata cursor mode is not offered; embedding the cursor");
                (true, false)
            }
        };
        let mut started = Vec::new();
        for request in requests {
            // The picker saw a window's logical size; for one restored without it Skarn is asked.
            let unsized_window = match (&request.source, request.logical_size) {
                (SourceRef::Toplevel { identifier }, None) => Some(identifier.clone()),
                _ => None,
            };
            match self.start_cast(session.clone(), request, paint_cursors, follow_pointer, now) {
                Ok(id) => {
                    started.push(id);
                    if let Some(identifier) = unsized_window {
                        self.query_window_size(id, &identifier);
                    }
                }
                Err(err) => {
                    tracing::warn!("cannot start the casts of {session}: {err}");
                    let (casts, cx) = self.cast_parts(now);
                    for id in started {
                        if let Some(cast) = casts.casts.remove(&id) {
                            cast.teardown(cx.capture);
                        }
                    }
                    let _ = reply.send(Err(err));
                    return;
                }
            }
        }
        self.cast_parts(now).0.starts.push(PendingStart {
            session,
            casts: started,
            reply,
            failure: None,
        });
    }

    /// Starts capturing `request`'s source for a cast, with the pointer painted in, or followed
    /// beside the frames; its stream follows the constraints.
    fn start_cast(
        &mut self,
        session: SessionKey,
        request: CastRequest,
        paint_cursors: bool,
        follow_pointer: bool,
        now: Instant,
    ) -> Result<CastId, CastError> {
        let model = self.model();
        let fastest = || {
            model
                .outputs()
                .map(|output| pacing::refresh_fps(output.info.refresh_mhz))
                .max()
                .unwrap_or(MAX_FPS)
        };
        let (preference, refresh, description) = match &request.source {
            SourceRef::Output { name } => {
                let output = model.output(name).ok_or(CastError::SourceGone)?;
                let description = if output.info.description.is_empty() {
                    name.clone()
                } else {
                    output.info.description.clone()
                };
                (
                    shm::OPAQUE_FIRST,
                    pacing::refresh_fps(output.info.refresh_mhz),
                    description,
                )
            }
            SourceRef::Toplevel { identifier } => {
                let window = model.toplevel(identifier).ok_or(CastError::SourceGone)?;
                let name = [&window.title, &window.app_id]
                    .into_iter()
                    .find(|name| !name.is_empty())
                    .unwrap_or(identifier);
                (shm::ALPHA_FIRST, fastest(), format!("Window — {name}"))
            }
            SourceRef::AllOutputs => (shm::OPAQUE_FIRST, fastest(), ALL_OUTPUTS_DESCRIPTION.to_owned()),
        };
        let max_fps = offered_fps(refresh, max_fps_cap());
        let options = CaptureOptions {
            paint_cursors,
            max_fps,
            buffers: Allocation::External,
        };
        let capture = self.start_capture(&request.source, options)?;
        let cursor = if follow_pointer {
            let cursor = self.follow_pointer(capture, max_fps, now);
            if cursor.is_none() {
                tracing::warn!(
                    "cannot follow the pointer over {:?}: its stream shows none",
                    request.source
                );
            }
            cursor
        } else {
            None
        };
        let (casts, _) = self.cast_parts(now);
        casts.last_id += 1;
        let id = casts.last_id;
        tracing::info!(cast = id, capture, "cast of {:?} for {session}", request.source);
        casts.casts.insert(
            id,
            Cast {
                id,
                session,
                request,
                capture,
                preference,
                max_fps,
                description,
                stream: None,
                created_at: None,
                next_offer: None,
                throttle: Throttle::new(Throttle::RENEGOTIATION),
                buffers: HashMap::new(),
                streaming: false,
                undelivered: false,
                cycled_at: None,
                retries: 0,
                frame_interval: pacing::interval(max_fps),
                missed: Damage::Full,
                parked: None,
                captured: false,
                cursor,
                queued_at: None,
                framed_at: None,
                last_frame: (0, Transform::Normal),
                pointer_starved: false,
                renew_buffers: false,
                started: false,
                sizing: false,
                dmabuf_broken: false,
            },
        );
        Ok(id)
    }

    /// Asks Skarn for the logical size of the window cast `id` captures, which its Start waits
    /// for.
    fn query_window_size(&mut self, id: CastId, identifier: &str) {
        let (casts, _) = self.cast_parts(Instant::now());
        let Some(cast) = casts.casts.get_mut(&id) else {
            return;
        };
        cast.sizing = true;
        self.query_toplevel(identifier, Box::new(move |state, size| state.window_sized(id, size)));
    }

    /// Skarn told the logical size of the window cast `id` captures, or that it knows none: the
    /// stream reports its buffer size then.
    fn window_sized(&mut self, id: CastId, size: Option<(i32, i32)>) {
        let (casts, _) = self.cast_parts(Instant::now());
        // Gone with its Start.
        let Some(cast) = casts.casts.get_mut(&id) else {
            return;
        };
        cast.sizing = false;
        match size {
            Some(size) => cast.request.logical_size = Some(size),
            None => tracing::debug!(cast = id, "no logical size for the window: reporting its buffer size"),
        }
    }

    /// An event of the cursor session that follows the pointer over the source of capture
    /// `capture`.
    pub(crate) fn pointer_event(&mut self, capture: CaptureId, event: ext_image_copy_capture_cursor_session_v1::Event) {
        let (casts, _) = self.cast_parts(Instant::now());
        let cursor = casts
            .casts
            .values_mut()
            .find(|cast| cast.capture == capture)
            .and_then(|cast| cast.cursor.as_mut());
        // Late events of a cast that went are nobody's.
        if let Some(cursor) = cursor {
            cursor.pointer.event(event);
        }
    }

    /// Stops every cast of `session` (`MediaCommand::StopCasts`).
    pub fn stop_casts(&mut self, session: &str) {
        let (casts, cx) = self.cast_parts(Instant::now());
        casts.stop_session(session, cx.capture);
    }

    /// Stops every cast, without telling anyone: the media thread is ending.
    pub fn stop_all_casts(&mut self) {
        let (casts, cx) = self.cast_parts(Instant::now());
        casts.starts.clear();
        for cast in std::mem::take(&mut casts.casts).into_values() {
            cast.teardown(cx.capture);
        }
    }

    /// Everything the casts and captures have to do now (see [`Casts::service`]).
    pub fn service_casts(&mut self, now: Instant) {
        let (casts, mut cx) = self.cast_parts(now);
        casts.service(&mut cx);
    }

    /// When the captures or casts next have something to do on their own.
    pub fn next_wakeup(&self) -> Option<Instant> {
        [self.capture().next_wakeup(), self.casts().next_wakeup()]
            .into_iter()
            .flatten()
            .min()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_rate_cap_is_a_positive_number() {
        assert_eq!(parse_max_fps(None), None);
        assert_eq!(parse_max_fps(Some("")), None);
        assert_eq!(parse_max_fps(Some(" 30 ")), Some(30));
        assert_eq!(parse_max_fps(Some("0")), None);
        assert_eq!(parse_max_fps(Some("-5")), None);
        assert_eq!(parse_max_fps(Some("thirty")), None);
    }

    /// A buffer that waits in the stream gets a few more cycles a frame interval apart, then
    /// ever fewer, a second apart at the most.
    #[test]
    fn cycles_for_a_waiting_buffer_thin_out() {
        let interval = pacing::interval(60);
        let waits: Vec<Duration> = (0..12).map(|retries| retry_wait(interval, retries)).collect();
        assert_eq!(waits[..RETRIES_AT_RATE as usize], [interval; RETRIES_AT_RATE as usize]);
        assert_eq!(waits[4..9], [2, 4, 8, 16, 32].map(|factor| interval * factor));
        assert_eq!(waits[9..], [MAX_RETRY_WAIT; 3]);
        assert_eq!(retry_wait(interval, u32::MAX), MAX_RETRY_WAIT);
        // Over the two seconds a consumer keeps the frame before: 9 cycles rather than 120.
        let mut at = Duration::ZERO;
        let cycles = (0..)
            .take_while(|&retries| {
                at += retry_wait(interval, retries);
                at <= Duration::from_secs(2)
            })
            .count();
        assert_eq!(cycles, 9);
        // A stream slower than a frame a second waits its own interval.
        let slow = pacing::interval(1) * 2;
        assert_eq!(retry_wait(slow, 20), slow);
    }

    #[test]
    fn streams_offer_the_refresh_under_the_cap() {
        assert_eq!(offered_fps(144, None), 144);
        assert_eq!(offered_fps(144, Some(60)), 60);
        assert_eq!(offered_fps(60, Some(144)), 60, "the cap never raises the rate");
        assert_eq!(offered_fps(240, Some(1000)), MAX_FPS);
        assert_eq!(offered_fps(0, None), 1);
    }

    /// Lists output `name` in `model` at `position` with the logical size `size`.
    fn plug(model: &mut Model, global: u32, name: &str, position: (i32, i32), size: (i32, i32)) {
        model.add_output(global);
        let info = model.output_pending(global).unwrap();
        info.name = name.into();
        info.position = position;
        info.logical_size = size;
        model.output_done(global);
    }

    #[test]
    fn all_outputs_are_the_bounding_box_of_the_outputs() {
        let mut model = Model::default();
        assert_eq!(all_outputs_bounds(&model), None);
        plug(&mut model, 1, "DP-1", (0, 0), (2560, 1440));
        assert_eq!(all_outputs_bounds(&model), Some(((0, 0), (2560, 1440))));
        // 1920x1080 at scale 2, right of it and lower: logical sizes, whatever the modes.
        plug(&mut model, 2, "HDMI-A-1", (2560, 900), (960, 540));
        assert_eq!(all_outputs_bounds(&model), Some(((0, 0), (3520, 1440))));
        // Left of and above the others: the corner moves with it.
        plug(&mut model, 3, "eDP-1", (-1280, -200), (1280, 800));
        assert_eq!(all_outputs_bounds(&model), Some(((-1280, -200), (4800, 1640))));
    }
}
