//! One IPC connection's plumbing (02 §3.5, §4.1, §4.6): non-blocking reads into a
//! [`LineBuffer`], file descriptors received alongside the bytes they came with, the queue of
//! lines to write with its byte counts, and the per-connection request bucket.
//!
//! Nothing here blocks or decides anything about requests; [`super::server`] drives it.

use std::{
    collections::VecDeque,
    io::{self, IoSliceMut},
    mem::MaybeUninit,
    os::{fd::OwnedFd, unix::net::UnixStream},
    sync::Arc,
    time::{Duration, Instant},
};

use rustix::{
    event::{PollFd, PollFlags, Timespec},
    io::Errno,
    net::{RecvAncillaryBuffer, RecvAncillaryMessage, RecvFlags, SendFlags},
};
use skarn_ipc::{model::Peer, ClassSet, LineBuffer};
use smithay::reexports::calloop::RegistrationToken;

use super::{admission::PeerInfo, ConnId, MAX_FDS_PENDING, MAX_LINE, READ_CHUNK};

/// A token bucket: `rate` tokens a second, at most `burst` saved up.
#[derive(Clone, Debug)]
pub struct TokenBucket {
    tokens: f64,
    rate: f64,
    burst: f64,
    last: Instant,
}

impl TokenBucket {
    /// A full bucket.
    pub fn new(rate: f64, burst: f64, now: Instant) -> TokenBucket {
        TokenBucket {
            tokens: burst,
            rate,
            burst,
            last: now,
        }
    }

    /// Takes one token at `now`, or says how long until one is there.
    pub fn take(&mut self, now: Instant) -> Result<(), Duration> {
        let elapsed = now.saturating_duration_since(self.last).as_secs_f64();
        self.last = self.last.max(now);
        self.tokens = (self.tokens + elapsed * self.rate).min(self.burst);
        if self.tokens >= 1.0 {
            self.tokens -= 1.0;
            Ok(())
        } else {
            Err(Duration::from_secs_f64((1.0 - self.tokens) / self.rate))
        }
    }
}

/// A connection's lifecycle.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConnState {
    /// Reading requests and answering them.
    Open,
    /// Nothing more is read; what is queued is written, then the connection closes (at the
    /// latest at `deadline`).
    Closing { deadline: Instant },
}

/// A received descriptor. The kernel hands a descriptor out with the read that returns the
/// last byte of the message it was sent with, and such a read may also return bytes sent before
/// it (in the same read, never after it). So the descriptor came with one of the bytes from
/// `start` to `end`: a line overlapping that range may claim it, and once a line ending at or
/// after `end` was handled, no later line can.
#[derive(Debug)]
struct Received {
    start: u64,
    end: u64,
    fd: OwnedFd,
}

/// A line queued for writing.
#[derive(Debug)]
struct Chunk {
    bytes: Vec<u8>,
    /// A reply (counted against `MAX_PIPELINED`), not an event.
    reply: bool,
}

/// What a read did.
#[derive(Debug, PartialEq, Eq)]
pub enum ReadOutcome {
    /// Bytes arrived (the count).
    Data(usize),
    /// Nothing more for now.
    WouldBlock,
    /// The peer closed its end.
    Eof,
}

/// An admitted connection.
#[derive(Debug)]
pub struct Connection {
    pub id: ConnId,
    /// Shared with the event loop's source, which polls it.
    pub stream: Arc<UnixStream>,
    /// The event source watching `stream`.
    pub token: Option<RegistrationToken>,
    pub peer: PeerInfo,
    /// The name the client gave in `hello` (at most 64 bytes), for the log.
    pub client_name: Option<String>,
    pub state: ConnState,
    lines: LineBuffer,
    /// Bytes read from the stream so far.
    bytes_in: u64,
    /// Received descriptors, each with the stream offsets of the read it came with
    /// ([`Received`]).
    fds: VecDeque<Received>,
    out: VecDeque<Chunk>,
    /// How much of `out`'s first chunk is written.
    out_offset: usize,
    out_bytes: usize,
    /// Replies queued and not fully written.
    replies_unwritten: usize,
    /// Async jobs of this connection not completed yet.
    pub jobs: usize,
    /// The last time output was pending and a byte of it got written (or nothing was pending).
    pub last_write: Instant,
    pub bucket: TokenBucket,
    /// The socket may have more to read (edge-triggered: until a read would block).
    pub readable: bool,
    /// The peer closed its end.
    pub eof: bool,
    /// A `sync` read and not answered yet: its request id. No further request is processed
    /// before it is answered, so replies stay in order.
    pub sync: Option<Option<skarn_ipc::RequestId>>,
    /// Classes this connection used already, for the audit log's "first use".
    pub used: ClassSet,
}

impl Connection {
    pub fn new(id: ConnId, stream: UnixStream, peer: PeerInfo, bucket: TokenBucket, now: Instant) -> Connection {
        Connection {
            id,
            stream: Arc::new(stream),
            token: None,
            peer,
            client_name: None,
            state: ConnState::Open,
            lines: LineBuffer::new(MAX_LINE),
            bytes_in: 0,
            fds: VecDeque::new(),
            out: VecDeque::new(),
            out_offset: 0,
            out_bytes: 0,
            replies_unwritten: 0,
            jobs: 0,
            last_write: now,
            bucket,
            readable: true,
            eof: false,
            sync: None,
            used: ClassSet::NONE,
        }
    }

    /// The peer as the wire and actions name it.
    pub fn wire_peer(&self) -> Peer {
        Peer {
            pid: self.peer.pid,
            program: self.peer.program.clone(),
        }
    }

    /// Requests read but not answered: replies not fully written plus jobs in flight.
    pub fn unanswered(&self) -> usize {
        self.replies_unwritten + self.jobs
    }

    /// Bytes queued and not written.
    pub fn out_bytes(&self) -> usize {
        self.out_bytes
    }

    /// Queues a line (a reply when `reply`).
    pub fn queue(&mut self, bytes: Vec<u8>, reply: bool, now: Instant) {
        if self.out.is_empty() {
            // The stall clock starts when output starts waiting.
            self.last_write = now;
        }
        self.out_bytes += bytes.len();
        if reply {
            self.replies_unwritten += 1;
        }
        self.out.push_back(Chunk { bytes, reply });
    }

    /// The next whole request line, and the stream offset just past it.
    pub fn next_line(&mut self) -> Option<Result<(Vec<u8>, u64), skarn_ipc::wire::LineTooLong>> {
        let line = self.lines.next_line()?;
        let end = self.bytes_in - self.lines.buffered() as u64;
        Some(line.map(|line| (line, end)))
    }

    /// Reads once (at most [`READ_CHUNK`] bytes and [`MAX_FDS_PENDING`] descriptors). A
    /// descriptor beyond the pending cap is closed on receipt.
    pub fn read(&mut self) -> io::Result<ReadOutcome> {
        let mut buf = vec![0u8; READ_CHUNK];
        let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(MAX_FDS_PENDING))];
        let mut control = RecvAncillaryBuffer::new(&mut space);
        let result = rustix::net::recvmsg(
            &*self.stream,
            &mut [IoSliceMut::new(&mut buf)],
            &mut control,
            RecvFlags::CMSG_CLOEXEC | RecvFlags::DONTWAIT,
        );
        let received = match result {
            Ok(received) => received,
            Err(Errno::AGAIN) => return Ok(ReadOutcome::WouldBlock),
            Err(Errno::INTR) => return Ok(ReadOutcome::Data(0)),
            Err(errno) => return Err(errno.into()),
        };
        let (start, end) = (self.bytes_in, self.bytes_in + received.bytes as u64);
        for message in control.drain() {
            if let RecvAncillaryMessage::ScmRights(fds) = message {
                for fd in fds {
                    if self.fds.len() < MAX_FDS_PENDING {
                        self.fds.push_back(Received { start, end, fd });
                    }
                    // Else dropped here: closed.
                }
            }
        }
        if received.bytes == 0 {
            return Ok(ReadOutcome::Eof);
        }
        self.bytes_in += received.bytes as u64;
        self.lines.extend(&buf[..received.bytes]);
        Ok(ReadOutcome::Data(received.bytes))
    }

    /// Takes the oldest descriptor that may have come with the request line ending at stream
    /// offset `end` (exclusive), or with a line before it.
    pub fn claim_fd(&mut self, end: u64) -> Option<OwnedFd> {
        match self.fds.front() {
            Some(received) if received.start < end => self.fds.pop_front().map(|received| received.fd),
            _ => None,
        }
    }

    /// Closes the descriptors no line after the one ending at `end` can have come with.
    pub fn drop_fds_before(&mut self, end: u64) {
        while self.fds.front().is_some_and(|received| received.end <= end) {
            self.fds.pop_front();
        }
    }

    /// Writes what is queued until the socket would block. `Ok(true)` when everything is out.
    pub fn flush(&mut self, now: Instant) -> io::Result<bool> {
        while let Some(chunk) = self.out.front() {
            let rest = &chunk.bytes[self.out_offset..];
            match rustix::net::send(&*self.stream, rest, SendFlags::NOSIGNAL | SendFlags::DONTWAIT) {
                Ok(written) => {
                    self.last_write = now;
                    self.out_offset += written;
                    self.out_bytes -= written;
                    if self.out_offset == chunk.bytes.len() {
                        if chunk.reply {
                            self.replies_unwritten -= 1;
                        }
                        self.out.pop_front();
                        self.out_offset = 0;
                    }
                }
                Err(Errno::AGAIN) => return Ok(false),
                Err(Errno::INTR) => {}
                Err(errno) => return Err(errno.into()),
            }
        }
        Ok(true)
    }

    /// The peer closed both directions (not just its writing half): nothing it is owed can
    /// reach it any more.
    pub fn hung_up(&self) -> bool {
        let mut fds = [PollFd::new(&*self.stream, PollFlags::OUT)];
        let now = Timespec { tv_sec: 0, tv_nsec: 0 };
        rustix::event::poll(&mut fds, Some(&now)).is_ok()
            && fds[0].revents().intersects(PollFlags::HUP | PollFlags::ERR)
    }

    /// Output has waited since `last_write` without a byte going out.
    pub fn stalled_for(&self, now: Instant) -> Duration {
        if self.out.is_empty() {
            Duration::ZERO
        } else {
            now.saturating_duration_since(self.last_write)
        }
    }
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use super::*;
    use crate::ipc::admission::PeerKind;

    fn peer() -> PeerInfo {
        PeerInfo {
            pid: None,
            program: None,
            kind: PeerKind::Host,
        }
    }

    #[test]
    fn the_bucket_refills_at_its_rate_up_to_its_burst() {
        let start = Instant::now();
        let mut bucket = TokenBucket::new(500.0, 1000.0, start);
        for _ in 0..1000 {
            assert!(bucket.take(start).is_ok());
        }
        let wait = bucket.take(start).unwrap_err();
        assert_eq!(wait, Duration::from_millis(2), "one token every 2 ms");
        // 10 ms later: five tokens.
        let later = start + Duration::from_millis(10);
        for _ in 0..5 {
            assert!(bucket.take(later).is_ok());
        }
        assert!(bucket.take(later).is_err());
        // An hour later the bucket is full again, and no fuller.
        let much_later = later + Duration::from_secs(3600);
        for _ in 0..1000 {
            assert!(bucket.take(much_later).is_ok());
        }
        assert!(bucket.take(much_later).is_err());
        // A clock that goes backwards changes nothing.
        assert!(bucket.take(start).is_err());
    }

    #[test]
    fn lines_know_where_they_end_and_claim_their_descriptors() {
        let (ours, mut theirs) = UnixStream::pair().unwrap();
        ours.set_nonblocking(true).unwrap();
        let now = Instant::now();
        let mut conn = Connection::new(ConnId(1), ours, peer(), TokenBucket::new(1.0, 1.0, now), now);
        theirs.write_all(b"ab\n").unwrap();
        assert_eq!(conn.read().unwrap(), ReadOutcome::Data(3));
        // A descriptor with the second line.
        let (fd, _keep) = UnixStream::pair().unwrap();
        crate::ipc::tests::send_with_fd(&theirs, b"cd\r\n", &fd);
        assert_eq!(conn.read().unwrap(), ReadOutcome::Data(4));
        assert_eq!(conn.read().unwrap(), ReadOutcome::WouldBlock);
        let (line, end) = conn.next_line().unwrap().unwrap();
        assert_eq!((line.as_slice(), end), (&b"ab"[..], 3));
        assert!(conn.claim_fd(end).is_none(), "the descriptor came with the next line");
        conn.drop_fds_before(end);
        let (line, end) = conn.next_line().unwrap().unwrap();
        assert_eq!((line.as_slice(), end), (&b"cd"[..], 7));
        assert!(conn.claim_fd(end).is_some());

        // Bytes before the descriptor's in the same read: it may belong to either line, and
        // stays until the line holding the read's last byte was handled.
        theirs.write_all(b"ef\n").unwrap();
        crate::ipc::tests::send_with_fd(&theirs, b"gh\n", &fd);
        assert_eq!(conn.read().unwrap(), ReadOutcome::Data(6));
        let (_, end) = conn.next_line().unwrap().unwrap();
        conn.drop_fds_before(end);
        let (_, end) = conn.next_line().unwrap().unwrap();
        assert!(conn.claim_fd(end).is_some(), "kept for the line it came with");
        theirs.write_all(b"ij\n").unwrap();
        crate::ipc::tests::send_with_fd(&theirs, b"kl\n", &fd);
        assert_eq!(conn.read().unwrap(), ReadOutcome::Data(6));
        let (_, end) = conn.next_line().unwrap().unwrap();
        conn.drop_fds_before(end);
        let (_, end) = conn.next_line().unwrap().unwrap();
        conn.drop_fds_before(end);
        assert!(conn.fds.is_empty(), "closed after the last line it can belong to");
        // Not a drop: a process another test forks may hold a copy of the descriptor for a moment.
        theirs.shutdown(std::net::Shutdown::Write).unwrap();
        assert_eq!(conn.read().unwrap(), ReadOutcome::Eof);
    }

    #[test]
    fn replies_count_until_written() {
        let (ours, theirs) = UnixStream::pair().unwrap();
        ours.set_nonblocking(true).unwrap();
        let now = Instant::now();
        let mut conn = Connection::new(ConnId(1), ours, peer(), TokenBucket::new(1.0, 1.0, now), now);
        conn.queue(b"{}\n".to_vec(), true, now);
        conn.queue(b"{\"event\":\"x\"}\n".to_vec(), false, now);
        assert_eq!((conn.unanswered(), conn.out_bytes()), (1, 17));
        assert_eq!(conn.stalled_for(now + Duration::from_secs(1)), Duration::from_secs(1));
        assert!(conn.flush(now).unwrap());
        assert_eq!((conn.unanswered(), conn.out_bytes()), (0, 0));
        assert_eq!(conn.stalled_for(now + Duration::from_secs(1)), Duration::ZERO);
        drop(theirs);
    }
}
