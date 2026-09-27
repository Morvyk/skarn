//! The types both links share (01 §6.1): request ids, the services and their states, how icons
//! are named, the replicated domains and the watch set. The message catalogue that uses them
//! (`panel`, `auth`, the remaining common types, the bounds) is PROTO.2's.
//!
//! Enum variant order is wire format: variants are appended, never inserted (01 §4.1).

use std::fmt;

use bitflags::bitflags;
use serde::{Deserialize, Deserializer, Serialize, Serializer};

pub use crate::BuildId;
pub use crate::secret::{Secret, SecretPage};

/// A request's id, unique among the pending ones (01 §5.3). Ids start at 1 and wrap past
/// `u32::MAX` back to 1; 0 is never used.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct ReqId(pub u32);

impl ReqId {
    pub const FIRST: ReqId = ReqId(1);

    /// The id after this one.
    pub fn next(self) -> ReqId {
        ReqId(self.0.checked_add(1).unwrap_or(1))
    }
}

/// A service of a helper, with a state of its own (01 §6.1).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub enum Service {
    // skarn-panel-helper
    SessionBus,
    SystemBus,
    Apps,
    Tray,
    TrayWatcher,
    Notifications,
    Mpris,
    Audio,
    Stats,
    Weather,
    Calc,
    Clipboard,
    Wallpapers,
    Power,
    SleepLock,
    // skarn-auth
    Pam,
    Polkit,
}

/// Where a service stands.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ServiceState {
    Starting,
    Ready,
    /// Switched off in `[panel]`.
    Disabled,
    /// A D-Bus name it needs is held by another program.
    Taken {
        owner_pid: Option<u32>,
        owner: Option<String>,
    },
    Unavailable {
        reason: Unavailable,
        detail: String,
    },
}

/// Why a service is unavailable.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Unavailable {
    NoSessionBus,
    NoSystemBus,
    NoPipeWire,
    NoGpu,
    NotInstalled,
    Offline,
    NoPlace,
    NotInSession,
    Denied,
    Failed,
}

/// Pixels the helper decoded, named by content: the first 16 bytes of SHA-256 over the format,
/// size and packed rows (01 §5.6). The same pixels always have the same id, so Skarn stores them
/// once whoever references them.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct ImageId(pub [u8; 16]);

impl fmt::Debug for ImageId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("ImageId(")?;
        for byte in &self.0[..4] {
            write!(f, "{byte:02x}")?;
        }
        f.write_str("…)")
    }
}

/// How to draw an icon.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum IconRef {
    None,
    /// A theme icon name: Skarn resolves it at the exact physical size.
    Name(String),
    /// Pixels the helper decoded (app-supplied files, pixmaps, `IconThemePath` lookups).
    Image(ImageId),
}

/// A replicated domain (01 §5.2): each is replaced whole by a snapshot and changed by deltas,
/// independently of the others.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub enum Domain {
    Apps,
    Favourites,
    Tray,
    Notifications,
    Prefs,
    Audio,
    Players,
    Stats,
    Weather,
    Clipboard,
    Wallpapers,
    Power,
}

impl Domain {
    /// Every domain, in wire order.
    pub const ALL: [Domain; 12] = [
        Domain::Apps,
        Domain::Favourites,
        Domain::Tray,
        Domain::Notifications,
        Domain::Prefs,
        Domain::Audio,
        Domain::Players,
        Domain::Stats,
        Domain::Weather,
        Domain::Clipboard,
        Domain::Wallpapers,
        Domain::Power,
    ];

    /// This domain's bit in a [`DomainSet`].
    pub fn set(self) -> DomainSet {
        DomainSet::from_bits_retain(1 << self as u16)
    }
}

bitflags! {
    /// A set of [`Domain`]s, one bit each in [`Domain`]'s order.
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
    pub struct DomainSet: u16 {
        const APPS = 1 << 0;
        const FAVOURITES = 1 << 1;
        const TRAY = 1 << 2;
        const NOTIFICATIONS = 1 << 3;
        const PREFS = 1 << 4;
        const AUDIO = 1 << 5;
        const PLAYERS = 1 << 6;
        const STATS = 1 << 7;
        const WEATHER = 1 << 8;
        const CLIPBOARD = 1 << 9;
        const WALLPAPERS = 1 << 10;
        const POWER = 1 << 11;
    }
}

bitflags! {
    /// What Skarn shows at the moment and therefore wants kept fresh (01 §6.1): the helper
    /// samples, polls or sends these only while their bit is set.
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
    pub struct WatchSet: u16 {
        const STATS = 1 << 0;
        const WEATHER = 1 << 1;
        const PLAYER_POSITIONS = 1 << 2;
        const CLIPBOARD = 1 << 3;
        const WALLPAPERS = 1 << 4;
        const TRAY_TOOLTIPS = 1 << 5;
    }
}

/// Bit sets travel as their `u16`; a bit this build does not define is a decode error, as an
/// unknown enum variant is.
macro_rules! bits_serde {
    ($set:ty, $name:literal) => {
        impl Serialize for $set {
            fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                self.bits().serialize(serializer)
            }
        }

        impl<'de> Deserialize<'de> for $set {
            fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                let bits = u16::deserialize(deserializer)?;
                <$set>::from_bits(bits)
                    .ok_or_else(|| serde::de::Error::custom(format_args!("unknown {} bits {bits:#06x}", $name)))
            }
        }
    };
}

bits_serde!(DomainSet, "domain");
bits_serde!(WatchSet, "watch");

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wire::{WireError, decode, encode};

    fn round_trip<T: Serialize + serde::de::DeserializeOwned + PartialEq + fmt::Debug>(value: T) {
        let bytes = encode(&value).unwrap();
        assert_eq!(decode::<T>(&bytes).unwrap(), value);
    }

    #[test]
    fn common_types_round_trip() {
        round_trip(ReqId(u32::MAX));
        round_trip(Service::Polkit);
        round_trip(ServiceState::Taken {
            owner_pid: Some(42),
            owner: Some(":1.7".into()),
        });
        round_trip(ServiceState::Unavailable {
            reason: Unavailable::NoPipeWire,
            detail: "no socket".into(),
        });
        round_trip(IconRef::Name("firefox".into()));
        round_trip(IconRef::Image(ImageId([9; 16])));
        round_trip(Domain::Power);
        round_trip(DomainSet::APPS | DomainSet::POWER);
        round_trip(WatchSet::all());
        round_trip(crate::BUILD_ID);
    }

    /// Variant order is the wire format: these bytes change only if a variant is inserted or
    /// moved (appending keeps them).
    #[test]
    fn variant_indices_are_stable() {
        assert_eq!(&encode(&Service::SessionBus).unwrap()[..], &[0]);
        assert_eq!(&encode(&Service::SleepLock).unwrap()[..], &[14]);
        assert_eq!(&encode(&Service::Polkit).unwrap()[..], &[16]);
        assert_eq!(&encode(&Unavailable::Failed).unwrap()[..], &[9]);
        assert_eq!(&encode(&Domain::Power).unwrap()[..], &[11]);
        assert_eq!(&encode(&IconRef::Image(ImageId([1; 16]))).unwrap()[..3], &[2, 1, 1]);
        assert_eq!(&encode(&ReqId(300)).unwrap()[..], &[0xac, 0x02]);
        assert_eq!(&encode(&DomainSet::POWER).unwrap()[..], &[0x80, 0x10]);
    }

    #[test]
    fn domains_map_to_their_bits() {
        let all = Domain::ALL
            .iter()
            .fold(DomainSet::empty(), |set, domain| set | domain.set());
        assert_eq!(all, DomainSet::all());
        assert_eq!(Domain::Weather.set(), DomainSet::WEATHER);
    }

    #[test]
    fn unknown_bits_do_not_decode() {
        let bytes = encode(&0x8000u16).unwrap();
        assert!(matches!(decode::<DomainSet>(&bytes), Err(WireError::Decode(_))));
        assert!(matches!(
            decode::<WatchSet>(&encode(&0x40u16).unwrap()),
            Err(WireError::Decode(_))
        ));
    }

    #[test]
    fn req_ids_wrap_past_zero() {
        assert_eq!(ReqId::FIRST.next(), ReqId(2));
        assert_eq!(ReqId(u32::MAX).next(), ReqId(1));
    }
}
