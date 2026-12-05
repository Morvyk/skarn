//! One end of a helper's link in Skarn (01 §4.3): the `SOCK_SEQPACKET` socket, its reassembly
//! and its outbound queue.
//!
//! The socket is non-blocking and read from the event loop as a level-triggered source; the owner
//! registers it ([`Link::fd`]) and calls [`Link::read`] from the callback. A read stops at a budget
//! of frames, bytes and fds, so a flooding helper cannot starve input or rendering: the source is
//! level-triggered, so what is left is read on the next turn. Writes never wait either: what the
//! socket does not take stays queued, and the owner watches for writability only while something
//! is queued. The queue is bounded, and a helper that takes nothing from a non-empty queue for
//! [`STUCK_AFTER`] is stuck.
//!
//! The link knows frames and messages, not what they mean: decoding into a link's envelope, the
//! handshake and every rule of the protocol are the owner's, so the same type carries the panel
//! link and the auth link.

use std::{
    collections::VecDeque,
    fmt, io,
    os::fd::OwnedFd,
    sync::Arc,
    time::{Duration, Instant},
};

use rustix::{io::Errno, net::RecvFlags, net::SendFlags};
use skarn_panel_proto::wire::{self, Frame, Message, Received, Receiver, WireError, WireMessage};
use smithay::reexports::calloop::{LoopHandle, RegistrationToken};

/// The most frames one read takes before the loop moves on (01 §4.3).
pub const READ_FRAMES: usize = 256;
/// The most payload bytes one read takes.
pub const READ_BYTES: usize = 2 * 1024 * 1024;
/// The most fds (memfds, pipes) one read takes.
pub const READ_FDS: usize = 16;
/// The most bytes the outbound queue holds: Skarn sends only in answer to the user or to the
/// helper, so a queue this long means the helper stopped reading.
pub const OUT_BYTES: usize = 1024 * 1024;
/// The most frames the outbound queue holds.
pub const OUT_FRAMES: usize = 4096;
/// How long a non-empty outbound queue may go without the helper taking any of it.
pub const STUCK_AFTER: Duration = Duration::from_secs(10);

/// How a link ended.
#[derive(Debug)]
pub enum LinkEnd {
    /// The helper closed its end between two messages (it exited, or crashed).
    Closed,
    /// The socket failed or the helper broke a rule of the wire (01 §4.5).
    Wire(WireError),
}

impl fmt::Display for LinkEnd {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            LinkEnd::Closed => f.write_str("the helper closed the link"),
            LinkEnd::Wire(err) => err.fmt(f),
        }
    }
}

/// What one [`Link::read`] took from the socket.
#[derive(Debug, Default)]
pub struct Read {
    /// Whole messages, in order.
    pub messages: Vec<Message>,
    /// Packets read, whole messages or parts of one.
    pub packets: u64,
    /// Set when the link ended during the read; the messages before the end still count.
    pub end: Option<LinkEnd>,
}

/// Why a message could not be queued.
#[derive(Debug)]
pub enum QueueError {
    /// It cannot be framed (too large, the wrong fds): a bug on Skarn's side.
    Wire(WireError),
    /// The queue is full: the helper stopped reading.
    Full,
}

impl fmt::Display for QueueError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            QueueError::Wire(err) => err.fmt(f),
            QueueError::Full => write!(
                f,
                "the outbound queue is full ({OUT_FRAMES} frames or {OUT_BYTES} bytes)"
            ),
        }
    }
}

/// One helper's link: its socket, the reassembly of what it sends and what waits to go out.
pub struct Link {
    /// The process (or test peer) the link belongs to, so that the callbacks of a link that was
    /// replaced do nothing.
    pub serial: u64,
    socket: Arc<OwnedFd>,
    /// A duplicate of the socket for the write source: epoll refuses a second registration of
    /// the same fd, which the read source holds.
    writer: Arc<OwnedFd>,
    rx: Receiver,
    /// The read source.
    pub read_token: Option<RegistrationToken>,
    /// The write source, registered only while something is queued.
    pub write_token: Option<RegistrationToken>,
    out: VecDeque<Frame>,
    out_bytes: usize,
    /// Since when the queue has been non-empty with nothing taken.
    waiting_since: Option<Instant>,
}

impl fmt::Debug for Link {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Link")
            .field("serial", &self.serial)
            .field("queued", &self.out.len())
            .field("queued_bytes", &self.out_bytes)
            .finish()
    }
}

impl Link {
    /// A link over `socket`, Skarn's end of a `SOCK_SEQPACKET` pair, made non-blocking here.
    pub fn new(socket: OwnedFd, serial: u64) -> io::Result<Link> {
        rustix::io::ioctl_fionbio(&socket, true)?;
        Ok(Link {
            serial,
            writer: Arc::new(socket.try_clone()?),
            socket: Arc::new(socket),
            rx: Receiver::new(),
            read_token: None,
            write_token: None,
            out: VecDeque::new(),
            out_bytes: 0,
            waiting_since: None,
        })
    }

    /// The socket, for the event loop's sources.
    pub fn fd(&self) -> Arc<OwnedFd> {
        self.socket.clone()
    }

    /// The socket's duplicate, for the write source.
    pub fn write_fd(&self) -> Arc<OwnedFd> {
        self.writer.clone()
    }

    /// Reads what the socket holds, up to [`READ_FRAMES`] frames, [`READ_BYTES`] bytes and
    /// [`READ_FDS`] fds.
    pub fn read(&mut self) -> Read {
        let mut read = Read::default();
        let (mut frames, mut bytes, mut fds) = (0usize, 0usize, 0usize);
        while frames < READ_FRAMES && bytes < READ_BYTES && fds < READ_FDS {
            match self.rx.recv(&*self.socket, RecvFlags::DONTWAIT) {
                Ok(Received::Message(message)) => {
                    read.packets += 1;
                    frames += 1;
                    // A message of several frames counts its whole length here, on top of its
                    // earlier frames: the budget errs on the short side.
                    bytes += message.bytes.len();
                    fds += message.fds.len();
                    read.messages.push(message);
                }
                Ok(Received::Partial { bytes: len }) => {
                    read.packets += 1;
                    frames += 1;
                    bytes += len;
                }
                Ok(Received::WouldBlock) => break,
                Ok(Received::Closed) => {
                    read.end = Some(LinkEnd::Closed);
                    break;
                }
                Err(err) => {
                    read.end = Some(match err {
                        WireError::Io(Errno::CONNRESET) => LinkEnd::Closed,
                        err => LinkEnd::Wire(err),
                    });
                    break;
                }
            }
        }
        read
    }

    /// Queues `msg` with `fds`; [`Link::flush`] sends it.
    pub fn queue<T: WireMessage>(&mut self, msg: &T, fds: Vec<OwnedFd>, now: Instant) -> Result<(), QueueError> {
        let frames = wire::encode_message(msg, fds).map_err(QueueError::Wire)?;
        let bytes: usize = frames.iter().map(|frame| frame.bytes.len()).sum();
        if self.out.len() + frames.len() > OUT_FRAMES || self.out_bytes + bytes > OUT_BYTES {
            return Err(QueueError::Full);
        }
        if self.out.is_empty() {
            self.waiting_since = Some(now);
        }
        self.out_bytes += bytes;
        self.out.extend(frames);
        Ok(())
    }

    /// Whether something waits to be sent.
    pub fn has_queued(&self) -> bool {
        !self.out.is_empty()
    }

    /// Sends as much of the queue as the socket takes: the number of packets sent, or the error
    /// that ended the link (`EPIPE` when the helper went away).
    pub fn flush(&mut self, now: Instant) -> Result<u64, Errno> {
        let mut sent = 0;
        while let Some(frame) = self.out.front() {
            match wire::send_frame(&*self.socket, frame, SendFlags::DONTWAIT) {
                Ok(()) => {
                    self.out_bytes -= frame.bytes.len();
                    // Dropping the frame closes Skarn's copies of its fds.
                    self.out.pop_front();
                    sent += 1;
                }
                Err(Errno::AGAIN) => break,
                Err(errno) => return Err(errno),
            }
        }
        if sent > 0 {
            self.waiting_since = (!self.out.is_empty()).then_some(now);
        }
        Ok(sent)
    }

    /// When the helper counts as stuck unless it takes some of the queue: `None` while nothing
    /// is queued.
    pub fn stuck_at(&self) -> Option<Instant> {
        self.waiting_since.map(|since| since + STUCK_AFTER)
    }

    /// Removes the link's sources from the event loop. `read` is false when the read source is
    /// removing itself (its callback returns `PostAction::Remove`).
    pub fn remove_sources<D>(&mut self, handle: &LoopHandle<'static, D>, read: bool) {
        if let Some(token) = self.read_token.take() {
            if read {
                handle.remove(token);
            }
        }
        if let Some(token) = self.write_token.take() {
            handle.remove(token);
        }
    }
}

#[cfg(test)]
mod tests {
    use skarn_panel_proto::{
        panel::{ToHelper, ToSkarn, WatchSet},
        testing::Peer,
    };

    use super::*;

    #[test]
    fn a_read_stops_at_the_frame_budget_and_takes_the_rest_next_time() {
        let (peer, fd) = Peer::pair().unwrap();
        let mut link = Link::new(fd, 1).unwrap();
        // More than the socket holds at once: sent from a thread while the link reads.
        let sender = std::thread::spawn(move || {
            for seq in 0..1000u64 {
                peer.send(&ToSkarn::Done { seq }, Vec::new()).unwrap();
            }
            peer
        });
        let mut messages = Vec::new();
        while messages.len() < 1000 {
            let read = link.read();
            assert!(read.end.is_none());
            assert!(read.messages.len() <= READ_FRAMES, "{} in one read", read.messages.len());
            assert_eq!(read.packets, read.messages.len() as u64);
            messages.extend(read.messages);
        }
        let peer = sender.join().unwrap();
        let (last, _) = wire::decode_message::<ToSkarn>(messages.pop().unwrap()).unwrap();
        assert_eq!(last, ToSkarn::Done { seq: 999 });

        // The end shows once every copy of the peer's socket is closed, and a child another
        // test forks holds one until it execs.
        peer.close();
        let give_up = Instant::now() + Duration::from_secs(5);
        loop {
            match link.read().end {
                Some(LinkEnd::Closed) => break,
                None if Instant::now() < give_up => std::thread::sleep(Duration::from_millis(1)),
                end => panic!("the link did not end as closed: {end:?}"),
            }
        }
    }

    #[test]
    fn what_the_socket_does_not_take_stays_queued_until_it_is_read() {
        let (mut peer, fd) = Peer::pair().unwrap();
        let mut link = Link::new(fd, 1).unwrap();
        let now = Instant::now();
        assert_eq!(link.stuck_at(), None);
        let mut queued = 0;
        // Far more than a socket buffer holds, well under the queue's bounds.
        for _ in 0..2000 {
            link.queue(&ToHelper::Watch(WatchSet::STATS), Vec::new(), now).unwrap();
            queued += 1;
        }
        let sent = link.flush(now).unwrap();
        assert!(sent > 0 && sent < queued, "{sent} of {queued} fit");
        assert_eq!(
            link.stuck_at(),
            Some(now + STUCK_AFTER),
            "nothing taken yet, measured from the queueing"
        );
        let mut received = 0;
        while received < queued {
            while let Some((message, _)) = peer.try_recv::<ToHelper>().unwrap() {
                assert_eq!(message, ToHelper::Watch(WatchSet::STATS));
                received += 1;
            }
            link.flush(now + Duration::from_secs(1)).unwrap();
        }
        assert!(!link.has_queued());
        assert_eq!(link.stuck_at(), None);
    }

    #[test]
    fn the_queue_is_bounded() {
        let (_peer, fd) = Peer::pair().unwrap();
        let mut link = Link::new(fd, 1).unwrap();
        let now = Instant::now();
        for _ in 0..OUT_FRAMES {
            link.queue(&ToHelper::Shutdown, Vec::new(), now).unwrap();
        }
        assert!(matches!(
            link.queue(&ToHelper::Shutdown, Vec::new(), now),
            Err(QueueError::Full)
        ));
        // A message with fds its type does not declare is refused, not sent.
        let (a, _b) = skarn_panel_proto::testing::socketpair().unwrap();
        let (_peer, fd) = Peer::pair().unwrap();
        let mut link = Link::new(fd, 2).unwrap();
        assert!(matches!(
            link.queue(&ToHelper::Watch(WatchSet::empty()), vec![a], now),
            Err(QueueError::Wire(WireError::FdCountMismatch { .. }))
        ));
    }
}
