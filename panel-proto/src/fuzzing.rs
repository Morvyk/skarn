//! The body of the fuzz targets (`panel-proto/fuzz/`, run with `cargo fuzz run decode_to_skarn`;
//! not part of `make check`): whatever bytes a helper sends, Skarn's reassembly and decoding end
//! in a message or an error, never a panic (01 §4.5). The bodies live here so that the ordinary
//! test suite runs them too, over pseudo-random input, on machines without `cargo fuzz`.

use std::os::fd::OwnedFd;

use crate::common::Validate;
use crate::panel::{ToHelper, ToSkarn};
use crate::wire::{self, Receiver, WireMessage};

/// The `decode_to_skarn` target: `data` as a sequence of packets fed to one [`Receiver`], each
/// completed message decoded as [`ToSkarn`] and checked against its bounds, as Skarn's link does.
pub fn decode_to_skarn(data: &[u8]) -> usize {
    decode_packets::<ToSkarn>(data)
}

/// The `decode_to_helper` target: the same for Skarn's messages, which carry secrets (05 §2.2.3).
pub fn decode_to_helper(data: &[u8]) -> usize {
    decode_packets::<ToHelper>(data)
}

/// Splits `data` into packets and feeds them to one receiver as `recv` would, decoding every
/// message it completes as `T` and validating it; after an error it starts over, as a new link
/// would. Each packet is a control byte (bit 0 `MSG_TRUNC`, bit 1 `MSG_CTRUNC`, bits 2–4 the fds
/// that came with it), a little-endian `u32` length, and that many bytes (fewer at the end of the
/// input). Returns how many messages decoded and passed their bounds, so the work cannot be
/// optimised away.
pub fn decode_packets<T: WireMessage + Validate>(mut data: &[u8]) -> usize {
    let mut rx = Receiver::new();
    let mut decoded = 0;
    while let [control, a, b, c, d, rest @ ..] = data {
        let len = (u32::from_le_bytes([*a, *b, *c, *d]) as usize).min(rest.len());
        let (packet, tail) = rest.split_at(len);
        data = tail;
        let fds: Vec<OwnedFd> = (0..usize::from(control >> 2 & 7)).filter_map(|_| spare_fd()).collect();
        match rx.push_packet(packet, fds, control & 1 != 0, control & 2 != 0) {
            Ok(Some(message)) => {
                match wire::decode_message::<T>(message) {
                    Ok((message, _fds)) if message.validate().is_ok() => decoded += 1,
                    // A message that does not decode or breaks a bound ends the link.
                    _ => rx = Receiver::new(),
                }
            }
            Ok(None) => {}
            Err(_) => rx = Receiver::new(),
        }
    }
    decoded
}

/// An fd to stand for a received one: a copy of an empty memfd.
fn spare_fd() -> Option<OwnedFd> {
    use std::os::fd::{AsFd, BorrowedFd};
    use std::sync::OnceLock;
    static SPARE: OnceLock<Option<OwnedFd>> = OnceLock::new();
    let spare = SPARE.get_or_init(|| rustix::fs::memfd_create("skarn-fuzz", rustix::fs::MemfdFlags::CLOEXEC).ok());
    let fd: BorrowedFd<'_> = spare.as_ref()?.as_fd();
    rustix::io::fcntl_dupfd_cloexec(fd, 0).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::common::{IconRef, ReqId, bounds};
    use crate::panel::{Answer, MenuKind, MenuNode, MenuTree, Toggle};
    use crate::wire::{FdCount, FrameHeader, MAX_FRAME_PAYLOAD};

    /// xorshift64*: deterministic, so a failure reproduces.
    struct Rng(u64);

    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 >> 12;
            self.0 ^= self.0 << 25;
            self.0 ^= self.0 >> 27;
            self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
        }

        fn below(&mut self, n: usize) -> usize {
            (self.next() % n as u64) as usize
        }
    }

    fn packet(out: &mut Vec<u8>, control: u8, bytes: &[u8]) {
        out.push(control);
        out.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
        out.extend_from_slice(bytes);
    }

    /// One message of every variant of `ToSkarn` and of every object, event and answer (the
    /// catalogue's samples), the ones that need fds left out.
    fn valid_messages() -> Vec<Vec<u8>> {
        crate::panel::samples::to_skarn()
            .iter()
            .filter(|msg| msg.fds() == FdCount::NONE)
            .map(|msg| wire::encode(msg).unwrap().to_vec())
            .collect()
    }

    /// One message of every variant of `ToHelper`, the secret-carrying ones included, the ones that
    /// need fds left out.
    fn valid_helper_messages() -> Vec<Vec<u8>> {
        crate::panel::samples::to_helper()
            .iter()
            .filter(|msg| msg.fds() == FdCount::NONE)
            .map(|msg| wire::encode(msg).unwrap().to_vec())
            .collect()
    }

    #[test]
    fn well_formed_helper_input_decodes() {
        let mut data = Vec::new();
        for message in valid_helper_messages() {
            packet(
                &mut data,
                0,
                &[&FrameHeader::default().to_bytes()[..], &message].concat(),
            );
        }
        assert_eq!(decode_to_helper(&data), valid_helper_messages().len());
    }

    /// Mutated `ToHelper` messages, the secret-carrying ones included, never panic.
    #[test]
    fn mutated_helper_input_never_panics() {
        let mut rng = Rng(0x5eed_1234_abcd_0002);
        let valid = valid_helper_messages();
        for _ in 0..20_000 {
            let mut data = Vec::new();
            for _ in 0..1 + rng.below(6) {
                let mut bytes = FrameHeader::default().to_bytes().to_vec();
                bytes.extend_from_slice(&valid[rng.below(valid.len())]);
                for _ in 0..rng.below(4) {
                    let at = rng.below(bytes.len());
                    bytes[at] = rng.next() as u8;
                }
                if rng.below(4) == 0 {
                    bytes.truncate(rng.below(bytes.len() + 1));
                }
                packet(&mut data, 0, &bytes);
            }
            decode_to_helper(&data);
        }
    }

    /// A secret with a NUL, which a D-Bus string cannot hold, breaks a bound: the link ends.
    #[test]
    fn a_secret_with_a_nul_does_not_count() {
        use crate::panel::{PromptId, PromptRef};
        let bad = ToHelper::PromptSecret {
            prompt: PromptRef::Bt(PromptId(1)),
            secret: crate::Secret::from_bytes(b"12\x0034").unwrap(),
        };
        let bytes = wire::encode(&bad).unwrap();
        let mut data = Vec::new();
        packet(&mut data, 0, &[&FrameHeader::default().to_bytes()[..], &bytes].concat());
        assert_eq!(decode_to_helper(&data), 0);
    }

    #[test]
    fn well_formed_input_decodes() {
        let mut data = Vec::new();
        for message in valid_messages() {
            packet(
                &mut data,
                0,
                &[&FrameHeader::default().to_bytes()[..], &message].concat(),
            );
        }
        let fds = wire::encode(&ToSkarn::Reply {
            req: ReqId(3),
            result: Ok(Answer::ClipboardContent {
                entries: vec![vec!["text/plain".into()], vec!["image/png".into()]],
            }),
        })
        .unwrap();
        packet(
            &mut data,
            2 << 2,
            &[
                &FrameHeader {
                    flags: 0,
                    nfds: 2,
                    reserved: 0,
                }
                .to_bytes()[..],
                &fds,
            ]
            .concat(),
        );
        assert_eq!(decode_to_skarn(&data), valid_messages().len() + 1);
    }

    /// A message that decodes but breaks a bound counts as an error, as it ends Skarn's link.
    #[test]
    fn a_broken_bound_does_not_count() {
        let mut data = Vec::new();
        let bad = ToSkarn::ClipboardWant {
            serial: 1,
            mime_type: "x".repeat(bounds::STRING + 1),
        };
        let bytes = wire::encode(&bad).unwrap();
        packet(&mut data, 0, &[&FrameHeader::default().to_bytes()[..], &bytes].concat());
        assert_eq!(decode_to_skarn(&data), 0);
    }

    /// What `cargo fuzz` would do, in miniature: random bytes, and valid messages mutated
    /// (bytes flipped, frames cut, flags and fd counts changed). Nothing may panic.
    #[test]
    fn random_and_mutated_input_never_panics() {
        let mut rng = Rng(0x5eed_1234_abcd_0001);
        let valid = valid_messages();
        for _ in 0..20_000 {
            let mut data = Vec::new();
            for _ in 0..1 + rng.below(6) {
                let mut bytes = if rng.below(2) == 0 {
                    let mut header = FrameHeader::default().to_bytes().to_vec();
                    header.extend_from_slice(&valid[rng.below(valid.len())]);
                    header
                } else {
                    (0..rng.below(64)).map(|_| rng.next() as u8).collect()
                };
                for _ in 0..rng.below(4) {
                    if !bytes.is_empty() {
                        let at = rng.below(bytes.len());
                        bytes[at] = rng.next() as u8;
                    }
                }
                if rng.below(4) == 0 {
                    bytes.truncate(rng.below(bytes.len() + 1));
                }
                let control = if rng.below(3) == 0 { rng.next() as u8 & 0x1f } else { 0 };
                packet(&mut data, control, &bytes);
            }
            decode_to_skarn(&data);
        }
    }

    #[test]
    fn a_frame_split_message_decodes_across_packets() {
        // A menu of 500 long labels: about 110 KB, within every bound.
        let node = |id: i32, children: Vec<MenuNode>| MenuNode {
            id,
            label: "l".repeat(200),
            access_key: None,
            kind: MenuKind::Normal,
            enabled: true,
            icon: IconRef::None,
            toggle: Toggle::None,
            shortcut: None,
            submenu: !children.is_empty(),
            children,
        };
        let big = ToSkarn::Reply {
            req: ReqId(1),
            result: Ok(Answer::Menu(MenuTree {
                revision: 1,
                root: node(0, (1..=500).map(|id| node(id, Vec::new())).collect()),
            })),
        };
        let frames = wire::encode_message(&big, Vec::new()).unwrap();
        assert!(frames.len() > 1 && frames[0].bytes.len() == MAX_FRAME_PAYLOAD + 4);
        let mut data = Vec::new();
        for frame in &frames {
            packet(&mut data, 0, &frame.bytes);
        }
        assert_eq!(decode_to_skarn(&data), 1);
    }
}
