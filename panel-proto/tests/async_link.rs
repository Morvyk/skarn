//! `AsyncLink` (feature `tokio`) against a blocking `Peer` on a real socketpair: messages both
//! ways with fds, large ones included, back-pressure, the end of the link and a protocol error.

#![cfg(feature = "tokio")]

use std::os::fd::OwnedFd;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use skarn_panel_proto::testing::{Peer, sealed_memfd};
use skarn_panel_proto::wire::{FdCount, FrameHeader, WireError, WireMessage};
use skarn_panel_proto::{AsyncLink, Secret};

#[derive(Debug, PartialEq, Serialize, Deserialize)]
enum Msg {
    Text(String),
    WithFd(u32),
    Unlock { secret: Secret },
}

impl WireMessage for Msg {
    fn fds(&self) -> FdCount {
        match self {
            Msg::WithFd(_) => FdCount::Exactly(1),
            _ => FdCount::NONE,
        }
    }

    fn kind(&self) -> &'static str {
        match self {
            Msg::Text(_) => "text",
            Msg::WithFd(_) => "with-fd",
            Msg::Unlock { .. } => "unlock",
        }
    }
}

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
}

fn memfd(tag: u8) -> Vec<OwnedFd> {
    vec![sealed_memfd(&[tag]).unwrap()]
}

#[test]
fn messages_flow_both_ways_and_the_end_is_none() {
    let (mut peer, fd) = Peer::pair().unwrap();
    let big = "x".repeat(3 * 1024 * 1024);
    let expected = big.clone();
    let far = std::thread::spawn(move || {
        // Echo each message back, then close.
        for _ in 0..4 {
            let (msg, fds) = peer.recv::<Msg>().unwrap();
            peer.send(&msg, fds).unwrap();
        }
        peer.close();
    });
    runtime().block_on(async move {
        let mut link = AsyncLink::<Msg, Msg>::new(fd).unwrap();
        link.send(Msg::Text("hello".into()), Vec::new()).await.unwrap();
        link.send(Msg::WithFd(7), memfd(7)).await.unwrap();
        link.sender()
            .send(skarn_panel_proto::Outgoing::new(Msg::Text(big)))
            .await
            .unwrap();
        let secret = Secret::from_bytes(b"swordfish").unwrap();
        link.send(Msg::Unlock { secret }, Vec::new()).await.unwrap();

        let first = link.recv().await.unwrap().unwrap();
        assert_eq!(first.msg, Msg::Text("hello".into()));
        let second = link.recv().await.unwrap().unwrap();
        assert_eq!((second.msg, second.fds.len()), (Msg::WithFd(7), 1));
        let third = link.recv().await.unwrap().unwrap();
        assert_eq!(third.msg, Msg::Text(expected));
        let fourth = link.recv().await.unwrap().unwrap();
        assert_eq!(
            fourth.msg,
            Msg::Unlock {
                secret: Secret::from_bytes(b"swordfish").unwrap()
            }
        );
        assert!(link.recv().await.is_none(), "the far end closed");
    });
    far.join().unwrap();
}

#[test]
fn a_protocol_error_is_reported_then_the_link_ends() {
    let (peer, fd) = Peer::pair().unwrap();
    runtime().block_on(async move {
        let mut link = AsyncLink::<Msg, Msg>::new(fd).unwrap();
        peer.send_raw(
            &FrameHeader {
                flags: 0,
                nfds: 0,
                reserved: 1,
            }
            .to_bytes(),
            &[],
        )
        .unwrap();
        let err = link.recv().await.unwrap().unwrap_err();
        assert!(matches!(err, WireError::ReservedNotZero(1)), "{err}");
        assert!(link.recv().await.is_none());
    });
}

#[test]
fn a_wrong_fd_count_to_send_is_reported() {
    let (_peer, fd) = Peer::pair().unwrap();
    runtime().block_on(async move {
        let mut link = AsyncLink::<Msg, Msg>::new(fd).unwrap();
        link.send(Msg::WithFd(1), Vec::new()).await.unwrap();
        let err = link.recv().await.unwrap().unwrap_err();
        assert!(
            matches!(err, WireError::FdCountMismatch { kind: "with-fd", .. }),
            "{err}"
        );
    });
}

/// A far end that does not read makes `send` wait (the queue and the socket are bounded) instead
/// of growing memory; once it reads, everything arrives.
#[test]
fn a_slow_reader_pushes_back() {
    let (mut peer, fd) = Peer::pair().unwrap();
    let (gate_tx, gate_rx) = std::sync::mpsc::channel::<()>();
    let far = std::thread::spawn(move || {
        gate_rx.recv().unwrap();
        let mut count = 0;
        while count < 1000 {
            peer.recv::<Msg>().unwrap();
            count += 1;
        }
        count
    });
    runtime().block_on(async move {
        let link = AsyncLink::<Msg, Msg>::new(fd).unwrap();
        let payload = "y".repeat(60 * 1024);
        let mut sent = 0;
        let blocked = loop {
            let send = link.send(Msg::Text(payload.clone()), Vec::new());
            match tokio::time::timeout(Duration::from_millis(200), send).await {
                Ok(result) => {
                    result.unwrap();
                    sent += 1;
                    assert!(sent < 1000, "sending never waited");
                }
                Err(_) => break sent,
            }
        };
        assert!(blocked > 0);
        gate_tx.send(()).unwrap();
        for _ in blocked..1000 {
            link.send(Msg::Text(payload.clone()), Vec::new()).await.unwrap();
        }
        // Keep the link (and its writer) alive until the far end has everything.
        tokio::task::spawn_blocking(move || far.join().unwrap()).await.unwrap()
    });
}
