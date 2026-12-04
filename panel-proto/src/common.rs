//! The types both links share (01 §6.1): request ids, the services and their states, how icons
//! are named, the replicated domains and the watch set, images (01 §5.6), failures (01 §5.3), the
//! helpers' `Hello`, and the bounds of 01 §5.7 with the [`Validate`] trait that checks them.
//!
//! Enum variant order is wire format: variants are appended, never inserted (01 §4.1).

use std::fmt;

use bitflags::bitflags;
use serde::{Deserialize, Serialize};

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
    // skarn-panel-helper, appended by the Network and Bluetooth widgets
    Network,
    Bluetooth,
    // skarn-panel-helper, appended by the control centre's batteries
    Batteries,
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
    /// Installed, but its daemon is not on the bus (NetworkManager, bluetoothd); the helper never
    /// starts it.
    NotRunning,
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
    Network,
    Bluetooth,
    Batteries,
}

impl Domain {
    /// Every domain, in wire order.
    pub const ALL: [Domain; 15] = [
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
        Domain::Network,
        Domain::Bluetooth,
        Domain::Batteries,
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
        const NETWORK = 1 << 12;
        const BLUETOOTH = 1 << 13;
        const BATTERIES = 1 << 14;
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
        /// The Network popup is open: Wi-Fi scans run (and, in the helper, only now).
        const NETWORK = 1 << 6;
        /// The Bluetooth popup is open: device discovery runs (and, in the helper, only now).
        const BLUETOOTH = 1 << 7;
    }
}

/// Bit sets travel as their integer (`$bits`); a bit this build does not define is a decode
/// error, as an unknown enum variant is.
macro_rules! bits_serde {
    ($set:ty, $bits:ty, $name:literal) => {
        impl serde::Serialize for $set {
            fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                self.bits().serialize(serializer)
            }
        }

        impl<'de> serde::Deserialize<'de> for $set {
            fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                let bits = <$bits>::deserialize(deserializer)?;
                <$set>::from_bits(bits)
                    .ok_or_else(|| serde::de::Error::custom(format_args!("unknown {} bits {bits:#06x}", $name)))
            }
        }
    };
}
#[cfg_attr(not(feature = "panel"), allow(unused_imports))]
pub(crate) use bits_serde;

bits_serde!(DomainSet, u16, "domain");
bits_serde!(WatchSet, u16, "watch");

/// The bounds of 01 §5.7 (and of 01 §6.5 for the auth link): the helpers truncate on a character
/// boundary and cap before sending, and the receiver checks the same numbers with [`Validate`], so
/// a helper bug is a loud protocol error rather than a panel that grows without limit (01 §4.5).
/// Lengths are in bytes of UTF-8.
pub mod bounds {
    /// Any string that is not listed below.
    pub const STRING: usize = 1024;
    /// A file system path or a URL of a clipboard entry: `PATH_MAX`, where 01 §5.7's 1 KiB would
    /// refuse real paths.
    pub const PATH: usize = 4096;
    /// An app's name and generic name.
    pub const APP_NAME: usize = 256;
    /// An app's comment.
    pub const APP_COMMENT: usize = 1024;
    /// An app's keywords, and each keyword's length.
    pub const APP_KEYWORDS: usize = 32;
    pub const APP_KEYWORD: usize = 64;
    /// Apps in the catalogue.
    pub const APPS: usize = 5000;
    /// Actions of one app.
    pub const APP_ACTIONS: usize = 32;
    /// Arguments of an argv, and each argument's length.
    pub const ARGV: usize = 64;
    pub const ARG: usize = 4096;
    /// Tray items.
    pub const TRAY_ITEMS: usize = 64;
    /// Nodes of a menu tree, its depth below the root, and a node's label.
    pub const MENU_NODES: usize = 1000;
    pub const MENU_DEPTH: usize = 8;
    pub const MENU_LABEL: usize = 256;
    /// A notification's summary; its body (the text of all its spans), the spans and the links.
    pub const NOTIF_SUMMARY: usize = 1024;
    pub const NOTIF_BODY: usize = 16 * 1024;
    pub const NOTIF_SPANS: usize = 512;
    pub const NOTIF_LINKS: usize = 32;
    pub const NOTIF_LINK: usize = 2048;
    /// A notification's actions and each action's label.
    pub const NOTIF_ACTIONS: usize = 16;
    pub const NOTIF_ACTION_LABEL: usize = 128;
    /// Notifications in the history.
    pub const NOTIFICATIONS: usize = 1000;
    /// Audio nodes, devices, and profiles of one device.
    pub const AUDIO_NODES: usize = 512;
    pub const AUDIO_DEVICES: usize = 64;
    pub const AUDIO_PROFILES: usize = 64;
    /// Players.
    pub const PLAYERS: usize = 32;
    /// A pid and its ancestors: the pid, then up to 8 ancestors (01 §7.3.5, contract §1.5).
    pub const PIDS: usize = 9;
    /// A track's artists.
    pub const ARTISTS: usize = 16;
    /// Hours of the weather forecast.
    pub const WEATHER_HOURS: usize = 48;
    /// Clipboard entries; an entry's preview and search text; its file rows.
    pub const CLIP_ENTRIES: usize = 1000;
    pub const CLIP_PREVIEW: usize = 4096;
    pub const CLIP_FILES: usize = 5;
    /// Mime types of one clipboard offer or restored entry, and the entries of one restore (one
    /// memfd each, 01 §4.2).
    pub const MIME_TYPES: usize = 64;
    pub const CLIP_CONTENT_ENTRIES: usize = 4;
    /// Wallpapers in the folder.
    pub const WALLPAPERS: usize = 20_000;
    /// `SkarnHello.held_images`, `ImageRelease.ids` (and `ImageWanted.ids`), `WallpaperThumbs.ids`.
    pub const HELD_IMAGES: usize = 4096;
    pub const IMAGE_IDS: usize = 4096;
    pub const WALLPAPER_THUMBS: usize = 256;
    /// The most apps pinned to the bar.
    pub const PINNED: usize = 64;
    /// Services one helper names in its `Hello`.
    pub const SERVICES: usize = 32;
    /// Notification ids of one dismissal.
    pub const DISMISS_IDS: usize = NOTIFICATIONS;
    /// A polkit request's details (each key and value) and identities (01 §6.5).
    pub const POLKIT_DETAILS: usize = 16;
    pub const POLKIT_DETAIL: usize = 256;
    pub const POLKIT_IDENTITIES: usize = 64;
    /// Network devices (ethernet and Wi-Fi) and connectable rows (a Wi-Fi network or a wired
    /// profile) the Network domain publishes, and the prompts of either new domain (05 §2.2.2).
    pub const NET_DEVICES: usize = 16;
    pub const NET_ROWS: usize = 256;
    pub const PROMPTS: usize = 8;
    /// Bluetooth adapters and devices.
    pub const BT_ADAPTERS: usize = 8;
    pub const BT_DEVICES: usize = 256;
    /// The devices with a battery the Batteries domain lists.
    pub const BATTERIES: usize = 32;
    /// An SSID, in bytes (802.11).
    pub const SSID: usize = 32;
    /// The addresses and the DNS servers of one active connection.
    pub const NET_ADDRESSES: usize = 8;
    /// An error text a row shows (`NetFailure::Rejected`).
    pub const NET_ERROR: usize = 256;
    /// The largest side of a wallpaper decode (01 §5.6's `Wallpaper` usage).
    pub const WALLPAPER_SIDE: u32 = 8192;
}

/// A bound of 01 §5.7 broken: a protocol error (01 §4.5). `what` names the field, so the log line
/// says which bound without printing the content.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BoundError {
    /// A string or byte string longer than its bound.
    TooLong { what: &'static str, len: usize, max: usize },
    /// A list with more items than its bound.
    TooMany {
        what: &'static str,
        count: usize,
        max: usize,
    },
    /// A list with fewer items than it needs.
    TooFew {
        what: &'static str,
        count: usize,
        min: usize,
    },
    /// A number outside its range (a size of 0, a volume that is not finite, …).
    OutOfRange { what: &'static str },
    /// A value that is malformed in another way (a link index past the links, a NUL in a
    /// secret, …).
    Invalid { what: &'static str },
}

impl BoundError {
    /// The field whose bound was broken.
    pub fn what(&self) -> &'static str {
        match *self {
            BoundError::TooLong { what, .. }
            | BoundError::TooMany { what, .. }
            | BoundError::TooFew { what, .. }
            | BoundError::OutOfRange { what }
            | BoundError::Invalid { what } => what,
        }
    }
}

impl fmt::Display for BoundError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {
            BoundError::TooLong { what, len, max } => write!(f, "{what} is {len} bytes, more than {max}"),
            BoundError::TooMany { what, count, max } => write!(f, "{what} has {count} items, more than {max}"),
            BoundError::TooFew { what, count, min } => write!(f, "{what} has {count} items, fewer than {min}"),
            BoundError::OutOfRange { what } => write!(f, "{what} is out of range"),
            BoundError::Invalid { what } => write!(f, "{what} is malformed"),
        }
    }
}

impl std::error::Error for BoundError {}

/// A message, or a part of one, whose bounds (01 §5.7) can be checked. The receiver of every link
/// calls it on each decoded message before using it, and the helpers' publishers in their tests,
/// so what one end sends is what the other accepts.
pub trait Validate {
    fn validate(&self) -> Result<(), BoundError>;
}

impl<T: Validate> Validate for Option<T> {
    fn validate(&self) -> Result<(), BoundError> {
        self.as_ref().map_or(Ok(()), Validate::validate)
    }
}

impl<T: Validate, E: Validate> Validate for Result<T, E> {
    fn validate(&self) -> Result<(), BoundError> {
        match self {
            Ok(value) => value.validate(),
            Err(err) => err.validate(),
        }
    }
}

/// `s` is at most `max` bytes.
pub(crate) fn text(what: &'static str, s: &str, max: usize) -> Result<(), BoundError> {
    if s.len() > max {
        return Err(BoundError::TooLong {
            what,
            len: s.len(),
            max,
        });
    }
    Ok(())
}

/// A list has at most `max` items.
pub(crate) fn count(what: &'static str, count: usize, max: usize) -> Result<(), BoundError> {
    if count > max {
        return Err(BoundError::TooMany { what, count, max });
    }
    Ok(())
}

/// Every string of `items` is at most `len` bytes, and there are at most `max` of them.
#[cfg_attr(not(feature = "panel"), allow(dead_code))]
pub(crate) fn texts(what: &'static str, items: &[String], max: usize, len: usize) -> Result<(), BoundError> {
    count(what, items.len(), max)?;
    items.iter().try_for_each(|item| text(what, item, len))
}

/// At most `max` items, each valid.
#[cfg_attr(not(feature = "panel"), allow(dead_code))]
pub(crate) fn each<T: Validate>(what: &'static str, items: &[T], max: usize) -> Result<(), BoundError> {
    count(what, items.len(), max)?;
    items.iter().try_for_each(Validate::validate)
}

/// `value` is finite and within `range`.
#[cfg_attr(not(feature = "panel"), allow(dead_code))]
pub(crate) fn within(what: &'static str, value: f64, range: std::ops::RangeInclusive<f64>) -> Result<(), BoundError> {
    if !value.is_finite() || !range.contains(&value) {
        return Err(BoundError::OutOfRange { what });
    }
    Ok(())
}

impl Validate for ServiceState {
    fn validate(&self) -> Result<(), BoundError> {
        match self {
            ServiceState::Starting | ServiceState::Ready | ServiceState::Disabled => Ok(()),
            ServiceState::Taken { owner, .. } => text("service owner", owner.as_deref().unwrap_or(""), bounds::STRING),
            ServiceState::Unavailable { detail, .. } => text("service detail", detail, bounds::STRING),
        }
    }
}

impl Validate for IconRef {
    fn validate(&self) -> Result<(), BoundError> {
        match self {
            IconRef::None | IconRef::Image(_) => Ok(()),
            IconRef::Name(name) => text("icon name", name, bounds::STRING),
        }
    }
}

/// What an image is for (01 §5.6): it sets the largest size Skarn accepts for it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ImageUse {
    TrayIcon,
    NotifIcon,
    NotifImage,
    MenuIcon,
    Art,
    ArtBlurred,
    ClipThumb,
    FileThumb,
    WallThumb,
    Wallpaper,
    WallpaperBlurred,
}

impl ImageUse {
    /// The largest width or height, in pixels, and the most bytes (`stride * height`) an image of
    /// this use may have (01 §5.6's table).
    pub fn limit(self) -> (u32, u64) {
        const KIB: u64 = 1024;
        const MIB: u64 = 1024 * KIB;
        match self {
            ImageUse::TrayIcon | ImageUse::MenuIcon | ImageUse::NotifIcon => (256, 256 * KIB),
            ImageUse::NotifImage
            | ImageUse::Art
            | ImageUse::ArtBlurred
            | ImageUse::ClipThumb
            | ImageUse::FileThumb
            | ImageUse::WallThumb => (1024, 4 * MIB),
            ImageUse::Wallpaper | ImageUse::WallpaperBlurred => (bounds::WALLPAPER_SIDE, 256 * MIB),
        }
    }
}

/// An image the helper decoded, sent with exactly one sealed memfd holding premultiplied
/// ARGB8888 rows (bytes B, G, R, A), sRGB (01 §5.6, contract A8).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImageDef {
    pub id: ImageId,
    pub usage: ImageUse,
    pub width: u32,
    pub height: u32,
    /// Bytes per row: at least `width * 4`, a multiple of 4.
    pub stride: u32,
}

/// The geometry half of 01 §5.6's validation: what can be checked without the memfd. The size of
/// the memfd and its seals are checked by the image store when it maps it (KIT.3).
impl Validate for ImageDef {
    fn validate(&self) -> Result<(), BoundError> {
        let (side, bytes) = self.usage.limit();
        if !(1..=side).contains(&self.width) || !(1..=side).contains(&self.height) {
            return Err(BoundError::OutOfRange { what: "image size" });
        }
        let row = u64::from(self.width) * 4;
        if u64::from(self.stride) < row || !self.stride.is_multiple_of(4) {
            return Err(BoundError::Invalid { what: "image stride" });
        }
        if u64::from(self.stride) * u64::from(self.height) > bytes {
            return Err(BoundError::OutOfRange { what: "image bytes" });
        }
        Ok(())
    }
}

/// The sizes, in physical pixels, the helper decodes images at: from the largest output scale
/// (01 §5.6). Skarn sends them in its `Hello` and again whenever they change.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImageSizes {
    pub tray: u32,
    pub notif_icon: u32,
    pub notif_image: u32,
    pub menu_icon: u32,
    pub art: u32,
    pub clip_thumb: u32,
    pub wall_thumb: (u32, u32),
}

/// Each size fits the largest image of its use: asking for more than Skarn would accept is a bug.
impl Validate for ImageSizes {
    fn validate(&self) -> Result<(), BoundError> {
        let sizes = [
            (self.tray, ImageUse::TrayIcon),
            (self.notif_icon, ImageUse::NotifIcon),
            (self.notif_image, ImageUse::NotifImage),
            (self.menu_icon, ImageUse::MenuIcon),
            (self.art, ImageUse::Art),
            (self.clip_thumb, ImageUse::ClipThumb),
            (self.wall_thumb.0, ImageUse::WallThumb),
            (self.wall_thumb.1, ImageUse::WallThumb),
        ];
        for (size, usage) in sizes {
            if size > usage.limit().0 {
                return Err(BoundError::OutOfRange { what: "image sizes" });
            }
        }
        Ok(())
    }
}

/// Why a request failed (01 §5.3). Every request gets exactly one reply, this or an answer.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Failure {
    /// No reply before the request's deadline (made by Skarn, never sent).
    Timeout,
    /// The helper went away with the request pending (made by Skarn, never sent).
    HelperGone,
    /// The object or generation no longer exists.
    Gone,
    Busy,
    Unavailable(Service),
    /// polkit or logind refused.
    Denied,
    Invalid(String),
    Failed(String),
}

impl Validate for Failure {
    fn validate(&self) -> Result<(), BoundError> {
        match self {
            Failure::Invalid(detail) | Failure::Failed(detail) => text("failure detail", detail, bounds::STRING),
            _ => Ok(()),
        }
    }
}

/// A helper's answer to Skarn's `Hello` (01 §5.1), on both links.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HelperHello {
    pub build: BuildId,
    pub pid: u32,
    /// `CARGO_PKG_VERSION`, then ` (<git describe>)` when known.
    pub version: String,
    /// The services compiled in.
    pub services: Vec<Service>,
}

impl Validate for HelperHello {
    fn validate(&self) -> Result<(), BoundError> {
        text("helper version", &self.version, bounds::STRING)?;
        count("helper services", self.services.len(), bounds::SERVICES)
    }
}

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
        assert_eq!(&encode(&Domain::Bluetooth).unwrap()[..], &[13]);
        assert_eq!(&encode(&Service::Bluetooth).unwrap()[..], &[18]);
        assert_eq!(&encode(&Service::Batteries).unwrap()[..], &[19]);
        assert_eq!(&encode(&Domain::Batteries).unwrap()[..], &[14]);
        assert_eq!(&encode(&Unavailable::NotRunning).unwrap()[..], &[10]);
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
        assert_eq!(Domain::Bluetooth.set(), DomainSet::BLUETOOTH);
        assert_eq!(Domain::Batteries.set(), DomainSet::BATTERIES);
    }

    #[test]
    fn unknown_bits_do_not_decode() {
        let bytes = encode(&0x8000u16).unwrap();
        assert!(matches!(decode::<DomainSet>(&bytes), Err(WireError::Decode(_))));
        assert!(matches!(
            decode::<WatchSet>(&encode(&0x100u16).unwrap()),
            Err(WireError::Decode(_))
        ));
    }

    #[test]
    fn req_ids_wrap_past_zero() {
        assert_eq!(ReqId::FIRST.next(), ReqId(2));
        assert_eq!(ReqId(u32::MAX).next(), ReqId(1));
    }
}
