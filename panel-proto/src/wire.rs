//! Framing, reassembly, the limits, file descriptors, encoding and decoding (01 §4.1–§4.2, §4.5).
//!
//! A link is one `SOCK_SEQPACKET` socket, which keeps packet boundaries and binds the fds of an
//! `SCM_RIGHTS` message to exactly one packet. A **frame** is one packet: a 4-byte
//! [`FrameHeader`] and at most [`MAX_FRAME_PAYLOAD`] bytes of payload. A **message** is the
//! concatenation of the payloads of its frames up to the first frame without [`FrameHeader::MORE`];
//! its fds (at most [`MAX_FDS_PER_MESSAGE`]) travel on that last frame. The payload is postcard.
//!
//! Every rule broken by the peer is a [`WireError`], never a panic: the link's owner ends the link
//! and restarts the helper through its policy (01 §4.5). Received fds are wrapped in `OwnedFd`
//! before anything is checked, so every error path closes them.
//!
//! Every byte buffer here is zeroed when it is dropped or reused: the auth link carries passwords
//! (01 §6.5, contract A27), and zeroing the panel link's buffers as well keeps one code path.

use std::fmt;
use std::io::{IoSlice, IoSliceMut};
use std::mem::MaybeUninit;
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};

use rustix::io::Errno;
use rustix::net::{
    RecvAncillaryBuffer, RecvAncillaryMessage, RecvFlags, ReturnFlags, SendAncillaryBuffer, SendAncillaryMessage,
    SendFlags,
};
use serde::Serialize;
use serde::de::DeserializeOwned;
use zeroize::{Zeroize, Zeroizing};

/// Bytes of [`FrameHeader`] at the start of every frame.
pub const FRAME_HEADER: usize = 4;
/// The largest frame, header included. A larger packet arrives truncated and is an error.
pub const MAX_FRAME: usize = 64 * 1024;
/// The payload one frame carries at most.
pub const MAX_FRAME_PAYLOAD: usize = MAX_FRAME - FRAME_HEADER;
/// The largest message: the reassembled postcard bytes.
pub const MAX_MESSAGE: usize = 4 * 1024 * 1024;
/// The fds one message carries at most; the receive buffer has room for exactly this many, so a
/// peer that sends more is caught by `MSG_CTRUNC` (the kernel closes the ones that did not fit).
pub const MAX_FDS_PER_MESSAGE: usize = 4;

/// The 4 bytes in front of every frame's payload.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FrameHeader {
    /// Bit 0 is [`FrameHeader::MORE`]; every other bit must be 0.
    pub flags: u8,
    /// The fds attached to this frame; non-zero only on a message's last frame.
    pub nfds: u8,
    /// Must be 0.
    pub reserved: u16,
}

impl FrameHeader {
    /// Another frame of this message follows.
    pub const MORE: u8 = 1;

    /// The header as it goes on the wire: `flags`, `nfds`, then `reserved` little-endian.
    pub fn to_bytes(self) -> [u8; FRAME_HEADER] {
        let [low, high] = self.reserved.to_le_bytes();
        [self.flags, self.nfds, low, high]
    }

    /// Reads and checks the header at the start of `packet`.
    pub fn parse(packet: &[u8]) -> Result<FrameHeader, WireError> {
        let Some(bytes) = packet.get(..FRAME_HEADER) else {
            return Err(WireError::FrameTooShort(packet.len()));
        };
        let header = FrameHeader {
            flags: bytes[0],
            nfds: bytes[1],
            reserved: u16::from_le_bytes([bytes[2], bytes[3]]),
        };
        if header.flags & !Self::MORE != 0 {
            return Err(WireError::UnknownFlags(header.flags));
        }
        if header.reserved != 0 {
            return Err(WireError::ReservedNotZero(header.reserved));
        }
        Ok(header)
    }

    /// Whether another frame of the message follows this one.
    pub fn more(self) -> bool {
        self.flags & Self::MORE != 0
    }
}

/// How many fds a message carries (01 §4.2): every message type declares it, and a message that
/// arrives with another count is a protocol error.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FdCount {
    Exactly(u8),
    /// `min..=max`.
    Between(u8, u8),
}

impl FdCount {
    /// No fds: every message but the few that carry memfds or pipes.
    pub const NONE: FdCount = FdCount::Exactly(0);

    /// Whether `n` fds are what this declares.
    pub fn allows(self, n: usize) -> bool {
        match self {
            FdCount::Exactly(count) => n == usize::from(count),
            FdCount::Between(min, max) => (usize::from(min)..=usize::from(max)).contains(&n),
        }
    }
}

impl fmt::Display for FdCount {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            FdCount::Exactly(count) => write!(f, "{count}"),
            FdCount::Between(min, max) => write!(f, "{min}..={max}"),
        }
    }
}

/// A message type of a link: the four envelopes (`ToSkarn`, `ToHelper`, `ToAuth`, `FromAuth`)
/// implement it (PROTO.2).
pub trait WireMessage: Serialize + DeserializeOwned {
    /// The fds this message carries.
    fn fds(&self) -> FdCount {
        FdCount::NONE
    }

    /// The variant's name, for logs: links log this, never a message's content (01 §6.5).
    fn kind(&self) -> &'static str;
}

/// A broken rule of the wire (01 §4.5), or the socket failing: every variant ends the link. A
/// socket with nothing to read and a peer that closed between messages are not errors (see
/// [`Received`]).
#[derive(Debug)]
pub enum WireError {
    /// The socket failed (`EPIPE`, `ECONNRESET`, …).
    Io(Errno),
    /// The peer closed the link in the middle of a message.
    ClosedMidMessage,
    /// A packet did not fit in [`MAX_FRAME`] bytes (`MSG_TRUNC`).
    FrameTooLarge,
    /// A packet shorter than its header (but not empty: an empty read is the end of the link).
    FrameTooShort(usize),
    /// A flag bit other than [`FrameHeader::MORE`].
    UnknownFlags(u8),
    /// A non-zero `reserved` field.
    ReservedNotZero(u16),
    /// The control data was truncated (`MSG_CTRUNC`): more fds than [`MAX_FDS_PER_MESSAGE`].
    FdsTruncated,
    /// The header's `nfds` is not the number of fds that came with the packet.
    FdCountHeader { header: u8, received: usize },
    /// Fds on a frame with [`FrameHeader::MORE`].
    FdsOnNonFinalFrame,
    /// More fds than [`MAX_FDS_PER_MESSAGE`] in one message (sending).
    TooManyFds(usize),
    /// A message larger than [`MAX_MESSAGE`] (received so far, or to be sent).
    MessageTooLarge(usize),
    /// The fds do not match what the message type declares.
    FdCountMismatch {
        kind: &'static str,
        expected: FdCount,
        received: usize,
    },
    /// Postcard could not encode the message.
    Encode(postcard::Error),
    /// Postcard could not decode the message (a bad variant, a bad length, a bound broken while
    /// decoding such as a secret longer than 1 KiB, …).
    Decode(postcard::Error),
    /// Bytes left after the message.
    TrailingBytes(usize),
}

impl WireError {
    /// A short name for logs and counters.
    pub fn kind(&self) -> &'static str {
        match self {
            WireError::Io(_) => "io",
            WireError::ClosedMidMessage => "closed-mid-message",
            WireError::FrameTooLarge => "frame-too-large",
            WireError::FrameTooShort(_) => "frame-too-short",
            WireError::UnknownFlags(_) => "unknown-flags",
            WireError::ReservedNotZero(_) => "reserved-not-zero",
            WireError::FdsTruncated => "fds-truncated",
            WireError::FdCountHeader { .. } => "fd-count-header",
            WireError::FdsOnNonFinalFrame => "fds-on-non-final-frame",
            WireError::TooManyFds(_) => "too-many-fds",
            WireError::MessageTooLarge(_) => "message-too-large",
            WireError::FdCountMismatch { .. } => "fd-count-mismatch",
            WireError::Encode(_) => "encode",
            WireError::Decode(_) => "decode",
            WireError::TrailingBytes(_) => "trailing-bytes",
        }
    }
}

impl fmt::Display for WireError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            WireError::Io(errno) => write!(f, "the link failed: {errno}"),
            WireError::ClosedMidMessage => write!(f, "the link closed in the middle of a message"),
            WireError::FrameTooLarge => write!(f, "a frame is larger than {MAX_FRAME} bytes"),
            WireError::FrameTooShort(len) => write!(f, "a frame of {len} bytes has no complete header"),
            WireError::UnknownFlags(flags) => write!(f, "unknown frame flags {flags:#04x}"),
            WireError::ReservedNotZero(value) => write!(f, "a frame's reserved field is {value:#06x}"),
            WireError::FdsTruncated => write!(f, "more than {MAX_FDS_PER_MESSAGE} fds on a frame"),
            WireError::FdCountHeader { header, received } => {
                write!(f, "a frame's header says {header} fds but {received} came with it")
            }
            WireError::FdsOnNonFinalFrame => write!(f, "fds on a frame that is not a message's last"),
            WireError::TooManyFds(count) => write!(f, "{count} fds for one message (at most {MAX_FDS_PER_MESSAGE})"),
            WireError::MessageTooLarge(len) => write!(f, "a message of {len} bytes or more (at most {MAX_MESSAGE})"),
            WireError::FdCountMismatch {
                kind,
                expected,
                received,
            } => {
                write!(f, "{kind} carries {expected} fds, not {received}")
            }
            WireError::Encode(err) => write!(f, "cannot encode a message: {err}"),
            WireError::Decode(err) => write!(f, "cannot decode a message: {err}"),
            WireError::TrailingBytes(len) => write!(f, "{len} bytes after a message"),
        }
    }
}

impl std::error::Error for WireError {}

impl From<Errno> for WireError {
    fn from(errno: Errno) -> Self {
        WireError::Io(errno)
    }
}

/// One packet ready to send.
pub struct Frame {
    /// Header and payload.
    pub bytes: Zeroizing<Vec<u8>>,
    /// Non-empty only on a message's last frame.
    pub fds: Vec<OwnedFd>,
}

impl Frame {
    /// The header of this frame.
    pub fn header(&self) -> FrameHeader {
        // Built by `frames`, so the header is there and valid.
        FrameHeader {
            flags: self.bytes[0],
            nfds: self.bytes[1],
            reserved: 0,
        }
    }
}

impl fmt::Debug for Frame {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Never the payload: it may hold a secret.
        f.debug_struct("Frame")
            .field("len", &self.bytes.len())
            .field("fds", &self.fds.len())
            .finish()
    }
}

/// A postcard `Flavor` writing into a vector that zeroes every buffer it outgrows and refuses to
/// grow past [`MAX_MESSAGE`], so an encoded secret leaves no copy in freed memory.
struct ZeroingVec(Zeroizing<Vec<u8>>);

impl ZeroingVec {
    fn reserve(&mut self, more: usize) -> postcard::Result<()> {
        let needed = self.0.len() + more;
        if needed > MAX_MESSAGE {
            return Err(postcard::Error::SerializeBufferFull);
        }
        if needed > self.0.capacity() {
            let capacity = needed.max(self.0.capacity() * 2).clamp(256, MAX_MESSAGE);
            let mut grown = Zeroizing::new(Vec::with_capacity(capacity));
            grown.extend_from_slice(&self.0);
            // The old buffer is zeroed as it is dropped here.
            self.0 = grown;
        }
        Ok(())
    }
}

impl postcard::ser_flavors::Flavor for ZeroingVec {
    type Output = Zeroizing<Vec<u8>>;

    fn try_extend(&mut self, data: &[u8]) -> postcard::Result<()> {
        self.reserve(data.len())?;
        self.0.extend_from_slice(data);
        Ok(())
    }

    fn try_push(&mut self, data: u8) -> postcard::Result<()> {
        self.reserve(1)?;
        self.0.push(data);
        Ok(())
    }

    fn finalize(self) -> postcard::Result<Self::Output> {
        Ok(self.0)
    }
}

/// Encodes `msg` as postcard, at most [`MAX_MESSAGE`] bytes.
pub fn encode<T: Serialize + ?Sized>(msg: &T) -> Result<Zeroizing<Vec<u8>>, WireError> {
    postcard::serialize_with_flavor(msg, ZeroingVec(Zeroizing::new(Vec::new()))).map_err(|err| match err {
        postcard::Error::SerializeBufferFull => WireError::MessageTooLarge(MAX_MESSAGE + 1),
        err => WireError::Encode(err),
    })
}

/// Decodes one whole message: bytes left over are an error, like any postcard error.
pub fn decode<T: DeserializeOwned>(bytes: &[u8]) -> Result<T, WireError> {
    let (value, rest) = postcard::take_from_bytes(bytes).map_err(WireError::Decode)?;
    if !rest.is_empty() {
        return Err(WireError::TrailingBytes(rest.len()));
    }
    Ok(value)
}

/// Splits a payload into frames, the fds on the last one. An empty payload is one frame with only
/// its header.
pub fn frames(payload: &[u8], fds: Vec<OwnedFd>) -> Result<Vec<Frame>, WireError> {
    if payload.len() > MAX_MESSAGE {
        return Err(WireError::MessageTooLarge(payload.len()));
    }
    if fds.len() > MAX_FDS_PER_MESSAGE {
        return Err(WireError::TooManyFds(fds.len()));
    }
    let count = payload.len().div_ceil(MAX_FRAME_PAYLOAD).max(1);
    let mut out = Vec::with_capacity(count);
    let mut chunks = payload.chunks(MAX_FRAME_PAYLOAD);
    let mut fds = Some(fds);
    for index in 0..count {
        let chunk = chunks.next().unwrap_or(&[]);
        let last = index + 1 == count;
        let frame_fds = if last {
            fds.take().unwrap_or_default()
        } else {
            Vec::new()
        };
        let header = FrameHeader {
            flags: if last { 0 } else { FrameHeader::MORE },
            nfds: frame_fds.len() as u8,
            reserved: 0,
        };
        let mut bytes = Zeroizing::new(Vec::with_capacity(FRAME_HEADER + chunk.len()));
        bytes.extend_from_slice(&header.to_bytes());
        bytes.extend_from_slice(chunk);
        out.push(Frame { bytes, fds: frame_fds });
    }
    Ok(out)
}

/// Encodes a message of a link and frames it, after checking that `fds` is what its type declares
/// (a mismatch on the sending side is a bug; it is refused rather than sent).
pub fn encode_message<T: WireMessage>(msg: &T, fds: Vec<OwnedFd>) -> Result<Vec<Frame>, WireError> {
    let expected = msg.fds();
    if !expected.allows(fds.len()) {
        return Err(WireError::FdCountMismatch {
            kind: msg.kind(),
            expected,
            received: fds.len(),
        });
    }
    frames(&encode(msg)?, fds)
}

/// Decodes a received message of a link and checks its fds against what its type declares.
pub fn decode_message<T: WireMessage>(message: Message) -> Result<(T, Vec<OwnedFd>), WireError> {
    let value: T = decode(&message.bytes)?;
    let expected = value.fds();
    if !expected.allows(message.fds.len()) {
        return Err(WireError::FdCountMismatch {
            kind: value.kind(),
            expected,
            received: message.fds.len(),
        });
    }
    Ok((value, message.fds))
}

/// Sends one frame as one packet, its fds attached. `MSG_NOSIGNAL` is always added: a closed peer
/// is `EPIPE`, never a signal. With `SendFlags::DONTWAIT` a full socket is `Err(Errno::AGAIN)`
/// and nothing was sent (a `SOCK_SEQPACKET` send is all or nothing).
pub fn send_frame(socket: impl AsFd, frame: &Frame, flags: SendFlags) -> Result<(), Errno> {
    let borrowed: Vec<BorrowedFd<'_>> = frame.fds.iter().map(AsFd::as_fd).collect();
    send_packet(socket.as_fd(), &frame.bytes, &borrowed, flags)
}

/// Sends `bytes` as one packet with `fds`, whatever they contain: [`send_frame`]'s body, and what
/// tests use to send malformed frames.
pub fn send_packet(
    socket: BorrowedFd<'_>,
    bytes: &[u8],
    fds: &[BorrowedFd<'_>],
    flags: SendFlags,
) -> Result<(), Errno> {
    let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(MAX_FDS_PER_MESSAGE))];
    let mut control = SendAncillaryBuffer::new(&mut space);
    if !fds.is_empty() && !control.push(SendAncillaryMessage::ScmRights(fds)) {
        return Err(Errno::TOOMANYREFS);
    }
    loop {
        match rustix::net::sendmsg(
            socket,
            &[IoSlice::new(bytes)],
            &mut control,
            flags | SendFlags::NOSIGNAL,
        ) {
            Ok(sent) if sent == bytes.len() => return Ok(()),
            // Not possible on SOCK_SEQPACKET; on any other socket it would split a frame.
            Ok(_) => return Err(Errno::MSGSIZE),
            Err(Errno::INTR) => continue,
            Err(errno) => return Err(errno),
        }
    }
}

/// A whole received message.
pub struct Message {
    /// The reassembled postcard bytes, zeroed when dropped.
    pub bytes: Zeroizing<Vec<u8>>,
    /// The fds of its last frame.
    pub fds: Vec<OwnedFd>,
    /// How many frames it took, for read budgets.
    pub frames: usize,
}

impl fmt::Debug for Message {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Message")
            .field("len", &self.bytes.len())
            .field("fds", &self.fds.len())
            .field("frames", &self.frames)
            .finish()
    }
}

/// What one read of the socket gave.
#[derive(Debug)]
pub enum Received {
    /// A frame completed a message.
    Message(Message),
    /// A frame of a message that continues; `bytes` is the packet's length, for read budgets.
    Partial { bytes: usize },
    /// Nothing to read (non-blocking socket).
    WouldBlock,
    /// The peer closed the link between two messages.
    Closed,
}

/// Reads frames and reassembles messages, one reassembly per link (01 §4.1).
pub struct Receiver {
    /// One packet; zeroed after each read.
    packet: Box<[u8]>,
    /// The message being reassembled.
    message: Zeroizing<Vec<u8>>,
    /// Frames of `message` so far; 0 between messages.
    frames: usize,
}

impl Default for Receiver {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Debug for Receiver {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Receiver")
            .field("buffered", &self.message.len())
            .field("frames", &self.frames)
            .finish()
    }
}

impl Receiver {
    pub fn new() -> Self {
        Receiver {
            packet: vec![0; MAX_FRAME].into_boxed_slice(),
            message: Zeroizing::new(Vec::new()),
            frames: 0,
        }
    }

    /// Whether a message is partly reassembled.
    pub fn in_message(&self) -> bool {
        self.frames > 0
    }

    /// Reads one packet with `recvmsg(MSG_CMSG_CLOEXEC)` (plus `flags`, `RecvFlags::DONTWAIT` for
    /// a non-blocking read) and feeds it to the reassembly. After an error the partial message is
    /// dropped; the link is to be closed.
    pub fn recv(&mut self, socket: impl AsFd, flags: RecvFlags) -> Result<Received, WireError> {
        let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(MAX_FDS_PER_MESSAGE))];
        let mut control = RecvAncillaryBuffer::new(&mut space);
        let result = loop {
            match rustix::net::recvmsg(
                socket.as_fd(),
                &mut [IoSliceMut::new(&mut self.packet)],
                &mut control,
                flags | RecvFlags::CMSG_CLOEXEC,
            ) {
                Err(Errno::INTR) => continue,
                other => break other,
            }
        };
        let received = match result {
            Ok(received) => received,
            Err(Errno::AGAIN) => return Ok(Received::WouldBlock),
            Err(errno) => {
                self.reset();
                return Err(WireError::Io(errno));
            }
        };
        // Owned first, so that every path below closes them.
        let mut fds = Vec::new();
        for message in control.drain() {
            if let RecvAncillaryMessage::ScmRights(rights) = message {
                fds.extend(rights);
            }
        }
        let len = received.bytes.min(self.packet.len());
        let outcome = if received.bytes == 0 && !received.flags.contains(ReturnFlags::TRUNC) {
            // An empty read is the end of the link: no frame is ever empty.
            if self.in_message() {
                self.reset();
                Err(WireError::ClosedMidMessage)
            } else {
                Ok(Received::Closed)
            }
        } else {
            let truncated = received.flags.contains(ReturnFlags::TRUNC);
            let ctrunc = received.flags.contains(ReturnFlags::CTRUNC);
            // Split borrows: the packet is read while the reassembly buffer grows.
            let packet = std::mem::take(&mut self.packet);
            let outcome = self.push_packet(&packet[..len], fds, truncated, ctrunc);
            self.packet = packet;
            outcome.map(|message| match message {
                Some(message) => Received::Message(message),
                None => Received::Partial { bytes: len },
            })
        };
        self.packet[..len].zeroize();
        outcome
    }

    /// Feeds one packet as `recv` read it: `truncated` and `ctrunc` are `MSG_TRUNC` and
    /// `MSG_CTRUNC`. Returns the message when this packet completes one. Pure (no socket), for
    /// the fuzz target and tests.
    pub fn push_packet(
        &mut self,
        packet: &[u8],
        fds: Vec<OwnedFd>,
        truncated: bool,
        ctrunc: bool,
    ) -> Result<Option<Message>, WireError> {
        let result = self.push_checked(packet, fds, truncated, ctrunc);
        if result.is_err() {
            self.reset();
        }
        result
    }

    fn push_checked(
        &mut self,
        packet: &[u8],
        fds: Vec<OwnedFd>,
        truncated: bool,
        ctrunc: bool,
    ) -> Result<Option<Message>, WireError> {
        if truncated || packet.len() > MAX_FRAME {
            return Err(WireError::FrameTooLarge);
        }
        if ctrunc || fds.len() > MAX_FDS_PER_MESSAGE {
            return Err(WireError::FdsTruncated);
        }
        let header = FrameHeader::parse(packet)?;
        if usize::from(header.nfds) != fds.len() {
            return Err(WireError::FdCountHeader {
                header: header.nfds,
                received: fds.len(),
            });
        }
        if header.more() && !fds.is_empty() {
            return Err(WireError::FdsOnNonFinalFrame);
        }
        let payload = &packet[FRAME_HEADER..];
        let total = self.message.len() + payload.len();
        if total > MAX_MESSAGE {
            return Err(WireError::MessageTooLarge(total));
        }
        if !header.more() && self.frames == 0 {
            // A one-frame message, the common case: no reassembly.
            let bytes = Zeroizing::new(payload.to_vec());
            return Ok(Some(Message { bytes, fds, frames: 1 }));
        }
        if total > self.message.capacity() {
            // Grown by hand so that the outgrown buffer is zeroed, not merely freed.
            let capacity = total.max(self.message.capacity() * 2).min(MAX_MESSAGE);
            let mut grown = Zeroizing::new(Vec::with_capacity(capacity));
            grown.extend_from_slice(&self.message);
            self.message = grown;
        }
        self.message.extend_from_slice(payload);
        self.frames += 1;
        if header.more() {
            return Ok(None);
        }
        let bytes = std::mem::replace(&mut self.message, Zeroizing::new(Vec::new()));
        let frames = std::mem::take(&mut self.frames);
        Ok(Some(Message { bytes, fds, frames }))
    }

    /// Drops a partial message.
    fn reset(&mut self) {
        self.message = Zeroizing::new(Vec::new());
        self.frames = 0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn packet(flags: u8, nfds: u8, reserved: u16, payload: &[u8]) -> Vec<u8> {
        let mut out = FrameHeader { flags, nfds, reserved }.to_bytes().to_vec();
        out.extend_from_slice(payload);
        out
    }

    fn fds(n: usize) -> Vec<OwnedFd> {
        (0..n)
            .map(|_| rustix::io::dup(std::io::stdin().as_fd()).unwrap())
            .collect()
    }

    #[test]
    fn frames_split_at_the_payload_limit() {
        for (len, count) in [
            (0, 1),
            (1, 1),
            (MAX_FRAME_PAYLOAD, 1),
            (MAX_FRAME_PAYLOAD + 1, 2),
            (MAX_MESSAGE, MAX_MESSAGE.div_ceil(MAX_FRAME_PAYLOAD)),
        ] {
            let payload = vec![7u8; len];
            let out = frames(&payload, fds(2)).unwrap();
            assert_eq!(out.len(), count, "{len} bytes");
            for (index, frame) in out.iter().enumerate() {
                let last = index + 1 == count;
                assert!(frame.bytes.len() <= MAX_FRAME);
                assert_eq!(frame.header().more(), !last);
                assert_eq!(frame.fds.len(), if last { 2 } else { 0 });
                assert_eq!(usize::from(frame.header().nfds), frame.fds.len());
            }
            let mut rx = Receiver::new();
            let mut done = None;
            for frame in out {
                let Frame { bytes, fds } = frame;
                assert!(done.is_none());
                done = rx.push_packet(&bytes, fds, false, false).unwrap();
            }
            let message = done.unwrap();
            assert_eq!(&message.bytes[..], &payload[..]);
            assert_eq!(message.fds.len(), 2);
            assert_eq!(message.frames, count);
        }
    }

    #[test]
    fn sending_refuses_what_the_wire_cannot_carry() {
        assert!(matches!(
            frames(&vec![0; MAX_MESSAGE + 1], Vec::new()),
            Err(WireError::MessageTooLarge(_))
        ));
        assert!(matches!(
            frames(&[], fds(MAX_FDS_PER_MESSAGE + 1)),
            Err(WireError::TooManyFds(5))
        ));
        assert!(matches!(
            encode(&vec![0u8; MAX_MESSAGE]),
            Err(WireError::MessageTooLarge(_))
        ));
    }

    /// 01 §4.1–§4.2: every violation is an error (and the receiver starts clean afterwards).
    #[test]
    fn every_framing_violation_is_an_error() {
        #[allow(clippy::type_complexity)] // name, packet, fds, MSG_TRUNC, MSG_CTRUNC, error kind
        let cases: Vec<(&str, Vec<u8>, usize, bool, bool, &str)> = vec![
            (
                "truncated packet",
                packet(0, 0, 0, b"x"),
                0,
                true,
                false,
                "frame-too-large",
            ),
            (
                "oversized packet",
                vec![0; MAX_FRAME + 1],
                0,
                false,
                false,
                "frame-too-large",
            ),
            (
                "control truncated",
                packet(0, 0, 0, b""),
                0,
                false,
                true,
                "fds-truncated",
            ),
            ("no header", vec![0, 0, 0], 0, false, false, "frame-too-short"),
            ("unknown flag", packet(2, 0, 0, b""), 0, false, false, "unknown-flags"),
            ("reserved", packet(0, 0, 1, b""), 0, false, false, "reserved-not-zero"),
            (
                "fewer fds than the header",
                packet(0, 2, 0, b""),
                1,
                false,
                false,
                "fd-count-header",
            ),
            (
                "more fds than the header",
                packet(0, 0, 0, b""),
                1,
                false,
                false,
                "fd-count-header",
            ),
            (
                "fds on a non-final frame",
                packet(1, 1, 0, b""),
                1,
                false,
                false,
                "fds-on-non-final-frame",
            ),
        ];
        for (name, bytes, nfds, truncated, ctrunc, kind) in cases {
            let mut rx = Receiver::new();
            let err = rx.push_packet(&bytes, fds(nfds), truncated, ctrunc).unwrap_err();
            assert_eq!(err.kind(), kind, "{name}: {err}");
            assert!(!rx.in_message(), "{name}");
        }
    }

    #[test]
    fn a_message_over_the_limit_is_an_error_as_soon_as_it_is() {
        let mut rx = Receiver::new();
        let chunk = packet(FrameHeader::MORE, 0, 0, &vec![0; MAX_FRAME_PAYLOAD]);
        let whole = MAX_MESSAGE / MAX_FRAME_PAYLOAD;
        for _ in 0..whole {
            assert!(rx.push_packet(&chunk, Vec::new(), false, false).unwrap().is_none());
        }
        let err = rx.push_packet(&chunk, Vec::new(), false, false).unwrap_err();
        assert!(
            matches!(err, WireError::MessageTooLarge(len) if len > MAX_MESSAGE),
            "{err}"
        );
        assert!(!rx.in_message());
    }

    #[derive(Debug, PartialEq, serde::Serialize, serde::Deserialize)]
    enum Probe {
        Plain(u32),
        WithFd,
    }

    impl WireMessage for Probe {
        fn fds(&self) -> FdCount {
            match self {
                Probe::Plain(_) => FdCount::NONE,
                Probe::WithFd => FdCount::Exactly(1),
            }
        }

        fn kind(&self) -> &'static str {
            match self {
                Probe::Plain(_) => "plain",
                Probe::WithFd => "with-fd",
            }
        }
    }

    fn message(bytes: &[u8], fds: Vec<OwnedFd>) -> Message {
        Message {
            bytes: Zeroizing::new(bytes.to_vec()),
            fds,
            frames: 1,
        }
    }

    #[test]
    fn decoding_checks_trailing_bytes_and_declared_fds() {
        let plain = encode(&Probe::Plain(300)).unwrap();
        assert_eq!(
            decode_message::<Probe>(message(&plain, Vec::new())).unwrap().0,
            Probe::Plain(300)
        );

        let mut trailing = plain.to_vec();
        trailing.push(0);
        assert!(matches!(
            decode_message::<Probe>(message(&trailing, Vec::new())),
            Err(WireError::TrailingBytes(1))
        ));
        assert!(matches!(
            decode_message::<Probe>(message(&plain[..1], Vec::new())),
            Err(WireError::Decode(_))
        ));
        assert!(matches!(
            decode_message::<Probe>(message(&[9], Vec::new())),
            Err(WireError::Decode(_))
        ));

        let err = decode_message::<Probe>(message(&plain, fds(1))).unwrap_err();
        assert!(
            matches!(
                err,
                WireError::FdCountMismatch {
                    kind: "plain",
                    received: 1,
                    ..
                }
            ),
            "{err}"
        );
        let with_fd = encode(&Probe::WithFd).unwrap();
        assert!(matches!(
            decode_message::<Probe>(message(&with_fd, Vec::new())),
            Err(WireError::FdCountMismatch { .. })
        ));
        assert_eq!(decode_message::<Probe>(message(&with_fd, fds(1))).unwrap().1.len(), 1);

        // Sending checks the same declaration.
        assert!(matches!(
            encode_message(&Probe::WithFd, Vec::new()),
            Err(WireError::FdCountMismatch { .. })
        ));
        assert_eq!(encode_message(&Probe::WithFd, fds(1)).unwrap().len(), 1);
    }

    #[test]
    fn fd_counts() {
        assert!(FdCount::NONE.allows(0) && !FdCount::NONE.allows(1));
        assert!(FdCount::Between(1, 4).allows(1) && FdCount::Between(1, 4).allows(4));
        assert!(!FdCount::Between(1, 4).allows(0) && !FdCount::Between(1, 4).allows(5));
        assert_eq!(FdCount::Between(1, 4).to_string(), "1..=4");
    }

    #[test]
    fn the_header_is_little_endian() {
        let header = FrameHeader {
            flags: 1,
            nfds: 3,
            reserved: 0x0201,
        };
        assert_eq!(header.to_bytes(), [1, 3, 1, 2]);
        assert!(matches!(
            FrameHeader::parse(&header.to_bytes()),
            Err(WireError::ReservedNotZero(0x0201))
        ));
        let ok = FrameHeader {
            flags: 1,
            nfds: 3,
            reserved: 0,
        };
        assert_eq!(FrameHeader::parse(&ok.to_bytes()).unwrap(), ok);
    }
}
