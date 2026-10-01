//! A blocking end of a link for tests and fakes (01 §13.2, §13.3; contract A12): the fake helpers
//! of Skarn's in-process tests (`FakeHelper`, `FakeAuth`) and the fake Skarn of the helpers' tests
//! are built on [`Peer`].
//!
//! Every wait is bounded by a timeout, so a test that expects a message that never comes fails
//! instead of hanging, and a peer that sends into a full socket on the test's own thread (while
//! Skarn, on the same thread, is not reading) times out rather than deadlocks.

use std::fmt;
use std::io::Write;
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::time::{Duration, Instant};

use rustix::event::{PollFd, PollFlags, Timespec};
use rustix::fs::{MemfdFlags, SealFlags};
use rustix::io::Errno;
use rustix::net::{AddressFamily, RecvFlags, SendFlags, SocketFlags, SocketType};

use crate::wire::{self, Frame, Message, Received, Receiver, WireError, WireMessage};

/// How long [`Peer`] waits by default for the socket to become readable or writable.
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(5);

/// What went wrong for a [`Peer`].
#[derive(Debug)]
pub enum PeerError {
    /// The other end broke a rule, or the socket failed.
    Wire(WireError),
    /// Nothing arrived (or the socket stayed full) for the whole timeout.
    Timeout,
    /// The other end closed the link.
    Closed,
}

impl fmt::Display for PeerError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            PeerError::Wire(err) => err.fmt(f),
            PeerError::Timeout => f.write_str("timed out"),
            PeerError::Closed => f.write_str("the link is closed"),
        }
    }
}

impl std::error::Error for PeerError {}

impl From<WireError> for PeerError {
    fn from(err: WireError) -> Self {
        PeerError::Wire(err)
    }
}

impl From<Errno> for PeerError {
    fn from(errno: Errno) -> Self {
        PeerError::Wire(WireError::Io(errno))
    }
}

/// `socketpair(AF_UNIX, SOCK_SEQPACKET | SOCK_CLOEXEC)`: the kind of link Skarn makes at a spawn.
pub fn socketpair() -> Result<(OwnedFd, OwnedFd), Errno> {
    rustix::net::socketpair(AddressFamily::UNIX, SocketType::SEQPACKET, SocketFlags::CLOEXEC, None)
}

/// A memfd holding `bytes`, sealed against shrinking, growing, writing and further seals: how the
/// helper hands Skarn an image (01 §5.6).
pub fn sealed_memfd(bytes: &[u8]) -> Result<OwnedFd, Errno> {
    let fd = rustix::fs::memfd_create("skarn-image", MemfdFlags::CLOEXEC | MemfdFlags::ALLOW_SEALING)?;
    let mut file = std::fs::File::from(fd);
    file.write_all(bytes)
        .map_err(|err| Errno::from_io_error(&err).unwrap_or(Errno::IO))?;
    let fd = OwnedFd::from(file);
    rustix::fs::fcntl_add_seals(
        &fd,
        SealFlags::SHRINK | SealFlags::GROW | SealFlags::WRITE | SealFlags::SEAL,
    )?;
    Ok(fd)
}

/// One end of a link, driven from a test's thread: sends messages, raw frames and packets, and
/// receives messages with a timeout.
pub struct Peer {
    socket: OwnedFd,
    rx: Receiver,
    timeout: Duration,
}

impl fmt::Debug for Peer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Peer")
            .field("socket", &self.socket)
            .field("rx", &self.rx)
            .finish()
    }
}

impl Peer {
    /// A new link: this peer and the other end's fd (what a test hands Skarn's
    /// `attach_for_test`, or a helper's `run`).
    pub fn pair() -> Result<(Peer, OwnedFd), Errno> {
        let (ours, theirs) = socketpair()?;
        Ok((Peer::new(ours), theirs))
    }

    /// A peer on an existing `SOCK_SEQPACKET` socket.
    pub fn new(socket: OwnedFd) -> Peer {
        Peer {
            socket,
            rx: Receiver::new(),
            timeout: DEFAULT_TIMEOUT,
        }
    }

    /// Changes how long sends and receives wait.
    pub fn set_timeout(&mut self, timeout: Duration) {
        self.timeout = timeout;
    }

    pub fn fd(&self) -> BorrowedFd<'_> {
        self.socket.as_fd()
    }

    /// Sends a message of a link with its fds (checked against what the type declares).
    pub fn send<T: WireMessage>(&self, msg: &T, fds: Vec<OwnedFd>) -> Result<(), PeerError> {
        self.send_frames(wire::encode_message(msg, fds)?)
    }

    /// Frames and sends arbitrary payload bytes as one message: for payloads no message type
    /// produces (garbage, trailing bytes, a wrong fd count).
    pub fn send_payload(&self, payload: &[u8], fds: Vec<OwnedFd>) -> Result<(), PeerError> {
        self.send_frames(wire::frames(payload, fds)?)
    }

    /// Sends frames, waiting for room before each.
    pub fn send_frames(&self, frames: Vec<Frame>) -> Result<(), PeerError> {
        let deadline = Instant::now() + self.timeout;
        for frame in &frames {
            self.wait_sent(deadline, |socket| wire::send_frame(socket, frame, SendFlags::DONTWAIT))?;
        }
        Ok(())
    }

    /// Sends `packet` as one packet, verbatim, with `fds`: for malformed frames (a bad header, a
    /// wrong `nfds`, an oversized packet).
    pub fn send_raw(&self, packet: &[u8], fds: &[BorrowedFd<'_>]) -> Result<(), PeerError> {
        let deadline = Instant::now() + self.timeout;
        self.wait_sent(deadline, |socket| {
            wire::send_packet(socket, packet, fds, SendFlags::DONTWAIT)
        })
    }

    fn wait_sent(
        &self,
        deadline: Instant,
        mut send: impl FnMut(BorrowedFd<'_>) -> Result<(), Errno>,
    ) -> Result<(), PeerError> {
        loop {
            match send(self.socket.as_fd()) {
                Ok(()) => return Ok(()),
                Err(Errno::AGAIN) => self.wait(PollFlags::OUT, deadline)?,
                Err(Errno::PIPE | Errno::CONNRESET) => return Err(PeerError::Closed),
                Err(errno) => return Err(errno.into()),
            }
        }
    }

    /// The next whole message, waiting at most the timeout.
    pub fn recv_message(&mut self) -> Result<Message, PeerError> {
        let deadline = Instant::now() + self.timeout;
        loop {
            match self.rx.recv(&self.socket, RecvFlags::DONTWAIT)? {
                Received::Message(message) => return Ok(message),
                Received::Partial { .. } => {}
                Received::WouldBlock => self.wait(PollFlags::IN, deadline)?,
                Received::Closed => return Err(PeerError::Closed),
            }
        }
    }

    /// The next message, decoded and its fds checked, waiting at most the timeout.
    pub fn recv<T: WireMessage>(&mut self) -> Result<(T, Vec<OwnedFd>), PeerError> {
        let message = self.recv_message()?;
        Ok(wire::decode_message(message)?)
    }

    /// The next message if one is already complete, without waiting.
    pub fn try_recv<T: WireMessage>(&mut self) -> Result<Option<(T, Vec<OwnedFd>)>, PeerError> {
        loop {
            match self.rx.recv(&self.socket, RecvFlags::DONTWAIT)? {
                Received::Message(message) => return Ok(Some(wire::decode_message(message)?)),
                Received::Partial { .. } => {}
                Received::WouldBlock => return Ok(None),
                Received::Closed => return Err(PeerError::Closed),
            }
        }
    }

    /// Whether the other end has closed the link, waiting at most the timeout for it (messages
    /// still queued before the end are dropped).
    pub fn wait_closed(&mut self) -> Result<(), PeerError> {
        loop {
            match self.recv_message() {
                Ok(_) => {}
                Err(PeerError::Closed | PeerError::Wire(WireError::Io(Errno::CONNRESET))) => return Ok(()),
                Err(err) => return Err(err),
            }
        }
    }

    /// Closes this end (a helper crashing, from the other end's view).
    pub fn close(self) {}

    fn wait(&self, flags: PollFlags, deadline: Instant) -> Result<(), PeerError> {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(PeerError::Timeout);
        }
        let timeout = Timespec::try_from(left).unwrap_or(Timespec {
            tv_sec: i64::MAX,
            tv_nsec: 0,
        });
        let mut fds = [PollFd::new(&self.socket, flags)];
        match rustix::event::poll(&mut fds, Some(&timeout)) {
            Ok(0) => Err(PeerError::Timeout),
            // Readable, writable, or hung up: the next call says which.
            Ok(_) | Err(Errno::INTR) => Ok(()),
            Err(errno) => Err(errno.into()),
        }
    }
}
