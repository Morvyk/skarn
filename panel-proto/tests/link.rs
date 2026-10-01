//! The wire over a real `SOCK_SEQPACKET` socketpair (01 §14.2 PROTO.1): messages of 0 B to 4 MiB
//! with 0 to 4 fds arrive whole, and every violation of 01 §4.1–§4.2 is an error that closes the
//! fds that came with it, never a panic.

use std::io::{Read, Seek, Write};
use std::mem::MaybeUninit;
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::time::Duration;

use rustix::net::{SendAncillaryBuffer, SendAncillaryMessage, SendFlags};
use serde::{Deserialize, Serialize};
use skarn_panel_proto::testing::{Peer, PeerError, sealed_memfd};
use skarn_panel_proto::wire::{
    self, FRAME_HEADER, FdCount, FrameHeader, MAX_FDS_PER_MESSAGE, MAX_FRAME, MAX_FRAME_PAYLOAD, MAX_MESSAGE,
    WireError, WireMessage,
};
use skarn_panel_proto::{BUILD_ID, BuildId, Secret};

#[derive(Debug, PartialEq, Serialize, Deserialize)]
enum Msg {
    Hello { build: BuildId },
    Blob(#[serde(with = "bytes")] Vec<u8>),
    Files { names: Vec<String> },
    Unlock { attempt: u64, secret: Secret },
}

mod bytes {
    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S: Serializer>(bytes: &[u8], serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_bytes(bytes)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Vec<u8>, D::Error> {
        let bytes: &[u8] = Deserialize::deserialize(deserializer)?;
        Ok(bytes.to_vec())
    }
}

impl WireMessage for Msg {
    fn fds(&self) -> FdCount {
        match self {
            Msg::Files { .. } => FdCount::Between(1, 4),
            _ => FdCount::NONE,
        }
    }

    fn kind(&self) -> &'static str {
        match self {
            Msg::Hello { .. } => "hello",
            Msg::Blob(_) => "blob",
            Msg::Files { .. } => "files",
            Msg::Unlock { .. } => "unlock",
        }
    }
}

fn memfds(count: usize, tag: u8) -> Vec<OwnedFd> {
    (0..count).map(|i| sealed_memfd(&[tag, i as u8]).unwrap()).collect()
}

fn contents(fd: OwnedFd) -> Vec<u8> {
    let mut file = std::fs::File::from(fd);
    file.rewind().unwrap();
    let mut out = Vec::new();
    file.read_to_end(&mut out).unwrap();
    out
}

fn pattern(len: usize, seed: usize) -> Vec<u8> {
    (0..len).map(|i| (i.wrapping_mul(31) ^ seed) as u8).collect()
}

/// 01 §14.2: every size from empty to the largest message, each with 0 to 4 fds, arrives whole and
/// in order, with its fds (checked by content) on it.
#[test]
fn messages_of_every_size_and_fd_count_round_trip() {
    let sizes = [
        0,
        1,
        FRAME_HEADER,
        MAX_FRAME_PAYLOAD - 1,
        MAX_FRAME_PAYLOAD,
        MAX_FRAME_PAYLOAD + 1,
        3 * MAX_FRAME_PAYLOAD,
        1024 * 1024 + 17,
        MAX_MESSAGE - 1,
        MAX_MESSAGE,
    ];
    let (mut rx, fd) = Peer::pair().unwrap();
    let tx = Peer::new(fd);
    let sender = std::thread::spawn(move || {
        for (index, &size) in sizes.iter().enumerate() {
            for nfds in 0..=MAX_FDS_PER_MESSAGE {
                tx.send_payload(&pattern(size, index * 8 + nfds), memfds(nfds, (index * 8 + nfds) as u8))
                    .unwrap();
            }
        }
        tx
    });
    for (index, &size) in sizes.iter().enumerate() {
        for nfds in 0..=MAX_FDS_PER_MESSAGE {
            let message = rx.recv_message().unwrap();
            assert_eq!(message.bytes.len(), size, "size {size}, {nfds} fds");
            assert!(
                message.bytes[..] == pattern(size, index * 8 + nfds)[..],
                "size {size}, {nfds} fds"
            );
            assert_eq!(message.frames, size.div_ceil(MAX_FRAME_PAYLOAD).max(1));
            assert_eq!(message.fds.len(), nfds);
            for (i, fd) in message.fds.into_iter().enumerate() {
                assert_eq!(contents(fd), [(index * 8 + nfds) as u8, i as u8]);
            }
        }
    }
    let tx = sender.join().unwrap();
    tx.close();
    assert!(matches!(rx.recv_message(), Err(PeerError::Closed)));
}

#[test]
fn typed_messages_round_trip_both_ways() {
    let (mut a, fd) = Peer::pair().unwrap();
    let mut b = Peer::new(fd);
    a.send(&Msg::Hello { build: BUILD_ID }, Vec::new()).unwrap();
    assert_eq!(b.recv::<Msg>().unwrap().0, Msg::Hello { build: BUILD_ID });

    let big = Msg::Blob(pattern(MAX_MESSAGE - 16, 3));
    let sender = std::thread::spawn(move || {
        b.send(&big, Vec::new()).unwrap();
        b.send(
            &Msg::Files {
                names: vec!["a".into(), "b".into()],
            },
            memfds(2, 9),
        )
        .unwrap();
        b.send(
            &Msg::Unlock {
                attempt: 4,
                secret: Secret::from_bytes(b"hunter2").unwrap(),
            },
            Vec::new(),
        )
        .unwrap();
        b
    });
    let (blob, fds) = a.recv::<Msg>().unwrap();
    assert!(fds.is_empty());
    assert!(matches!(&blob, Msg::Blob(bytes) if bytes[..] == pattern(MAX_MESSAGE - 16, 3)[..]));
    let (files, fds) = a.recv::<Msg>().unwrap();
    assert_eq!(
        files,
        Msg::Files {
            names: vec!["a".into(), "b".into()]
        }
    );
    assert_eq!(
        fds.into_iter().map(contents).collect::<Vec<_>>(),
        [vec![9, 0], vec![9, 1]]
    );
    let (unlock, _) = a.recv::<Msg>().unwrap();
    assert_eq!(
        unlock,
        Msg::Unlock {
            attempt: 4,
            secret: Secret::from_bytes(b"hunter2").unwrap()
        }
    );
    assert!(!format!("{unlock:?}").contains("hunter2"));
    let b = sender.join().unwrap();

    // The declared fd count is enforced on both sides.
    assert!(matches!(
        b.send(&Msg::Files { names: vec![] }, Vec::new()),
        Err(PeerError::Wire(WireError::FdCountMismatch { .. }))
    ));
    b.send_payload(&wire::encode(&Msg::Hello { build: BUILD_ID }).unwrap(), memfds(1, 0))
        .unwrap();
    assert!(matches!(
        a.recv::<Msg>(),
        Err(PeerError::Wire(WireError::FdCountMismatch { kind: "hello", .. }))
    ));
}

/// Sends `bytes` as one packet with any number of fds (the library refuses more than 4).
fn send_with_fds(socket: BorrowedFd<'_>, bytes: &[u8], fds: &[BorrowedFd<'_>]) {
    let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(8))];
    let mut control = SendAncillaryBuffer::new(&mut space);
    assert!(control.push(SendAncillaryMessage::ScmRights(fds)));
    rustix::net::sendmsg(
        socket,
        &[std::io::IoSlice::new(bytes)],
        &mut control,
        SendFlags::NOSIGNAL,
    )
    .unwrap();
}

fn header(flags: u8, nfds: u8, reserved: u16) -> Vec<u8> {
    FrameHeader { flags, nfds, reserved }.to_bytes().to_vec()
}

/// A pipe whose write end goes along with a malformed packet: once the receiver has refused the
/// packet and the test has dropped its own copy, the read end reaches EOF only if the received
/// copy was closed too.
struct Witness {
    reader: std::io::PipeReader,
    writer: Option<std::io::PipeWriter>,
}

impl Witness {
    fn new() -> Self {
        let (reader, writer) = std::io::pipe().unwrap();
        Witness {
            reader,
            writer: Some(writer),
        }
    }

    fn fd(&self) -> BorrowedFd<'_> {
        self.writer.as_ref().unwrap().as_fd()
    }

    fn assert_closed_elsewhere(mut self, case: &str) {
        drop(self.writer.take());
        let mut fds = [rustix::event::PollFd::new(&self.reader, rustix::event::PollFlags::IN)];
        let timeout = rustix::event::Timespec { tv_sec: 5, tv_nsec: 0 };
        assert_eq!(
            rustix::event::poll(&mut fds, Some(&timeout)).unwrap(),
            1,
            "{case}: a received fd leaked"
        );
        let mut buf = [0u8; 1];
        assert_eq!(self.reader.read(&mut buf).unwrap(), 0, "{case}");
    }
}

/// 01 §14.2: every violation of 01 §4.1–§4.2, sent over a real socket, is an error; the fds that
/// came with it are closed.
#[test]
fn every_violation_is_an_error_and_closes_its_fds() {
    let valid = wire::encode(&Msg::Hello { build: BUILD_ID }).unwrap().to_vec();
    let oversized = vec![0u8; MAX_FRAME + 1];
    #[allow(clippy::type_complexity)]
    let cases: Vec<(&str, Vec<Vec<u8>>, usize, &str)> = vec![
        ("a packet over MAX_FRAME", vec![oversized], 1, "frame-too-large"),
        ("five fds", vec![header(0, 5, 0)], 5, "fds-truncated"),
        (
            "a packet without a whole header",
            vec![vec![0, 0]],
            1,
            "frame-too-short",
        ),
        (
            "an unknown flag",
            vec![[header(0x80, 0, 0), valid.clone()].concat()],
            0,
            "unknown-flags",
        ),
        (
            "a reserved field",
            vec![[header(0, 1, 7), valid.clone()].concat()],
            1,
            "reserved-not-zero",
        ),
        (
            "nfds says 2, 1 came",
            vec![[header(0, 2, 0), valid.clone()].concat()],
            1,
            "fd-count-header",
        ),
        (
            "nfds says 0, 1 came",
            vec![[header(0, 0, 0), valid.clone()].concat()],
            1,
            "fd-count-header",
        ),
        (
            "fds on a MORE frame",
            vec![header(FrameHeader::MORE, 1, 0)],
            1,
            "fds-on-non-final-frame",
        ),
        ("garbage", vec![[header(0, 0, 0), vec![0xff; 9]].concat()], 0, "decode"),
        (
            "trailing bytes",
            vec![[header(0, 0, 0), valid.clone(), vec![0]].concat()],
            0,
            "trailing-bytes",
        ),
        (
            "an fd on a message that declares none",
            vec![[header(0, 1, 0), valid.clone()].concat()],
            1,
            "fd-count-mismatch",
        ),
        (
            "a message over MAX_MESSAGE",
            std::iter::repeat_n(
                [header(FrameHeader::MORE, 0, 0), vec![0; MAX_FRAME_PAYLOAD]].concat(),
                MAX_MESSAGE / MAX_FRAME_PAYLOAD + 1,
            )
            .collect(),
            0,
            "message-too-large",
        ),
    ];
    for (case, packets, nfds, kind) in cases {
        let (mut rx, fd) = Peer::pair().unwrap();
        rx.set_timeout(Duration::from_secs(5));
        let tx = Peer::new(fd);
        let witnesses: Vec<Witness> = (0..nfds).map(|_| Witness::new()).collect();
        let sender = std::thread::spawn(move || {
            let last = packets.len() - 1;
            for (index, packet) in packets.iter().enumerate() {
                if index == last && !witnesses.is_empty() {
                    let fds: Vec<BorrowedFd<'_>> = witnesses.iter().map(Witness::fd).collect();
                    send_with_fds(tx.fd(), packet, &fds);
                } else {
                    tx.send_raw(packet, &[]).unwrap();
                }
            }
            (tx, witnesses)
        });
        let err = rx.recv::<Msg>().unwrap_err();
        let PeerError::Wire(err) = err else {
            panic!("{case}: {err}")
        };
        assert_eq!(err.kind(), kind, "{case}: {err}");
        let (_tx, witnesses) = sender.join().unwrap();
        for witness in witnesses {
            witness.assert_closed_elsewhere(case);
        }
    }
}

#[test]
fn the_end_of_the_link_mid_message_is_an_error() {
    let (mut rx, fd) = Peer::pair().unwrap();
    let tx = Peer::new(fd);
    tx.send_raw(&[header(FrameHeader::MORE, 0, 0), vec![1; 10]].concat(), &[])
        .unwrap();
    tx.close();
    assert!(matches!(
        rx.recv_message(),
        Err(PeerError::Wire(WireError::ClosedMidMessage))
    ));
}

#[test]
fn nothing_to_read_times_out() {
    let (mut rx, _fd) = Peer::pair().unwrap();
    rx.set_timeout(Duration::from_millis(20));
    assert!(matches!(rx.recv_message(), Err(PeerError::Timeout)));
    assert!(rx.try_recv::<Msg>().unwrap().is_none());
}

#[test]
fn a_full_socket_times_out_instead_of_blocking() {
    let (mut tx, _fd) = Peer::pair().unwrap();
    tx.set_timeout(Duration::from_millis(50));
    let err = (0..10_000)
        .map(|_| tx.send_payload(&[0; MAX_FRAME_PAYLOAD], Vec::new()))
        .find_map(Result::err);
    assert!(matches!(err, Some(PeerError::Timeout)), "{err:?}");
}

#[test]
fn sealed_memfds_are_sealed() {
    use rustix::fs::SealFlags;
    let fd = sealed_memfd(b"pixels").unwrap();
    let seals = rustix::fs::fcntl_get_seals(&fd).unwrap();
    assert!(seals.contains(SealFlags::SHRINK | SealFlags::GROW | SealFlags::WRITE | SealFlags::SEAL));
    let mut file = std::fs::File::from(fd);
    assert!(file.write_all(b"x").is_err());
}
