//! `/dev/rfkill` (05 ND7, §4.1): which radios are blocked, and blocking and unblocking them.
//!
//! The kernel's character device speaks fixed-size events (`struct rfkill_event`): opening it
//! queues one `ADD` per switch that exists, reading yields them and, later, every `CHANGE`;
//! writing an event asks for a change. Both NetworkManager and BlueZ follow rfkill, so airplane
//! mode and the Bluetooth switch's "unblock first" are writes here and nothing else: the state is
//! derived from the switches ([`Switches::airplane`]), never kept.
//!
//! `SKARN_PANEL_RFKILL=<path>` replaces the device in tests: a regular file whose content is read
//! as events and to which a write appends one, so a test seeds the switches by writing events and
//! reads back what the helper asked for ([`encode`] and [`decode`]). The Landlock ruleset allows
//! writing the device and the seam file, nothing else (`sandbox.rs`).

use std::collections::BTreeMap;
use std::fs::OpenOptions;
use std::io::{self, Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

use skarn_panel_proto::panel::Airplane;

use crate::Seams;

/// The device.
pub const DEVICE: &str = "/dev/rfkill";

/// `struct rfkill_event`'s first eight bytes: the kernel returns more only to a reader that asks
/// for it, and never needs more from a writer.
pub const EVENT_SIZE: usize = 8;

/// The path to read and write: the seam, else the device.
pub fn path(seams: &Seams) -> PathBuf {
    seams.rfkill.clone().unwrap_or_else(|| PathBuf::from(DEVICE))
}

/// `enum rfkill_type`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Kind {
    All,
    Wlan,
    Bluetooth,
    Uwb,
    Wimax,
    Wwan,
    Gps,
    Fm,
    Nfc,
    /// A type this build does not know.
    Other(u8),
}

impl Kind {
    pub fn from_raw(raw: u8) -> Kind {
        match raw {
            0 => Kind::All,
            1 => Kind::Wlan,
            2 => Kind::Bluetooth,
            3 => Kind::Uwb,
            4 => Kind::Wimax,
            5 => Kind::Wwan,
            6 => Kind::Gps,
            7 => Kind::Fm,
            8 => Kind::Nfc,
            other => Kind::Other(other),
        }
    }

    pub fn raw(self) -> u8 {
        match self {
            Kind::All => 0,
            Kind::Wlan => 1,
            Kind::Bluetooth => 2,
            Kind::Uwb => 3,
            Kind::Wimax => 4,
            Kind::Wwan => 5,
            Kind::Gps => 6,
            Kind::Fm => 7,
            Kind::Nfc => 8,
            Kind::Other(raw) => raw,
        }
    }
}

/// `enum rfkill_operation`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Op {
    /// A switch exists (queued for every switch when the device is opened).
    Add,
    /// A switch went away.
    Del,
    /// One switch, by index, changed (a write asks for it; a read reports it).
    Change,
    /// Every switch of a type: what airplane mode writes.
    ChangeAll,
    Other(u8),
}

impl Op {
    fn from_raw(raw: u8) -> Op {
        match raw {
            0 => Op::Add,
            1 => Op::Del,
            2 => Op::Change,
            3 => Op::ChangeAll,
            other => Op::Other(other),
        }
    }

    fn raw(self) -> u8 {
        match self {
            Op::Add => 0,
            Op::Del => 1,
            Op::Change => 2,
            Op::ChangeAll => 3,
            Op::Other(raw) => raw,
        }
    }
}

/// One event: a switch's index, its type, what happened, and its two blocks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Event {
    pub idx: u32,
    pub kind: Kind,
    pub op: Op,
    /// Blocked by software (what the user toggles).
    pub soft: bool,
    /// Blocked by a hardware switch (the user cannot undo it from here).
    pub hard: bool,
}

/// The bytes of `event`, in the machine's byte order as the kernel reads them.
pub fn encode(event: &Event) -> [u8; EVENT_SIZE] {
    let mut bytes = [0; EVENT_SIZE];
    bytes[..4].copy_from_slice(&event.idx.to_ne_bytes());
    bytes[4] = event.kind.raw();
    bytes[5] = event.op.raw();
    bytes[6] = u8::from(event.soft);
    bytes[7] = u8::from(event.hard);
    bytes
}

/// The event `bytes` hold (at least [`EVENT_SIZE`] of them; a longer record's tail is ignored).
pub fn decode(bytes: &[u8]) -> Option<Event> {
    let bytes = bytes.get(..EVENT_SIZE)?;
    Some(Event {
        idx: u32::from_ne_bytes(bytes[..4].try_into().ok()?),
        kind: Kind::from_raw(bytes[4]),
        op: Op::from_raw(bytes[5]),
        soft: bytes[6] != 0,
        hard: bytes[7] != 0,
    })
}

/// The blocks of one radio type, summed over its switches.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Block {
    /// No switch of that type exists (or the device could not be read).
    Unknown,
    Unblocked,
    /// Blocked by software only: [`set_blocked`] can undo it.
    Soft,
    /// Blocked by a hardware switch (on any switch of the type).
    Hard,
}

/// The switches the device has told of.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Switches {
    switches: BTreeMap<u32, (Kind, bool, bool)>,
}

impl Switches {
    /// Applies one event.
    pub fn apply(&mut self, event: Event) {
        match event.op {
            Op::Add | Op::Change => {
                self.switches.insert(event.idx, (event.kind, event.soft, event.hard));
            }
            Op::Del => {
                self.switches.remove(&event.idx);
            }
            // A request to every switch of a type: the seam file records one, and a reader of it
            // sees what the kernel would have reported.
            Op::ChangeAll => {
                for (kind, soft, _) in self.switches.values_mut() {
                    if event.kind == Kind::All || *kind == event.kind {
                        *soft = event.soft;
                    }
                }
            }
            Op::Other(_) => {}
        }
    }

    /// The switches `bytes` (a read of the device) describe.
    pub fn from_bytes(bytes: &[u8]) -> Switches {
        let mut switches = Switches::default();
        for record in bytes.chunks_exact(EVENT_SIZE) {
            if let Some(event) = decode(record) {
                switches.apply(event);
            }
        }
        switches
    }

    pub fn is_empty(&self) -> bool {
        self.switches.is_empty()
    }

    /// Whether a switch of `kind` exists.
    pub fn has(&self, kind: Kind) -> bool {
        self.switches.values().any(|(candidate, ..)| *candidate == kind)
    }

    /// The block of `kind`: hard when any of its switches is, else soft when any is.
    pub fn blocked(&self, kind: Kind) -> Block {
        let mut found = Block::Unknown;
        for (candidate, soft, hard) in self.switches.values() {
            if *candidate != kind {
                continue;
            }
            found = match (found, *hard, *soft) {
                (_, true, _) | (Block::Hard, ..) => Block::Hard,
                (_, _, true) | (Block::Soft, ..) => Block::Soft,
                _ => Block::Unblocked,
            };
        }
        found
    }

    /// Airplane mode: every radio the panel handles (Wi-Fi, Bluetooth, WWAN) that exists is
    /// soft-blocked. `None` when none of them exists, so there is nothing to show.
    pub fn airplane(&self) -> Option<Airplane> {
        let kinds = [Kind::Wlan, Kind::Bluetooth, Kind::Wwan];
        let present: Vec<Block> = kinds
            .iter()
            .filter(|kind| self.has(**kind))
            .map(|kind| self.blocked(*kind))
            .collect();
        (!present.is_empty()).then(|| Airplane {
            all_soft_blocked: present.iter().all(|block| matches!(block, Block::Soft | Block::Hard)),
        })
    }
}

/// Reads the switches from `path`: everything the device yields at once (the `ADD` it queues per
/// switch), without waiting for more. A blocking call of a few microseconds: run it where a
/// short read is fine.
pub fn read_state(path: &Path) -> io::Result<Switches> {
    let mut file = OpenOptions::new()
        .read(true)
        .custom_flags(rustix::fs::OFlags::NONBLOCK.bits() as i32 | rustix::fs::OFlags::CLOEXEC.bits() as i32)
        .open(path)?;
    let mut bytes = Vec::new();
    let mut buffer = [0u8; 16 * EVENT_SIZE];
    loop {
        match file.read(&mut buffer) {
            Ok(0) => break,
            Ok(read) => bytes.extend_from_slice(&buffer[..read]),
            // The device has nothing more queued.
            Err(err) if err.kind() == io::ErrorKind::WouldBlock => break,
            Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
            Err(err) => return Err(err),
        }
        // The kernel caps its queue; a regular file ends with `Ok(0)`. Either way, stop at a
        // sane size rather than read forever.
        if bytes.len() > 4096 * EVENT_SIZE {
            break;
        }
    }
    Ok(Switches::from_bytes(&bytes))
}

/// Blocks (`blocked`) or unblocks every switch of `kind` (`RFKILL_OP_CHANGE_ALL`). A hardware
/// block stays: the kernel refuses to lift it.
pub fn set_blocked(path: &Path, kind: Kind, blocked: bool) -> io::Result<()> {
    let event = Event {
        idx: 0,
        kind,
        op: Op::ChangeAll,
        soft: blocked,
        hard: false,
    };
    // Appends on a regular file (the seam), a plain write on the device.
    let mut file = OpenOptions::new()
        .write(true)
        .append(true)
        .custom_flags(rustix::fs::OFlags::CLOEXEC.bits() as i32)
        .open(path)?;
    file.write_all(&encode(&event))
}

/// Airplane mode on or off: Wi-Fi, Bluetooth and WWAN together.
pub fn set_airplane(path: &Path, on: bool) -> io::Result<()> {
    for kind in [Kind::Wlan, Kind::Bluetooth, Kind::Wwan] {
        set_blocked(path, kind, on)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn add(idx: u32, kind: Kind, soft: bool, hard: bool) -> Event {
        Event {
            idx,
            kind,
            op: Op::Add,
            soft,
            hard,
        }
    }

    fn write_events(path: &Path, events: &[Event]) {
        let bytes: Vec<u8> = events.iter().flat_map(|event| encode(event)).collect();
        std::fs::write(path, bytes).unwrap();
    }

    #[test]
    fn events_round_trip_and_a_short_record_is_nothing() {
        let event = Event {
            idx: 0x0102_0304,
            kind: Kind::Bluetooth,
            op: Op::ChangeAll,
            soft: true,
            hard: false,
        };
        assert_eq!(decode(&encode(&event)), Some(event));
        assert_eq!(decode(&encode(&event)[..7]), None);
        assert_eq!(Kind::from_raw(77), Kind::Other(77));
        assert_eq!(Kind::Other(77).raw(), 77);
    }

    #[test]
    fn a_block_is_the_worst_of_a_types_switches() {
        let mut switches = Switches::default();
        assert_eq!(switches.blocked(Kind::Wlan), Block::Unknown);
        assert_eq!(switches.airplane(), None);
        switches.apply(add(0, Kind::Wlan, false, false));
        switches.apply(add(1, Kind::Wlan, true, false));
        switches.apply(add(2, Kind::Bluetooth, false, true));
        assert_eq!(switches.blocked(Kind::Wlan), Block::Soft);
        assert_eq!(switches.blocked(Kind::Bluetooth), Block::Hard);
        assert_eq!(switches.blocked(Kind::Wwan), Block::Unknown);
        switches.apply(Event {
            idx: 1,
            kind: Kind::Wlan,
            op: Op::Del,
            soft: false,
            hard: false,
        });
        assert_eq!(switches.blocked(Kind::Wlan), Block::Unblocked);
    }

    #[test]
    fn airplane_mode_is_derived_from_the_radios_that_exist() {
        let mut switches = Switches::default();
        switches.apply(add(0, Kind::Wlan, true, false));
        assert_eq!(switches.airplane(), Some(Airplane { all_soft_blocked: true }));
        switches.apply(add(1, Kind::Bluetooth, false, false));
        assert_eq!(
            switches.airplane(),
            Some(Airplane {
                all_soft_blocked: false
            })
        );
        // A GPS switch is not one of the three.
        switches.apply(add(2, Kind::Gps, false, false));
        switches.apply(Event {
            idx: 0,
            kind: Kind::All,
            op: Op::ChangeAll,
            soft: true,
            hard: false,
        });
        assert_eq!(switches.airplane(), Some(Airplane { all_soft_blocked: true }));
    }

    #[test]
    fn the_state_is_read_from_the_seam_file() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("rfkill");
        write_events(
            &file,
            &[add(0, Kind::Wlan, false, false), add(1, Kind::Bluetooth, true, false)],
        );
        let switches = read_state(&file).unwrap();
        assert_eq!(switches.blocked(Kind::Wlan), Block::Unblocked);
        assert_eq!(switches.blocked(Kind::Bluetooth), Block::Soft);
        assert!(read_state(&dir.path().join("missing")).is_err());
    }

    /// A write is an appended `CHANGE_ALL` that a read of the same file reflects, which is how
    /// the headless suite checks that airplane mode reached `/dev/rfkill`'s stand-in.
    #[test]
    fn writes_append_requests_the_next_read_applies() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("rfkill");
        write_events(
            &file,
            &[
                add(0, Kind::Wlan, false, false),
                add(1, Kind::Bluetooth, false, false),
                add(2, Kind::Wwan, false, true),
            ],
        );
        set_airplane(&file, true).unwrap();
        let bytes = std::fs::read(&file).unwrap();
        assert_eq!(bytes.len(), (3 + 3) * EVENT_SIZE);
        assert_eq!(decode(&bytes[3 * EVENT_SIZE..]).unwrap().op, Op::ChangeAll);
        let switches = read_state(&file).unwrap();
        assert_eq!(switches.airplane(), Some(Airplane { all_soft_blocked: true }));
        assert_eq!(switches.blocked(Kind::Wwan), Block::Hard);

        set_blocked(&file, Kind::Bluetooth, false).unwrap();
        let switches = read_state(&file).unwrap();
        assert_eq!(switches.blocked(Kind::Bluetooth), Block::Unblocked);
        assert_eq!(switches.blocked(Kind::Wlan), Block::Soft);
    }

    #[test]
    fn the_seam_replaces_the_device() {
        assert_eq!(path(&Seams::default()), Path::new(DEVICE));
        let seams = Seams {
            rfkill: Some("/tmp/x".into()),
            ..Seams::default()
        };
        assert_eq!(path(&seams), Path::new("/tmp/x"));
    }
}
