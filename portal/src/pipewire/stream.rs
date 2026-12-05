//! One PipeWire stream: the video source node a cast publishes.
//!
//! The stream connects as an output that drives its own graph and allocates its own buffers
//! (`DRIVER | ALLOC_BUFFERS`), offering what [`Offer`] says. PipeWire then runs it through its
//! states: `Paused` once the node exists (its id and `object.serial` are what Start reports),
//! and, once a consumer linked to it, `param_changed(Format)` with the format the consumer
//! chose. For a dma-buf layout whose modifier is left to the stream (`DONT_FIXATE`), the stream
//! allocates a buffer with the modifiers both sides take and offers the layout again with the
//! modifier it got, first (see `params.rs`); the consumer chooses anew. For a fixed format the
//! stream answers with its buffer and metadata params ([`params::after_format`]). PipeWire adds
//! the buffers, and for each one the stream allocates a whole frame, a memfd or a dma-buf, and
//! hands PipeWire its fds ([`Change::BufferAdded`] gives the memory to the cast, which names it
//! to Skarn as the `wl_buffer` the capture writes into). Then the stream is `Streaming`.
//!
//! Buffers go round: the cast [dequeues](Stream::dequeue) one, has the capture write a frame
//! into it, and [queues](Stream::queue) it with its metadata ([`meta`]), which also starts the
//! graph cycle that hands it to the consumer (`trigger_process`: the stream is the driver, and
//! nothing runs a cycle otherwise). The consumer gives it back, and it can be dequeued again.
//! A new [offer](Stream::set_offer) (the capture's size changed, or dma-bufs failed) makes the
//! consumer choose afresh; PipeWire then removes the buffers and adds new ones. A dma-buf that
//! cannot be allocated is not the stream's to fix: it says so ([`Change::DmabufFailed`]), and
//! the cast offers memfds only from then on.
//!
//! A stream of the Metadata cursor mode asks for the pointer's metadata as well, and writes it
//! into every buffer it queues. When only the pointer moved, the cast queues a buffer with the
//! pointer alone ([`Stream::queue_pointer`]): its chunks say no frame (`size` 0, flagged
//! `CORRUPTED`, "do not look at the contents"), as Mutter and KWin send them. OBS reads the
//! pointer of a buffer whose first chunk is empty and skips its image; libwebrtc reads the
//! pointer first and drops the image of a corrupted chunk (an empty one only for memfds: a
//! dma-buf without the flag would be taken for a new frame). The header stays unflagged: both
//! drop a buffer whose header says `CORRUPTED` before they look at its pointer.
//!
//! The node is `node.reliable`. Consumers whose `process` does not run on PipeWire's realtime
//! thread (most applications) are asynchronous followers since PipeWire 1.2: they read what the
//! driver produced in the *previous* cycle. A driver that runs a cycle per frame would
//! thus show every frame one frame late, and the last one of a burst only with the next
//! change, and recycle a buffer before the consumer read it. A reliable driver (PipeWire 1.6)
//! hands its buffers over in the cycle that produced them, and takes none back before it was
//! read. Older daemons ignore the property and have the lag.
//!
//! A reliable stream hands a queued buffer over only in a cycle that finds the consumer done
//! with the one before, though, and gives nothing back while a buffer waits: its dequeue then
//! fails with `EAGAIN` ([`Stream::waiting`]) rather than `EPIPE`, no buffer free. A frame queued
//! while a slow consumer still reads the previous one (OBS waiting for its graphics lock, a
//! browser importing a large frame, any consumer slower than the frame interval) stays with the
//! stream, and so would every later frame, since the capture gets no buffer to write them into:
//! the cast [runs another cycle](Stream::retrigger) every frame interval while one waits, and
//! less often after the first few. It runs none while nothing waits, however long the consumer
//! keeps the last buffer: on a busy machine, a cycle with nothing to hand over run right before
//! the cycle of a buffer queued a moment later now and then left that buffer with the stream,
//! and no later cycle handed it over.
//!
//! A buffer the consumer gave back comes to the stream only in exchange for another (PipeWire
//! 1.6.12): the port of a reliable node hands a buffer to the link by swapping its id for the
//! one the consumer left there, and a cycle that carries no buffer swaps nothing. The consumer
//! in turn leaves a buffer there when it takes the next but one: it names the buffers it is
//! done with as it takes a new one, and PipeWire carries that name to the link with the one
//! after. So a buffer comes back two buffers after it went, from a consumer that gives each
//! back as soon as it read it; one that keeps a frame until the next comes is a buffer later
//! still. The stream asks for as many buffers as the first kind takes ([`params::BUFFERS`]). A
//! cast that has none left all the same, and none that waits, gets none back whatever it does,
//! for it has nothing to swap: it has PipeWire [replace them](Stream::renew_buffers) by one
//! more.
//!
//! PipeWire's callbacks run inside its loop iteration and get only this stream's [`Shared`]
//! state (03 §5.4): they record what happened as [`Change`]s, which the cast takes and acts on
//! once the iteration returned, with the whole media state at hand. Inside a callback the
//! stream only answers PipeWire (`update_params`) and allocates buffers, and never holds its
//! state borrowed while it calls PipeWire, which may call back at once: `trigger_process` runs
//! the stream's cycle before it returns.
//!
//! Dropped, the stream goes in the order 03 §5.4 rule 4 sets: its listener, then the
//! connection to its node, then the stream itself. The buffers' memory is the cast's to close
//! after that.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::fmt;
use std::os::fd::AsRawFd;
use std::ptr::{self, NonNull};
use std::rc::Rc;

use ::pipewire as pw;
use pw::properties::properties;
use pw::spa::sys;
use pw::spa::utils::Direction;
use pw::stream::{StreamFlags, StreamListener, StreamRc, StreamState};

use super::meta::{self, CursorMeta, FrameMeta};
use super::params::{self, Chosen, Negotiated, Offer};
use crate::capture::buffers::Memory;
use crate::capture::dmabuf::{DmabufBuffer, modifier_name};
use crate::capture::shm::ShmBuffer;

/// A PipeWire buffer of a stream, from its `add_buffer` to its `remove_buffer`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct BufferId(NonNull<pw::sys::pw_buffer>);

/// The node of a stream in PipeWire's graph.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Node {
    /// What consumers connect to (`pipewiresrc path=…`).
    pub id: u32,
    /// `object.serial`, unique for the daemon's lifetime (ScreenCast's `pipewire-serial`).
    pub serial: Option<u64>,
}

/// A stream's state, as PipeWire reports it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum State {
    Connecting,
    /// The node exists; no consumer runs it.
    Paused,
    /// A consumer runs it.
    Streaming,
    /// Disconnected, by the daemon or the portal.
    Unconnected,
    Error(String),
}

impl From<StreamState> for State {
    fn from(state: StreamState) -> Self {
        match state {
            StreamState::Connecting => State::Connecting,
            StreamState::Paused => State::Paused,
            StreamState::Streaming => State::Streaming,
            StreamState::Unconnected => State::Unconnected,
            StreamState::Error(message) => State::Error(message),
        }
    }
}

/// What happened to a stream during a PipeWire iteration, in order.
pub enum Change {
    State(State),
    /// A consumer chose a format; `None`: the format was cleared, its buffers go.
    Format(Option<Negotiated>),
    /// PipeWire added a buffer, whose memory the stream made and whose fds PipeWire hands on.
    /// The memory must stay open until the buffer is removed.
    BufferAdded(BufferId, Memory),
    /// PipeWire removed a buffer: it can go, with its memory.
    BufferRemoved(BufferId),
    /// A dma-buf could not be allocated in the modifiers a consumer takes, or in what PipeWire
    /// asked for: the stream is to offer memfds only.
    DmabufFailed(String),
    /// The stream cannot go on: its buffers could not be made, or the chosen format not read.
    Failed(String),
}

impl fmt::Debug for Change {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Change::State(state) => write!(f, "State({state:?})"),
            Change::Format(negotiated) => write!(f, "Format({negotiated:?})"),
            Change::BufferAdded(id, memory) => write!(f, "BufferAdded({id:?}, {:?})", memory.size()),
            Change::BufferRemoved(id) => write!(f, "BufferRemoved({id:?})"),
            Change::DmabufFailed(reason) => write!(f, "DmabufFailed({reason:?})"),
            Change::Failed(reason) => write!(f, "Failed({reason:?})"),
        }
    }
}

/// Where a data's frame lies in its memory: what `add_buffer` set in its chunk.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Layout {
    offset: u32,
    size: u32,
    stride: i32,
}

/// What the callbacks keep: all they may touch.
#[derive(Debug)]
struct Shared {
    changes: Vec<Change>,
    /// What the stream offers, with the device of its dma-bufs.
    offer: Offer,
    /// The stream asks for the pointer's metadata (the Metadata cursor mode).
    cursor: bool,
    /// The consumer took it: the buffers carry the pointer.
    carries_pointer: bool,
    negotiated: Option<Negotiated>,
    /// Whether the stream is `Streaming`.
    streaming: bool,
    node: Option<Node>,
    /// The buffers the stream holds: dequeued, and neither queued nor removed since.
    dequeued: HashSet<BufferId>,
    /// The last dequeue found a buffer queued that PipeWire has not handed over yet
    /// ([`Stream::waiting`]).
    waiting: bool,
    /// The layout of every data of every buffer, restored before a buffer is queued.
    layouts: HashMap<BufferId, Vec<Layout>>,
    /// How many buffers more than at first the stream asks for ([`Stream::renew_buffers`]).
    extra_buffers: i32,
}

impl Shared {
    fn fail(&mut self, reason: String) {
        tracing::warn!("{reason}");
        self.changes.push(Change::Failed(reason));
    }

    fn dmabuf_failed(&mut self, reason: String) {
        self.changes.push(Change::DmabufFailed(reason));
    }
}

/// One stream (see the module documentation).
pub struct Stream {
    stream: StreamRc,
    /// `None` once dropped, which it is first.
    listener: Option<StreamListener<Rc<RefCell<Shared>>>>,
    shared: Rc<RefCell<Shared>>,
}

impl fmt::Debug for Stream {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Stream")
            .field("shared", &self.shared)
            .finish_non_exhaustive()
    }
}

impl Stream {
    /// Creates a stream on `core` described as `description` (the node description consumers
    /// show) and connects it with `offer`; with `cursor` (the Metadata cursor mode) its buffers
    /// are to carry the pointer.
    pub fn new(core: &pw::core::CoreRc, description: &str, offer: Offer, cursor: bool) -> Result<Stream, pw::Error> {
        let stream = StreamRc::new(
            core.clone(),
            "xdg-desktop-portal-skarn",
            properties! {
                *pw::keys::MEDIA_CLASS => "Video/Source",
                *pw::keys::MEDIA_ROLE => "Screen",
                *pw::keys::NODE_NAME => "xdg-desktop-portal-skarn",
                *pw::keys::NODE_DESCRIPTION => description,
                // See the module documentation (`PW_KEY_NODE_RELIABLE`, PipeWire 1.6).
                "node.reliable" => "true",
            },
        )?;
        let formats = offer.enum_formats();
        tracing::debug!(
            "PipeWire stream {description:?} offers {}x{} at up to {} frames a second in {}",
            offer.size.0,
            offer.size.1,
            offer.max_fps,
            format_names(&offer)
        );
        let shared = Rc::new(RefCell::new(Shared {
            changes: Vec::new(),
            offer,
            cursor,
            carries_pointer: false,
            negotiated: None,
            streaming: false,
            node: None,
            dequeued: HashSet::new(),
            waiting: false,
            layouts: HashMap::new(),
            extra_buffers: 0,
        }));
        let listener = stream
            .add_local_listener_with_user_data(shared.clone())
            .state_changed(state_changed)
            .param_changed(param_changed)
            .add_buffer(add_buffer)
            .remove_buffer(remove_buffer)
            .register()?;
        stream.connect(
            Direction::Output,
            None,
            StreamFlags::DRIVER | StreamFlags::ALLOC_BUFFERS,
            &mut params::pods(&formats),
        )?;
        Ok(Stream {
            stream,
            listener: Some(listener),
            shared,
        })
    }

    /// The node, once PipeWire made it (the stream reached `Paused`).
    pub fn node(&self) -> Option<Node> {
        self.shared.borrow().node
    }

    /// What the stream offers.
    pub fn offer(&self) -> Offer {
        self.shared.borrow().offer.clone()
    }

    /// Offers `offer` instead: consumers choose a format afresh, and PipeWire replaces the
    /// buffers when the format changes.
    pub fn set_offer(&mut self, offer: Offer) -> Result<(), pw::Error> {
        let formats = offer.enum_formats();
        tracing::debug!(
            "PipeWire stream renegotiates: {}x{} at up to {} frames a second in {}",
            offer.size.0,
            offer.size.1,
            offer.max_fps,
            format_names(&offer)
        );
        // Set first: PipeWire may call back with a format of the new offer before it returns.
        self.shared.borrow_mut().offer = offer;
        self.stream.update_params(&mut params::pods(&formats))?;
        Ok(())
    }

    /// Has PipeWire and the consumer replace the stream's buffers, by one more than it asked for
    /// before while that is fewer than it takes at most: for a stream that has none left and
    /// none coming back (see the module documentation). The consumer chooses the format afresh,
    /// as after any new offer.
    pub fn renew_buffers(&mut self) -> Result<(), pw::Error> {
        let (offer, count) = {
            let mut shared = self.shared.borrow_mut();
            let (_, _, max) = params::buffer_count(shared.cursor, 0);
            let (before, _, _) = params::buffer_count(shared.cursor, shared.extra_buffers);
            if before < max {
                shared.extra_buffers += 1;
            }
            let (count, _, _) = params::buffer_count(shared.cursor, shared.extra_buffers);
            (shared.offer.clone(), count)
        };
        tracing::debug!("PipeWire stream ran out of buffers: asking for {count}");
        self.set_offer(offer)
    }

    /// What happened since the last call, in order.
    pub fn take_changes(&self) -> Vec<Change> {
        std::mem::take(&mut self.shared.borrow_mut().changes)
    }

    /// Takes a buffer the consumer gave back (or a new one), if there is one. Only while the
    /// stream streams: before, its port has no buffer io yet, which PipeWire 1.6 reads when it
    /// dequeues from a reliable stream.
    pub fn dequeue(&self) -> Option<BufferId> {
        if !self.shared.borrow().streaming {
            return None;
        }
        // SAFETY: the stream is alive; what comes back is null or one of its buffers.
        let raw = unsafe { self.stream.dequeue_raw_buffer() };
        // A reliable stream hands nothing out, with EAGAIN, while a buffer queued before is
        // still its own; otherwise no buffer is free (EPIPE).
        let waiting = raw.is_null() && std::io::Error::last_os_error().kind() == std::io::ErrorKind::WouldBlock;
        let mut shared = self.shared.borrow_mut();
        shared.waiting = waiting;
        let buffer = NonNull::new(raw).map(BufferId)?;
        shared.dequeued.insert(buffer);
        Some(buffer)
    }

    /// Whether the last [dequeue](Stream::dequeue) found a buffer queued that the stream has not
    /// handed to the consumer yet: it waits for a cycle that finds the consumer done with the
    /// one before.
    pub fn waiting(&self) -> bool {
        self.shared.borrow().waiting
    }

    /// Whether the buffers carry the pointer: the stream asked for it, and the consumer took it.
    pub fn carries_pointer(&self) -> bool {
        self.shared.borrow().carries_pointer
    }

    /// Hands `buffer`, which holds a whole frame, to the consumer with `meta` and the pointer as
    /// `cursor` says (the Metadata cursor mode), and runs the graph cycle that delivers it.
    /// Returns false, doing nothing, for a buffer the stream does not hold (removed, or queued
    /// already).
    pub fn queue(&self, buffer: BufferId, meta: &FrameMeta, cursor: Option<&CursorMeta>) -> bool {
        self.submit(buffer, meta, cursor, true)
    }

    /// Hands `buffer` to the consumer with the pointer as `cursor` says and without a frame: its
    /// chunks are empty and flagged `CORRUPTED` (see the module documentation), `meta` repeats
    /// the frame the consumer has, without damage. Returns false, doing nothing, for a buffer
    /// the stream does not hold.
    pub fn queue_pointer(&self, buffer: BufferId, meta: &FrameMeta, cursor: &CursorMeta) -> bool {
        self.submit(buffer, meta, Some(cursor), false)
    }

    /// Queues `buffer` with its metadata, holding a whole frame when `frame`, else nothing.
    fn submit(&self, buffer: BufferId, meta: &FrameMeta, cursor: Option<&CursorMeta>, frame: bool) -> bool {
        let layouts = {
            let mut shared = self.shared.borrow_mut();
            if !shared.dequeued.remove(&buffer) {
                return false;
            }
            shared.layouts.get(&buffer).cloned().unwrap_or_default()
        };
        let raw = buffer.0.as_ptr();
        // SAFETY: the buffer was added and not removed, and the stream holds it: its spa_buffer,
        // datas and metas are PipeWire's valid memory, and nobody else touches them now.
        unsafe {
            let spa_buffer = (*raw).buffer;
            if let Some(spa) = spa_buffer.as_ref() {
                for (index, layout) in layouts.iter().enumerate().take(spa.n_datas as usize) {
                    // The whole frame, in the layout `add_buffer` gave it (a consumer may have
                    // written into the chunk meanwhile), or nothing to look at.
                    if let Some(chunk) = (*spa.datas.add(index)).chunk.as_mut() {
                        let (size, flags) = if frame {
                            (layout.size, sys::SPA_CHUNK_FLAG_NONE)
                        } else {
                            (0, sys::SPA_CHUNK_FLAG_CORRUPTED)
                        };
                        *chunk = sys::spa_chunk {
                            offset: layout.offset,
                            size,
                            stride: layout.stride,
                            flags: flags as i32,
                        };
                    }
                }
            }
            meta::write(spa_buffer, meta);
            if let Some(cursor) = cursor {
                meta::write_cursor(spa_buffer, cursor);
            }
            self.stream.queue_raw_buffer(raw);
        }
        self.retrigger();
        true
    }

    /// Runs a graph cycle, which hands the consumer the frame queued first if it is done with
    /// the one before. [`Stream::queue`] runs one; the cast runs another while a queued frame
    /// was not taken (see the module documentation).
    pub fn retrigger(&self) {
        // The cycle runs before this returns, and PipeWire's callbacks with it: the state is
        // not borrowed here.
        if let Err(err) = self.stream.trigger_process() {
            tracing::warn!("PipeWire refused to run the stream's cycle: {err}");
        }
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        // No callback after this: the rest of the teardown reports nothing.
        drop(self.listener.take());
        if let Err(err) = self.stream.disconnect() {
            tracing::debug!("disconnecting the PipeWire stream failed: {err}");
        }
    }
}

/// The layouts of `offer` for the log: the dma-buf ones with their modifiers, then the memfd
/// ones.
fn format_names(offer: &Offer) -> String {
    let mut names: Vec<String> = Vec::new();
    for (format, modifiers) in offer.dmabuf.iter().flat_map(|dmabuf| &dmabuf.formats) {
        let modifiers: Vec<String> = modifiers.iter().map(|modifier| modifier_name(*modifier)).collect();
        names.push(format!("{} ({})", format.name(), modifiers.join(", ")));
    }
    if !names.is_empty() {
        names.insert(0, "dma-bufs".into());
        names.push("then memfds".into());
    }
    names.extend(offer.shm.iter().map(|format| format.name()));
    names.join(" ")
}

fn state_changed(stream: &pw::stream::Stream, shared: &mut Rc<RefCell<Shared>>, old: StreamState, new: StreamState) {
    let mut shared = shared.borrow_mut();
    let state = State::from(new);
    shared.streaming = state == State::Streaming;
    if matches!(state, State::Paused | State::Streaming) && shared.node.is_none() {
        let id = stream.node_id();
        if id != pw::constants::ID_ANY {
            let serial = stream
                .properties()
                .get(*pw::keys::OBJECT_SERIAL)
                .and_then(|serial| serial.parse().ok());
            tracing::debug!(node = id, serial, "PipeWire made the stream's node");
            shared.node = Some(Node { id, serial });
        }
    }
    tracing::debug!("PipeWire stream: {old:?} → {state:?}");
    shared.changes.push(Change::State(state));
}

fn param_changed(
    stream: &pw::stream::Stream,
    shared: &mut Rc<RefCell<Shared>>,
    id: u32,
    pod: Option<&pw::spa::pod::Pod>,
) {
    if id != sys::SPA_PARAM_Format {
        return;
    }
    let Some(pod) = pod else {
        let mut shared = shared.borrow_mut();
        shared.negotiated = None;
        shared.changes.push(Change::Format(None));
        return;
    };
    let negotiated = match params::parse_format(pod) {
        Ok(Chosen::Fixed(negotiated)) => negotiated,
        Ok(Chosen::Modifiers(negotiated, candidates)) => {
            fix_modifier(stream, shared, &negotiated, &candidates);
            return;
        }
        Err(err) => {
            shared
                .borrow_mut()
                .fail(format!("a consumer chose a format the portal cannot deliver: {err}"));
            return;
        }
    };
    let memory = negotiated.modifier.map_or("memfds".into(), |modifier| {
        format!("dma-bufs with modifier {}", modifier_name(modifier))
    });
    tracing::info!(
        "a consumer chose {} {}x{} in {memory} at up to {} frames a second",
        negotiated.format.name(),
        negotiated.size.0,
        negotiated.size.1,
        negotiated.max_fps.map_or("any number of".into(), |fps| fps.to_string())
    );
    let (planes, cursor, extra) = {
        let mut shared = shared.borrow_mut();
        shared.negotiated = Some(negotiated);
        shared.changes.push(Change::Format(Some(negotiated)));
        let device = shared.offer.dmabuf.as_ref().map(|dmabuf| dmabuf.device.clone());
        let planes = match (negotiated.modifier, device) {
            (Some(modifier), Some(device)) => device.plane_count(negotiated.format.fourcc, modifier),
            _ => 1,
        };
        (planes, shared.cursor, shared.extra_buffers)
    };
    // Not borrowed: PipeWire may call back while it takes these.
    let after = params::after_format(&negotiated, planes, cursor, extra);
    if let Err(err) = stream.update_params(&mut params::pods(&after)) {
        shared
            .borrow_mut()
            .fail(format!("PipeWire refused the stream's buffer params: {err}"));
    }
}

/// A consumer took `negotiated`'s layout as dma-bufs with any of `candidates`: allocates a buffer
/// of its size with those the stream offers too, and offers the layout with the modifier it got,
/// alone and first, before everything it offered, for the consumer to choose anew. When none
/// allocates, the stream offers memfds only from now on, and says so at once, from within this
/// callback: answered later, PipeWire 1.6 left the link without a format.
fn fix_modifier(
    stream: &pw::stream::Stream,
    shared: &mut Rc<RefCell<Shared>>,
    negotiated: &Negotiated,
    candidates: &[u64],
) {
    let (offer, fixed) = {
        let mut shared = shared.borrow_mut();
        shared.negotiated = None;
        let offer = shared.offer.clone();
        let fixed = match &offer.dmabuf {
            Some(dmabuf) => {
                let offered = dmabuf.modifiers(negotiated.format);
                let candidates: Vec<u64> = candidates
                    .iter()
                    .copied()
                    .filter(|modifier| offered.contains(modifier))
                    .collect();
                // A test allocation: the buffers come once the consumer took the modifier.
                dmabuf
                    .device
                    .allocate(negotiated.format.fourcc, negotiated.size, &candidates)
                    .map(|buffer| buffer.modifier())
            }
            None => Err("a consumer chose dma-bufs, which the stream does not offer".into()),
        };
        if let Err(reason) = &fixed {
            shared.offer = offer.shm_only();
            shared.dmabuf_failed(reason.clone());
        }
        (offer, fixed)
    };
    // Not borrowed: PipeWire may call back while it takes these.
    let formats = match fixed {
        Ok(modifier) => {
            tracing::debug!(
                "a consumer takes {} as dma-bufs: the modifier is {}",
                negotiated.format.name(),
                modifier_name(modifier)
            );
            let fixated = params::fixated_format(negotiated.format, negotiated.size, offer.max_fps, modifier);
            let mut formats = vec![params::serialize(&fixated)];
            formats.extend(offer.enum_formats());
            formats
        }
        Err(_) => offer.shm_only().enum_formats(),
    };
    if let Err(err) = stream.update_params(&mut params::pods(&formats)) {
        shared
            .borrow_mut()
            .fail(format!("PipeWire refused the stream's formats: {err}"));
    }
}

fn add_buffer(_stream: &pw::stream::Stream, shared: &mut Rc<RefCell<Shared>>, buffer: *mut pw::sys::pw_buffer) {
    let Some(id) = NonNull::new(buffer).map(BufferId) else {
        return;
    };
    let mut shared = shared.borrow_mut();
    let Some(negotiated) = shared.negotiated else {
        shared.fail("PipeWire added a buffer before a format was chosen".into());
        return;
    };
    // PipeWire gives every buffer of a format the same metadata: what the consumer took too.
    // SAFETY: PipeWire hands a valid buffer, whose spa_buffer is checked before it is read.
    shared.carries_pointer = shared.cursor
        && unsafe {
            let spa_buffer = (*buffer).buffer;
            !spa_buffer.is_null() && !sys::spa_buffer_find_meta(spa_buffer, sys::SPA_META_Cursor).is_null()
        };
    let Some(modifier) = negotiated.modifier else {
        // SAFETY: PipeWire hands a valid buffer whose datas it allocated, ours to fill in now.
        match unsafe { attach_memfd(buffer, &negotiated) } {
            Ok((memory, layout)) => {
                shared.layouts.insert(id, vec![layout]);
                shared.changes.push(Change::BufferAdded(id, Memory::Shm(memory)));
            }
            Err(err) => shared.fail(err),
        }
        return;
    };
    let Some(device) = shared.offer.dmabuf.as_ref().map(|dmabuf| dmabuf.device.clone()) else {
        shared.dmabuf_failed("PipeWire added a dma-buf to a stream that offers none".into());
        return;
    };
    // Its data is left as it is when this fails: the renegotiation to memfds follows at once,
    // and the consumer drops a buffer without an fd.
    let dmabuf = match device.allocate(negotiated.format.fourcc, negotiated.size, &[modifier]) {
        Ok(dmabuf) => dmabuf,
        Err(reason) => {
            shared.dmabuf_failed(reason);
            return;
        }
    };
    // SAFETY: as above.
    match unsafe { attach_dmabuf(buffer, &dmabuf) } {
        Ok(layouts) => {
            shared.layouts.insert(id, layouts);
            shared.changes.push(Change::BufferAdded(id, Memory::Dmabuf(dmabuf)));
        }
        Err(reason) => shared.dmabuf_failed(reason),
    }
}

fn remove_buffer(_stream: &pw::stream::Stream, shared: &mut Rc<RefCell<Shared>>, buffer: *mut pw::sys::pw_buffer) {
    let Some(id) = NonNull::new(buffer).map(BufferId) else {
        return;
    };
    // SAFETY: the buffer is valid until this callback returns; its fds are ours and close when
    // the cast drops the memory, so PipeWire must not think it still names them.
    unsafe {
        if let Some(spa_buffer) = (*buffer).buffer.as_ref() {
            for index in 0..spa_buffer.n_datas as usize {
                (*spa_buffer.datas.add(index)).fd = -1;
            }
        }
    }
    let mut shared = shared.borrow_mut();
    shared.dequeued.remove(&id);
    shared.layouts.remove(&id);
    shared.changes.push(Change::BufferRemoved(id));
}

/// The datas of `buffer`, which PipeWire is adding.
///
/// # Safety
///
/// `buffer` must be a buffer PipeWire is adding, with its datas and chunks allocated, and
/// nothing else may touch them while the slice lives.
unsafe fn datas<'a>(buffer: *mut pw::sys::pw_buffer) -> Result<&'a mut [sys::spa_data], String> {
    // SAFETY: the caller vouches for the buffer.
    unsafe {
        let spa_buffer = (*buffer)
            .buffer
            .as_ref()
            .ok_or("PipeWire added a buffer without memory")?;
        if spa_buffer.n_datas == 0 || spa_buffer.datas.is_null() {
            return Err("PipeWire added a buffer without data".into());
        }
        Ok(std::slice::from_raw_parts_mut(
            spa_buffer.datas,
            spa_buffer.n_datas as usize,
        ))
    }
}

/// Names `memory` in `data` as `type_`, with the chunk of `layout`.
fn fill(data: &mut sys::spa_data, type_: u32, flags: u32, fd: i64, layout: Layout) {
    data.type_ = type_;
    data.flags = flags;
    data.fd = fd;
    data.mapoffset = 0;
    data.maxsize = layout.size;
    data.data = ptr::null_mut();
    // SAFETY: PipeWire allocated the chunk with the data.
    if let Some(chunk) = unsafe { data.chunk.as_mut() } {
        // Never an empty chunk: some consumers take size 0 for "no data" (xdg-desktop-portal-wlr).
        *chunk = sys::spa_chunk {
            offset: layout.offset,
            size: layout.size,
            stride: layout.stride,
            flags: sys::SPA_CHUNK_FLAG_NONE as i32,
        };
    }
}

/// Makes the memfd of a frame in `negotiated`'s format and names it in `buffer`'s first data,
/// which must accept memfds.
///
/// # Safety
///
/// `buffer` must be a buffer PipeWire is adding, with its datas and chunks allocated.
unsafe fn attach_memfd(
    buffer: *mut pw::sys::pw_buffer,
    negotiated: &Negotiated,
) -> Result<(ShmBuffer, Layout), String> {
    // SAFETY: the caller vouches for the buffer.
    let data = &mut unsafe { datas(buffer) }?[0];
    if data.type_ & (1 << sys::SPA_DATA_MemFd) == 0 {
        return Err(format!(
            "PipeWire wants buffers of the data types {:#x}, not memfds",
            data.type_
        ));
    }
    let (width, height) = negotiated.size;
    let memory = ShmBuffer::new(width, height, negotiated.format.shm)
        .map_err(|err| format!("cannot make a {width}x{height} buffer for PipeWire: {err}"))?;
    let layout = Layout {
        offset: 0,
        size: memory.data_len() as u32,
        stride: memory.stride() as i32,
    };
    fill(
        data,
        sys::SPA_DATA_MemFd,
        sys::SPA_DATA_FLAG_READABLE | sys::SPA_DATA_FLAG_MAPPABLE,
        i64::from(memory.fd().as_raw_fd()),
        layout,
    );
    Ok((memory, layout))
}

/// Names the planes of `dmabuf` in `buffer`'s datas, one each, which must accept dma-bufs. They
/// are readable, not mappable: nobody should read a dma-buf through the CPU.
///
/// # Safety
///
/// `buffer` must be a buffer PipeWire is adding, with its datas and chunks allocated.
unsafe fn attach_dmabuf(buffer: *mut pw::sys::pw_buffer, dmabuf: &DmabufBuffer) -> Result<Vec<Layout>, String> {
    // SAFETY: the caller vouches for the buffer.
    let datas = unsafe { datas(buffer) }?;
    if datas.len() != dmabuf.planes().len() {
        return Err(format!(
            "PipeWire made buffers of {} datas for dma-bufs of {} planes",
            datas.len(),
            dmabuf.planes().len()
        ));
    }
    if let Some(data) = datas.iter().find(|data| data.type_ & (1 << sys::SPA_DATA_DmaBuf) == 0) {
        return Err(format!(
            "PipeWire wants buffers of the data types {:#x}, not dma-bufs",
            data.type_
        ));
    }
    let height = dmabuf.size().1;
    let mut layouts = Vec::new();
    for (data, plane) in datas.iter_mut().zip(dmabuf.planes()) {
        let layout = Layout {
            offset: plane.offset,
            size: plane.stride * height,
            stride: plane.stride as i32,
        };
        fill(
            data,
            sys::SPA_DATA_DmaBuf,
            sys::SPA_DATA_FLAG_READABLE,
            i64::from(plane.fd.as_raw_fd()),
            layout,
        );
        layouts.push(layout);
    }
    Ok(layouts)
}
