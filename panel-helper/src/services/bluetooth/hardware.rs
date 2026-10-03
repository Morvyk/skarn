//! What the machine says about Bluetooth without BlueZ (05 §2.4): whether an adapter exists in
//! `/sys/class/bluetooth` (so a stopped daemon still shows its button and the "not running"
//! message), and the Bluetooth radio's rfkill block, read and followed.
//!
//! Both have a seam for tests (`SKARN_PANEL_BT_SYSFS`, `SKARN_PANEL_RFKILL`, [`crate::Seams`]); the
//! real `/sys` and `/dev/rfkill` are only read when no seam is set, and a test always sets both.

use std::io;
use std::os::fd::AsFd;
use std::path::{Path, PathBuf};

use inotify::{Inotify, WatchMask};
use skarn_panel_proto::panel::{Airplane, BtRfkill};
use tokio::io::unix::AsyncFd;

use crate::Seams;
use crate::services::rfkill::{self, Block, Kind, Switches};

/// Where the kernel lists Bluetooth adapters.
pub const SYSFS: &str = "/sys/class/bluetooth";

/// Whether the machine has a Bluetooth adapter: an entry `hci<N>` in the sysfs directory.
pub fn has_adapter(seams: &Seams) -> bool {
    let dir = seams.bt_sysfs.clone().unwrap_or_else(|| PathBuf::from(SYSFS));
    std::fs::read_dir(dir)
        .map(|entries| {
            entries
                .flatten()
                .any(|entry| is_adapter_name(&entry.file_name().to_string_lossy()))
        })
        .unwrap_or(false)
}

/// `hci0`, `hci12`: not `hci0:256` (a connection handle) nor `rfkill3`.
fn is_adapter_name(name: &str) -> bool {
    name.strip_prefix("hci")
        .is_some_and(|number| !number.is_empty() && number.bytes().all(|byte| byte.is_ascii_digit()))
}

/// The radio's block and airplane mode, as of now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Radio {
    pub rfkill: BtRfkill,
    pub airplane: Option<Airplane>,
    /// The kernel lists a Bluetooth switch.
    pub switch: bool,
}

impl Radio {
    /// Nothing is known (the device cannot be read).
    pub const UNKNOWN: Radio = Radio {
        rfkill: BtRfkill::Unknown,
        airplane: None,
        switch: false,
    };

    pub fn of(switches: &Switches) -> Radio {
        Radio {
            rfkill: match switches.blocked(Kind::Bluetooth) {
                Block::Unknown => BtRfkill::Unknown,
                Block::Unblocked => BtRfkill::Unblocked,
                Block::Soft => BtRfkill::SoftBlocked,
                Block::Hard => BtRfkill::HardBlocked,
            },
            airplane: switches.airplane(),
            switch: switches.has(Kind::Bluetooth),
        }
    }
}

/// Reads the radio's state from the device or its seam.
pub fn read_radio(seams: &Seams) -> Radio {
    match rfkill::read_state(&rfkill::path(seams)) {
        Ok(switches) => Radio::of(&switches),
        Err(err) => {
            tracing::debug!("cannot read rfkill: {err}");
            Radio::UNKNOWN
        }
    }
}

/// Wakes when rfkill may have changed: the device becoming readable, or, for the seam file, a write
/// to it. The caller then reads the state again ([`read_radio`]); a woken reader that finds nothing
/// new costs one read of a few bytes.
pub enum Watch {
    /// `/dev/rfkill`: readable when a switch changes.
    Device(Box<AsyncFd<std::fs::File>>),
    /// The seam file: a regular file does not poll, so inotify says when it was written.
    File(Box<inotify::EventStream<[u8; 256]>>),
    /// Nothing to follow (no device, no permission): never wakes.
    None,
}

impl Watch {
    /// Starts following the device (or the seam file of `seams`).
    pub fn start(seams: &Seams) -> Watch {
        let path = rfkill::path(seams);
        match open(&path, seams.rfkill.is_some()) {
            Ok(watch) => watch,
            Err(err) => {
                tracing::debug!("cannot follow rfkill at {}: {err}", path.display());
                Watch::None
            }
        }
    }

    /// Resolves when the state may have changed; pends forever for [`Watch::None`] and when the
    /// stream ended.
    pub async fn changed(&mut self) {
        match self {
            Watch::Device(fd) => loop {
                let Ok(mut guard) = fd.readable().await else {
                    return std::future::pending().await;
                };
                // Drain what the kernel queued: the state is read afresh by the caller.
                let mut buffer = [0u8; 16 * rfkill::EVENT_SIZE];
                let drained = guard.try_io(|inner| {
                    use std::io::Read;
                    inner.get_ref().read(&mut buffer)
                });
                match drained {
                    // Would block: not actually ready, wait again.
                    Err(_would_block) => continue,
                    Ok(Ok(0)) | Ok(Err(_)) => return std::future::pending().await,
                    Ok(Ok(_)) => return,
                }
            },
            Watch::File(events) => {
                use futures_util::StreamExt;
                if events.next().await.is_none() {
                    std::future::pending::<()>().await;
                }
            }
            Watch::None => std::future::pending().await,
        }
    }
}

fn open(path: &Path, seam: bool) -> io::Result<Watch> {
    if seam {
        let inotify = Inotify::init()?;
        inotify
            .watches()
            .add(path, WatchMask::MODIFY | WatchMask::CLOSE_WRITE)?;
        return Ok(Watch::File(Box::new(inotify.into_event_stream([0u8; 256])?)));
    }
    use std::os::unix::fs::OpenOptionsExt;
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(rustix::fs::OFlags::NONBLOCK.bits() as i32 | rustix::fs::OFlags::CLOEXEC.bits() as i32)
        .open(path)?;
    let _ = file.as_fd();
    Ok(Watch::Device(Box::new(AsyncFd::new(file)?)))
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::services::rfkill::{Event, Op};

    fn seams(dir: &Path) -> Seams {
        Seams {
            bt_sysfs: Some(dir.join("sys")),
            rfkill: Some(dir.join("rfkill")),
            ..Seams::default()
        }
    }

    fn write(path: &Path, events: &[Event]) {
        let bytes: Vec<u8> = events.iter().flat_map(rfkill::encode).collect();
        std::fs::write(path, bytes).unwrap();
    }

    fn add(idx: u32, kind: Kind, soft: bool, hard: bool) -> Event {
        Event {
            idx,
            kind,
            op: Op::Add,
            soft,
            hard,
        }
    }

    #[test]
    fn an_adapter_is_an_hci_entry_in_the_sysfs_seam() {
        let dir = tempfile::tempdir().unwrap();
        let seams = seams(dir.path());
        assert!(!has_adapter(&seams), "no directory");
        std::fs::create_dir_all(dir.path().join("sys/hci0:256")).unwrap();
        std::fs::create_dir_all(dir.path().join("sys/rfkill3")).unwrap();
        assert!(
            !has_adapter(&seams),
            "a connection handle and a switch are not adapters"
        );
        std::fs::create_dir_all(dir.path().join("sys/hci0")).unwrap();
        assert!(has_adapter(&seams));
        assert!(is_adapter_name("hci12") && !is_adapter_name("hci") && !is_adapter_name("hcix"));
    }

    #[test]
    fn the_radio_is_read_from_the_rfkill_seam() {
        let dir = tempfile::tempdir().unwrap();
        let seams = seams(dir.path());
        assert_eq!(read_radio(&seams), Radio::UNKNOWN, "no file");
        write(
            &dir.path().join("rfkill"),
            &[add(0, Kind::Wlan, false, false), add(1, Kind::Bluetooth, true, false)],
        );
        let radio = read_radio(&seams);
        assert_eq!(radio.rfkill, BtRfkill::SoftBlocked);
        assert!(radio.switch);
        assert_eq!(
            radio.airplane,
            Some(Airplane {
                all_soft_blocked: false
            })
        );
        write(&dir.path().join("rfkill"), &[add(1, Kind::Bluetooth, false, true)]);
        assert_eq!(read_radio(&seams).rfkill, BtRfkill::HardBlocked);
        write(&dir.path().join("rfkill"), &[add(0, Kind::Wlan, true, false)]);
        let radio = read_radio(&seams);
        assert_eq!((radio.rfkill, radio.switch), (BtRfkill::Unknown, false));
    }

    #[tokio::test]
    async fn a_write_to_the_seam_file_wakes_the_watch() {
        let dir = tempfile::tempdir().unwrap();
        let seams = seams(dir.path());
        write(&dir.path().join("rfkill"), &[add(1, Kind::Bluetooth, false, false)]);
        let mut watch = Watch::start(&seams);
        assert!(matches!(watch, Watch::File(_)));
        assert!(
            tokio::time::timeout(Duration::from_millis(100), watch.changed())
                .await
                .is_err()
        );
        write(&dir.path().join("rfkill"), &[add(1, Kind::Bluetooth, true, false)]);
        tokio::time::timeout(Duration::from_secs(5), watch.changed())
            .await
            .expect("a write wakes the watch");
        assert_eq!(read_radio(&seams).rfkill, BtRfkill::SoftBlocked);
    }

    #[tokio::test]
    async fn a_seam_that_is_not_there_never_wakes() {
        let dir = tempfile::tempdir().unwrap();
        let mut watch = Watch::start(&seams(dir.path()));
        assert!(matches!(watch, Watch::None));
        assert!(
            tokio::time::timeout(Duration::from_millis(50), watch.changed())
                .await
                .is_err()
        );
    }
}
