//! One PipeWire stream: the video source node a cast publishes.
//!
//! The stream connects as an output that drives its own graph and allocates its own buffers
//! (`DRIVER | ALLOC_BUFFERS`), offering what [`Offer`] says. PipeWire then runs it through its
//! states: `Paused` once the node exists (its id and `object.serial` are what Start reports),
//! and, once a consumer linked to it, `param_changed(Format)` with the format the consumer
//! chose; the stream answers with its buffer and metadata params ([`params::after_format`]).
//! PipeWire adds the buffers, and for each one the stream makes a memfd of a whole frame and
//! hands PipeWire its fd ([`Change::BufferAdded`] gives the memory to the cast, which names it
//! to Skarn as the `wl_buffer` the capture writes into). Then the stream is `Streaming`.
//!
//! Buffers go round: the cast [dequeues](Stream::dequeue) one, has the capture write a frame
//! into it, and [queues](Stream::queue) it with its metadata ([`meta`]), which also starts the
//! graph cycle that hands it to the consumer (`trigger_process`: the stream is the driver, and
//! nothing runs a cycle otherwise). The consumer gives it back, and it can be dequeued again.
//! A new [offer](Stream::set_offer) (the capture's size changed) makes the consumer choose
//! afresh; PipeWire then removes the buffers and adds new ones.
//!
//! The node is `node.reliable`. Consumers whose `process` does not run on PipeWire's realtime
//! thread (most applications) are asynchronous followers since PipeWire 1.2: they read what the
//! driver produced in the *previous* cycle. A driver that runs a cycle per frame would
//! thus show every frame one frame late, and the last one of a burst only with the next
//! change, and recycle a buffer before the consumer read it. A reliable driver (PipeWire 1.6)
//! hands its buffers over in the cycle that produced them, and gets them back only once they
//! were read. Older daemons ignore the property and have the lag.
//!
//! PipeWire's callbacks run inside its loop iteration and get only this stream's [`Shared`]
//! state (03 §5.4): they record what happened as [`Change`]s, which the cast takes and acts on
//! once the iteration returned, with the whole media state at hand. Inside a callback the
//! stream only answers PipeWire (`update_params`), and never holds its state borrowed while it
//! calls PipeWire, which may call back at once: `trigger_process` runs the stream's cycle
//! before it returns.
//!
//! Dropped, the stream goes in the order 03 §5.4 rule 4 sets: its listener, then the
//! connection to its node, then the stream itself. The memfds are the cast's to close after
//! that.

use std::cell::RefCell;
use std::collections::HashSet;
use std::fmt;
use std::os::fd::AsRawFd;
use std::ptr::{self, NonNull};
use std::rc::Rc;

use ::pipewire as pw;
use pw::properties::properties;
use pw::spa::sys;
use pw::spa::utils::Direction;
use pw::stream::{StreamFlags, StreamListener, StreamRc, StreamState};

use super::meta::{self, FrameMeta};
use super::params::{self, Negotiated, Offer};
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
    /// PipeWire added a buffer, whose memory the stream made and whose fd PipeWire hands on.
    /// The memory must stay open until the buffer is removed.
    BufferAdded(BufferId, ShmBuffer),
    /// PipeWire removed a buffer: it can go, with its memory.
    BufferRemoved(BufferId),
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
            Change::Failed(reason) => write!(f, "Failed({reason:?})"),
        }
    }
}

/// What the callbacks keep: all they may touch.
#[derive(Debug, Default)]
struct Shared {
    changes: Vec<Change>,
    negotiated: Option<Negotiated>,
    /// Whether the stream is `Streaming`.
    streaming: bool,
    node: Option<Node>,
    /// The buffers the stream holds: dequeued, and neither queued nor removed since.
    dequeued: HashSet<BufferId>,
}

impl Shared {
    fn fail(&mut self, reason: String) {
        tracing::warn!("{reason}");
        self.changes.push(Change::Failed(reason));
    }
}

/// One stream (see the module documentation).
pub struct Stream {
    stream: StreamRc,
    /// `None` once dropped, which it is first.
    listener: Option<StreamListener<Rc<RefCell<Shared>>>>,
    shared: Rc<RefCell<Shared>>,
    offer: Offer,
}

impl fmt::Debug for Stream {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Stream")
            .field("offer", &self.offer)
            .field("shared", &self.shared)
            .finish_non_exhaustive()
    }
}

impl Stream {
    /// Creates a stream on `core` described as `description` (the node description consumers
    /// show) and connects it with `offer`.
    pub fn new(core: &pw::core::CoreRc, description: &str, offer: Offer) -> Result<Stream, pw::Error> {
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
        let shared = Rc::new(RefCell::new(Shared::default()));
        let listener = stream
            .add_local_listener_with_user_data(shared.clone())
            .state_changed(state_changed)
            .param_changed(param_changed)
            .add_buffer(add_buffer)
            .remove_buffer(remove_buffer)
            .register()?;
        let formats = offer.enum_formats();
        stream.connect(
            Direction::Output,
            None,
            StreamFlags::DRIVER | StreamFlags::ALLOC_BUFFERS,
            &mut params::pods(&formats),
        )?;
        tracing::debug!(
            "PipeWire stream {description:?} offers {}x{} at up to {} frames a second in {}",
            offer.size.0,
            offer.size.1,
            offer.max_fps,
            format_names(&offer)
        );
        Ok(Stream {
            stream,
            listener: Some(listener),
            shared,
            offer,
        })
    }

    /// The node, once PipeWire made it (the stream reached `Paused`).
    pub fn node(&self) -> Option<Node> {
        self.shared.borrow().node
    }

    /// What the stream offers.
    pub fn offer(&self) -> &Offer {
        &self.offer
    }

    /// Offers `offer` instead: consumers choose a format afresh, and PipeWire replaces the
    /// buffers when the format changes.
    pub fn set_offer(&mut self, offer: Offer) -> Result<(), pw::Error> {
        let formats = offer.enum_formats();
        self.stream.update_params(&mut params::pods(&formats))?;
        tracing::debug!(
            "PipeWire stream renegotiates: {}x{} at up to {} frames a second in {}",
            offer.size.0,
            offer.size.1,
            offer.max_fps,
            format_names(&offer)
        );
        self.offer = offer;
        Ok(())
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
        let buffer = NonNull::new(unsafe { self.stream.dequeue_raw_buffer() }).map(BufferId)?;
        self.shared.borrow_mut().dequeued.insert(buffer);
        Some(buffer)
    }

    /// Hands `buffer`, which holds a whole frame, to the consumer with `meta`, and runs the
    /// graph cycle that delivers it. Returns false, doing nothing, for a buffer the stream does
    /// not hold (removed, or queued already).
    pub fn queue(&self, buffer: BufferId, meta: &FrameMeta) -> bool {
        if !self.shared.borrow_mut().dequeued.remove(&buffer) {
            return false;
        }
        let raw = buffer.0.as_ptr();
        // SAFETY: the buffer was added and not removed, and the stream holds it: its spa_buffer,
        // datas and metas are PipeWire's valid memory, and nobody else touches them now.
        unsafe {
            let spa_buffer = (*raw).buffer;
            if let Some(data) = spa_buffer.as_ref().filter(|spa| spa.n_datas > 0).map(|spa| spa.datas)
                && let Some(chunk) = (*data).chunk.as_mut()
            {
                // The whole frame, in the layout `add_buffer` gave it (a consumer may have
                // written into the chunk meanwhile).
                chunk.offset = 0;
                chunk.size = (*data).maxsize;
                chunk.flags = sys::SPA_CHUNK_FLAG_NONE as i32;
            }
            meta::write(spa_buffer, meta);
            self.stream.queue_raw_buffer(raw);
        }
        // The cycle runs before this returns, and PipeWire's callbacks with it: the state is
        // not borrowed here.
        if let Err(err) = self.stream.trigger_process() {
            tracing::warn!("PipeWire refused to run the stream's cycle: {err}");
        }
        true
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

/// The layouts of `offer` for the log.
fn format_names(offer: &Offer) -> String {
    let names: Vec<String> = offer.formats.iter().map(|format| format.name()).collect();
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
        Ok(negotiated) => negotiated,
        Err(err) => {
            shared
                .borrow_mut()
                .fail(format!("a consumer chose a format the portal cannot deliver: {err}"));
            return;
        }
    };
    tracing::info!(
        "a consumer chose {} {}x{} at up to {} frames a second",
        negotiated.format.name(),
        negotiated.size.0,
        negotiated.size.1,
        negotiated.max_fps.map_or("any number of".into(), |fps| fps.to_string())
    );
    {
        let mut shared = shared.borrow_mut();
        shared.negotiated = Some(negotiated);
        shared.changes.push(Change::Format(Some(negotiated)));
    }
    // Not borrowed: PipeWire may call back while it takes these.
    let after = params::after_format(&negotiated);
    if let Err(err) = stream.update_params(&mut params::pods(&after)) {
        shared
            .borrow_mut()
            .fail(format!("PipeWire refused the stream's buffer params: {err}"));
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
    // SAFETY: PipeWire hands a valid buffer whose datas it allocated, ours to fill in now.
    match unsafe { attach_memfd(buffer, &negotiated) } {
        Ok(memory) => shared.changes.push(Change::BufferAdded(id, memory)),
        Err(err) => shared.fail(err),
    }
}

fn remove_buffer(_stream: &pw::stream::Stream, shared: &mut Rc<RefCell<Shared>>, buffer: *mut pw::sys::pw_buffer) {
    let Some(id) = NonNull::new(buffer).map(BufferId) else {
        return;
    };
    // SAFETY: the buffer is valid until this callback returns; its fd is ours and closes when
    // the cast drops the memory, so PipeWire must not think it still names it.
    unsafe {
        let spa_buffer = (*buffer).buffer;
        if let Some(spa_buffer) = spa_buffer.as_ref().filter(|spa| spa.n_datas > 0) {
            (*spa_buffer.datas).fd = -1;
        }
    }
    let mut shared = shared.borrow_mut();
    shared.dequeued.remove(&id);
    shared.changes.push(Change::BufferRemoved(id));
}

/// Makes the memfd of a frame in `negotiated`'s format and names it in `buffer`'s first data,
/// which must accept memfds.
///
/// # Safety
///
/// `buffer` must be a buffer PipeWire is adding, with its datas and chunks allocated.
unsafe fn attach_memfd(buffer: *mut pw::sys::pw_buffer, negotiated: &Negotiated) -> Result<ShmBuffer, String> {
    // SAFETY: the caller vouches for the buffer.
    let data = unsafe {
        let spa_buffer = (*buffer)
            .buffer
            .as_ref()
            .ok_or("PipeWire added a buffer without memory")?;
        if spa_buffer.n_datas == 0 {
            return Err("PipeWire added a buffer without data".into());
        }
        &mut *spa_buffer.datas
    };
    if data.type_ & (1 << sys::SPA_DATA_MemFd) == 0 {
        return Err(format!(
            "PipeWire wants buffers of the data types {:#x}, not memfds",
            data.type_
        ));
    }
    let (width, height) = negotiated.size;
    let memory = ShmBuffer::new(width, height, negotiated.format.shm)
        .map_err(|err| format!("cannot make a {width}x{height} buffer for PipeWire: {err}"))?;
    data.type_ = sys::SPA_DATA_MemFd;
    data.flags = sys::SPA_DATA_FLAG_READABLE | sys::SPA_DATA_FLAG_MAPPABLE;
    data.fd = i64::from(memory.fd().as_raw_fd());
    data.mapoffset = 0;
    data.maxsize = memory.data_len() as u32;
    data.data = ptr::null_mut();
    // SAFETY: PipeWire allocated the chunk with the data.
    if let Some(chunk) = unsafe { data.chunk.as_mut() } {
        // Never an empty chunk: some consumers take size 0 for "no data" (xdg-desktop-portal-wlr).
        *chunk = sys::spa_chunk {
            offset: 0,
            size: data.maxsize,
            stride: memory.stride() as i32,
            flags: sys::SPA_CHUNK_FLAG_NONE as i32,
        };
    }
    Ok(memory)
}
