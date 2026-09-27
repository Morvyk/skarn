//! The body of the fuzz targets (`panel-proto/fuzz/`, run with `cargo fuzz run decode_to_skarn`;
//! not part of `make check`): whatever bytes a helper sends, Skarn's reassembly and decoding end
//! in a message or an error, never a panic (01 §4.5). The bodies live here so that the ordinary
//! test suite runs them too, over pseudo-random input, on machines without `cargo fuzz`.

use std::os::fd::OwnedFd;

use serde::{Deserialize, Serialize};

use crate::BuildId;
use crate::common::{DomainSet, IconRef, ReqId, Service, ServiceState, WatchSet};
use crate::secret::Secret;
use crate::wire::{self, FdCount, Receiver, WireMessage};

/// What `decode_to_skarn` decodes. Until the catalogue exists (PROTO.2 makes this
/// `crate::panel::ToSkarn`), a stand-in envelope over the common types, the variable-length ones
/// and a secret included.
pub type ToSkarn = StandIn;

/// The stand-in envelope; see [`ToSkarn`].
#[derive(Debug, PartialEq, Serialize, Deserialize)]
pub enum StandIn {
    Hello {
        build: BuildId,
        pid: u32,
        version: String,
        services: Vec<Service>,
    },
    Status {
        service: Service,
        state: ServiceState,
    },
    Done {
        seq: u64,
    },
    Reply {
        req: ReqId,
        icon: Option<IconRef>,
    },
    Sets {
        domains: DomainSet,
        watch: WatchSet,
    },
    Unlock {
        attempt: u64,
        secret: Secret,
    },
    /// Carries one or two fds.
    Fds {
        count: u8,
    },
}

impl WireMessage for StandIn {
    fn fds(&self) -> FdCount {
        match self {
            StandIn::Fds { .. } => FdCount::Between(1, 2),
            _ => FdCount::NONE,
        }
    }

    fn kind(&self) -> &'static str {
        match self {
            StandIn::Hello { .. } => "hello",
            StandIn::Status { .. } => "status",
            StandIn::Done { .. } => "done",
            StandIn::Reply { .. } => "reply",
            StandIn::Sets { .. } => "sets",
            StandIn::Unlock { .. } => "unlock",
            StandIn::Fds { .. } => "fds",
        }
    }
}

/// The `decode_to_skarn` target: `data` as a sequence of packets fed to one [`Receiver`], each
/// completed message decoded as [`ToSkarn`].
pub fn decode_to_skarn(data: &[u8]) -> usize {
    decode_packets::<ToSkarn>(data)
}

/// Splits `data` into packets and feeds them to one receiver as `recv` would, decoding every
/// message it completes as `T`; after an error it starts over, as a new link would. Each packet
/// is a control byte (bit 0 `MSG_TRUNC`, bit 1 `MSG_CTRUNC`, bits 2–4 the fds that came with it),
/// a little-endian `u32` length, and that many bytes (fewer at the end of the input). Returns
/// how many messages decoded, so the work cannot be optimised away.
pub fn decode_packets<T: WireMessage>(mut data: &[u8]) -> usize {
    let mut rx = Receiver::new();
    let mut decoded = 0;
    while let [control, a, b, c, d, rest @ ..] = data {
        let len = (u32::from_le_bytes([*a, *b, *c, *d]) as usize).min(rest.len());
        let (packet, tail) = rest.split_at(len);
        data = tail;
        let fds: Vec<OwnedFd> = (0..usize::from(control >> 2 & 7)).filter_map(|_| spare_fd()).collect();
        match rx.push_packet(packet, fds, control & 1 != 0, control & 2 != 0) {
            Ok(Some(message)) => {
                if wire::decode_message::<T>(message).is_ok() {
                    decoded += 1;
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
    use crate::wire::{FrameHeader, MAX_FRAME_PAYLOAD};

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

    fn valid_messages() -> Vec<Vec<u8>> {
        let messages = [
            StandIn::Hello {
                build: crate::BUILD_ID,
                pid: 7,
                version: "0.1.0 (test)".into(),
                services: vec![Service::Apps],
            },
            StandIn::Status {
                service: Service::Pam,
                state: ServiceState::Ready,
            },
            StandIn::Done { seq: 1 << 40 },
            StandIn::Reply {
                req: ReqId(9),
                icon: Some(IconRef::Name("x".into())),
            },
            StandIn::Sets {
                domains: DomainSet::all(),
                watch: WatchSet::CLIPBOARD,
            },
            StandIn::Unlock {
                attempt: 1,
                secret: Secret::from_bytes(b"pw").unwrap(),
            },
        ];
        messages.iter().map(|msg| wire::encode(msg).unwrap().to_vec()).collect()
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
        let fds = wire::encode(&StandIn::Fds { count: 2 }).unwrap();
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
        assert_eq!(decode_to_skarn(&data), 7);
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
        let secret = StandIn::Hello {
            build: crate::BUILD_ID,
            pid: 1,
            version: "v".repeat(100_000),
            services: vec![],
        };
        let frames = wire::encode_message(&secret, Vec::new()).unwrap();
        assert!(frames.len() > 1 && frames[0].bytes.len() == MAX_FRAME_PAYLOAD + 4);
        let mut data = Vec::new();
        for frame in &frames {
            packet(&mut data, 0, &frame.bytes);
        }
        assert_eq!(decode_to_skarn(&data), 1);
    }
}
