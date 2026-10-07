//! What BlueZ's objects mean (05 §2.4, §2.6.3): the pure part of the Bluetooth service. It takes the
//! shared [`ObjectCache`] and plain values and returns plain data, so the rules (the "named" test,
//! the device kind, the profiles, the error mapping, the names' sanitising) are tested without a
//! bus. Everything works on `Option`s: a property BlueZ does not send, or sends as another type,
//! is absent, never a panic (05 §4.3).

use skarn_panel_proto::common::bounds;
use skarn_panel_proto::panel::{BtFailure, BtKind, BtProfiles};

use crate::services::dbus_objects::{ObjectCache, get};

pub const ADAPTER: &str = "org.bluez.Adapter1";
pub const DEVICE: &str = "org.bluez.Device1";
pub const BATTERY: &str = "org.bluez.Battery1";

/// Most characters of a name that reach the popup (the raw bytes of an SSID are kept elsewhere;
/// 05 §4.2, "untrusted strings").
pub const NAME_CHARS: usize = 64;

/// What the helper keeps of an `Adapter1`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AdapterInfo {
    pub path: String,
    /// `hci0`.
    pub hci: String,
    pub name: String,
    pub address: String,
    pub powered: bool,
    pub discovering: bool,
    pub pairable: bool,
    pub discoverable: bool,
}

/// What the helper keeps of a `Device1` and its `Battery1`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeviceInfo {
    pub path: String,
    /// The `Adapter1` it belongs to.
    pub adapter: String,
    pub address: String,
    /// BlueZ's `Alias`, which falls back to `Name`, then to the dashed address; sanitised.
    pub name: String,
    pub named: bool,
    pub kind: BtKind,
    pub paired: bool,
    pub trusted: bool,
    pub blocked: bool,
    pub connected: bool,
    pub rssi: Option<i16>,
    pub battery: Option<u8>,
    pub profiles: BtProfiles,
}

/// Every adapter in the cache, in path order.
pub fn adapters(cache: &ObjectCache) -> Vec<AdapterInfo> {
    cache
        .with_interface(ADAPTER)
        .map(|(path, properties)| AdapterInfo {
            path: path.to_owned(),
            hci: path.rsplit('/').next().unwrap_or(path).to_owned(),
            name: sanitize(
                &get::<String>(properties, "Alias")
                    .or_else(|| get(properties, "Name"))
                    .unwrap_or_default(),
                NAME_CHARS,
            ),
            address: get(properties, "Address").unwrap_or_default(),
            powered: get(properties, "Powered").unwrap_or(false),
            discovering: get(properties, "Discovering").unwrap_or(false),
            pairable: get(properties, "Pairable").unwrap_or(false),
            discoverable: get(properties, "Discoverable").unwrap_or(false),
        })
        .collect()
}

/// Every device of a known adapter, in path order. A device whose `Adapter` is unknown, or that has
/// no address, is skipped (BlueZ announces the adapter first; the next signal brings the rest).
pub fn devices(cache: &ObjectCache) -> Vec<DeviceInfo> {
    cache
        .with_interface(DEVICE)
        .filter_map(|(path, properties)| {
            let adapter: zbus::zvariant::OwnedObjectPath = get(properties, "Adapter")?;
            cache.interface(adapter.as_str(), ADAPTER)?;
            let address: String = get(properties, "Address")?;
            let name: Option<String> = get(properties, "Name");
            let alias: Option<String> = get(properties, "Alias");
            let uuids: Vec<String> = get(properties, "UUIDs").unwrap_or_default();
            Some(DeviceInfo {
                path: path.to_owned(),
                adapter: adapter.to_string(),
                named: is_named(name.as_deref(), alias.as_deref(), &address),
                name: sanitize(&display_name(name.as_deref(), alias.as_deref(), &address), NAME_CHARS),
                kind: kind_of(
                    get(properties, "Class"),
                    get(properties, "Appearance"),
                    get::<String>(properties, "Icon").as_deref(),
                ),
                paired: get(properties, "Paired").unwrap_or(false),
                trusted: get(properties, "Trusted").unwrap_or(false),
                blocked: get(properties, "Blocked").unwrap_or(false),
                connected: get(properties, "Connected").unwrap_or(false),
                rssi: get(properties, "RSSI"),
                battery: battery_of(cache, path),
                profiles: profiles_of(&uuids),
                address,
            })
        })
        .collect()
}

/// The battery percentage BlueZ reports for the device at `path`: a `Battery1` on the device's own
/// object (where bluetoothd puts it), or on an object beneath it or naming it in `Device`.
fn battery_of(cache: &ObjectCache, path: &str) -> Option<u8> {
    let percentage = |properties: &crate::services::dbus_objects::Properties| get::<u8>(properties, "Percentage");
    if let Some(properties) = cache.interface(path, BATTERY) {
        return percentage(properties).filter(|percent| *percent <= 100);
    }
    let below = format!("{path}/");
    cache
        .with_interface(BATTERY)
        .find(|(other, properties)| {
            other.starts_with(&below)
                || get::<zbus::zvariant::OwnedObjectPath>(properties, "Device")
                    .is_some_and(|device| device.as_str() == path)
        })
        .and_then(|(_, properties)| percentage(properties))
        .filter(|percent| *percent <= 100)
}

/// The name the popup shows: `Alias` (never empty), else `Name`, else the dashed address.
fn display_name(name: Option<&str>, alias: Option<&str>, address: &str) -> String {
    [alias, name]
        .into_iter()
        .flatten()
        .find(|candidate| !candidate.trim().is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| dashed(address))
}

/// The address with its colons turned into dashes: BlueZ's `Alias` for a device with no name.
pub fn dashed(address: &str) -> String {
    address.replace(':', "-")
}

/// Whether `text` is just the device's address, with colons or dashes, in any case.
fn is_address(text: &str, address: &str) -> bool {
    let text = text.trim();
    text.eq_ignore_ascii_case(address) || text.eq_ignore_ascii_case(&dashed(address))
}

/// The "named" rule (05 §2.6.3): a device is named when BlueZ knows a name for it, or when its
/// alias is something else than the address (the user renamed it). A name that is only the address
/// (some devices announce it) does not count.
pub fn is_named(name: Option<&str>, alias: Option<&str>, address: &str) -> bool {
    let real = |text: &str| !text.trim().is_empty() && !is_address(text, address);
    name.is_some_and(real) || alias.is_some_and(real)
}

/// `text` fit for the popup: control characters (C0, DEL, C1) and the bidirectional overrides and
/// isolates become U+FFFD, and at most `max` characters stay (05 §4.2).
pub fn sanitize(text: &str, max: usize) -> String {
    text.chars()
        .take(max)
        .map(|c| {
            if c.is_control()
                || matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}' | '\u{200e}' | '\u{200f}')
            {
                '\u{fffd}'
            } else {
                c
            }
        })
        .collect()
}

/// A device's kind: from its class of device (the major class, and for some the minor), else from
/// the GAP appearance's category, else from BlueZ's own `Icon` name (05 §2.4, [N§A.6]).
pub fn kind_of(class: Option<u32>, appearance: Option<u16>, icon: Option<&str>) -> BtKind {
    class
        .filter(|class| *class != 0)
        .and_then(kind_of_class)
        .or_else(|| {
            appearance
                .filter(|appearance| *appearance != 0)
                .and_then(kind_of_appearance)
        })
        .or_else(|| icon.and_then(kind_of_icon))
        .unwrap_or(BtKind::Unknown)
}

fn kind_of_class(class: u32) -> Option<BtKind> {
    let major = (class >> 8) & 0x1f;
    let minor = (class >> 2) & 0x3f;
    Some(match major {
        1 => BtKind::Computer,
        2 if minor == 4 => BtKind::Modem,
        2 => BtKind::Phone,
        3 => BtKind::Network,
        4 => match minor {
            1 | 2 => BtKind::Headset,
            6 => BtKind::Headphones,
            _ => BtKind::AudioVideo,
        },
        5 => match (class >> 6) & 0x3 {
            1 | 3 => BtKind::Keyboard,
            2 if minor & 0xf == 5 => BtKind::Tablet,
            2 => BtKind::Mouse,
            _ if matches!(minor & 0xf, 1 | 2) => BtKind::Joypad,
            _ => BtKind::Peripheral,
        },
        6 if class & 0x80 != 0 => BtKind::Printer,
        6 if class & 0x20 != 0 => BtKind::Camera,
        6 => BtKind::Imaging,
        7 => BtKind::Wearable,
        8 => BtKind::Toy,
        9 => BtKind::Health,
        _ => return None,
    })
}

fn kind_of_appearance(appearance: u16) -> Option<BtKind> {
    let category = appearance >> 6;
    let sub = appearance & 0x3f;
    Some(match category {
        1 => BtKind::Phone,
        2 => BtKind::Computer,
        3 | 7 | 17 | 18 => BtKind::Wearable,
        10 => BtKind::AudioVideo,
        12 | 13 | 14 | 16 | 49 | 50 | 51 => BtKind::Health,
        15 => match sub {
            1 => BtKind::Keyboard,
            2 => BtKind::Mouse,
            3 | 4 => BtKind::Joypad,
            5 => BtKind::Tablet,
            _ => BtKind::Peripheral,
        },
        _ => return None,
    })
}

fn kind_of_icon(icon: &str) -> Option<BtKind> {
    Some(match icon {
        "input-keyboard" => BtKind::Keyboard,
        "input-mouse" => BtKind::Mouse,
        "input-gaming" => BtKind::Joypad,
        "input-tablet" => BtKind::Tablet,
        "audio-headset" => BtKind::Headset,
        "audio-headphones" => BtKind::Headphones,
        "audio-card" => BtKind::AudioVideo,
        "phone" => BtKind::Phone,
        "computer" => BtKind::Computer,
        "modem" => BtKind::Modem,
        "camera-photo" | "camera-video" => BtKind::Camera,
        "printer" => BtKind::Printer,
        "scanner" => BtKind::Imaging,
        "network-wireless" => BtKind::Network,
        _ => return None,
    })
}

/// What a device offers, from its UUID list (the 16-bit service classes, in the Bluetooth base
/// UUID `0000xxxx-0000-1000-8000-00805f9b34fb`, any case).
pub fn profiles_of(uuids: &[String]) -> BtProfiles {
    const BASE: &str = "-0000-1000-8000-00805f9b34fb";
    let mut profiles = BtProfiles::empty();
    for uuid in uuids {
        let uuid = uuid.to_ascii_lowercase();
        let Some(short) = uuid
            .strip_prefix("0000")
            .and_then(|rest| rest.strip_suffix(BASE))
            .filter(|short| short.len() == 4)
        else {
            continue;
        };
        profiles |= match short {
            // A2DP source and sink, headset and hands-free (and their gateways).
            "110a" | "110b" | "1108" | "1112" | "111e" | "111f" => BtProfiles::AUDIO,
            // HID and HID over GATT.
            "1124" | "1812" => BtProfiles::HID,
            // PANU, NAP, GN.
            "1115" | "1116" | "1117" => BtProfiles::NETWORK,
            // OBEX file transfer, object push.
            "1106" => BtProfiles::FILE_TRANSFER,
            "1105" => BtProfiles::SEND_FILE,
            _ => BtProfiles::empty(),
        };
    }
    profiles
}

/// The failure an error from BlueZ means for the attempt, `None` when it is not one:
/// `AlreadyConnected` is what the user wanted (KDE's rule, B5).
pub fn failure_of(error: &zbus::Error) -> Option<BtFailure> {
    if is_already_connected(error) {
        return None;
    }
    let (name, message) = match error {
        zbus::Error::MethodError(name, description, _) => (name.to_string(), description.clone().unwrap_or_default()),
        zbus::Error::FDO(error) => (fdo_name(error), error.to_string()),
        other => return Some(BtFailure::Other(sanitize(&other.to_string(), bounds::NET_ERROR))),
    };
    Some(failure_named(&name, &message))
}

fn fdo_name(error: &zbus::fdo::Error) -> String {
    use zbus::DBusError;
    error.name().to_string()
}

/// The failure for the D-Bus error `name` with `message` (the text bluetoothd gave).
pub fn failure_named(name: &str, message: &str) -> BtFailure {
    let short = name.strip_prefix("org.bluez.Error.").unwrap_or(name);
    match short {
        "NotReady" => BtFailure::NotReady,
        "InProgress" => BtFailure::InProgress,
        "AuthenticationFailed" => BtFailure::AuthFailed,
        "AuthenticationRejected" => BtFailure::AuthRejected,
        "AuthenticationTimeout" => BtFailure::AuthTimeout,
        "AuthenticationCanceled" | "Canceled" => BtFailure::AuthCanceled,
        "ConnectionAttemptFailed" => BtFailure::ConnectionFailed,
        "NotAvailable" => BtFailure::ProfileUnavailable,
        "Failed" if message.to_ascii_lowercase().contains("host is down") => BtFailure::HostDown,
        "Failed" if message.to_ascii_lowercase().contains("profile-unavailable") => BtFailure::ProfileUnavailable,
        "Failed" => BtFailure::ConnectionFailed,
        other => BtFailure::Other(sanitize(&format!("{other}: {message}"), bounds::NET_ERROR)),
    }
}

/// Whether an error says the attempt already has the effect that was asked for.
pub fn is_already_connected(error: &zbus::Error) -> bool {
    matches!(error, zbus::Error::MethodError(name, ..) if name.as_str() == "org.bluez.Error.AlreadyConnected")
}

#[cfg(test)]
mod tests {
    use zbus::zvariant::{ObjectPath, OwnedObjectPath, OwnedValue, Value};

    use super::*;
    use crate::services::dbus_objects::{Change, Interfaces, Properties};

    fn value<'a>(value: impl Into<Value<'a>>) -> OwnedValue {
        value.into().try_to_owned().unwrap()
    }

    fn path(path: &str) -> OwnedObjectPath {
        ObjectPath::try_from(path.to_owned()).unwrap().into()
    }

    const ADDRESS: &str = "AA:BB:CC:DD:EE:FF";

    #[test]
    fn the_named_rule_of_the_design() {
        // A name BlueZ knows.
        assert!(is_named(Some("Foo"), Some("Foo"), ADDRESS));
        // No name, the alias is the dashed address: not named.
        assert!(!is_named(None, Some("AA-BB-CC-DD-EE-FF"), ADDRESS));
        // No name, but the user renamed it.
        assert!(is_named(None, Some("Kitchen"), ADDRESS));
        // An empty name and a dashed alias: not named.
        assert!(!is_named(Some(""), Some("AA-BB-CC-DD-EE-FF"), ADDRESS));
        // The address in the other case, and with colons.
        assert!(!is_named(None, Some("aa-bb-cc-dd-ee-ff"), ADDRESS));
        assert!(!is_named(
            Some("aa:bb:cc:dd:ee:ff"),
            Some("AA-BB-CC-DD-EE-FF"),
            "aa:bb:cc:dd:ee:ff"
        ));
        assert!(!is_named(Some("AA:BB:CC:DD:EE:FF"), None, ADDRESS));
        // Neither: not named.
        assert!(!is_named(None, None, ADDRESS));
        // Blank space is not a name.
        assert!(!is_named(Some("  "), Some("AA-BB-CC-DD-EE-FF"), ADDRESS));
        // The user renamed a device whose own name is the address.
        assert!(is_named(Some("AA-BB-CC-DD-EE-FF"), Some("Mouse"), ADDRESS));
    }

    #[test]
    fn the_display_name_falls_back_to_the_name_and_the_address() {
        assert_eq!(display_name(Some("Foo"), Some("Bar"), ADDRESS), "Bar");
        assert_eq!(display_name(Some("Foo"), None, ADDRESS), "Foo");
        assert_eq!(display_name(Some("Foo"), Some(""), ADDRESS), "Foo");
        assert_eq!(display_name(None, None, ADDRESS), "AA-BB-CC-DD-EE-FF");
    }

    #[test]
    fn names_are_sanitised_and_cut() {
        assert_eq!(
            sanitize("a\u{0}b\u{7}c\u{1b}d\u{7f}e\u{85}f", 64),
            "a\u{fffd}b\u{fffd}c\u{fffd}d\u{fffd}e\u{fffd}f"
        );
        assert_eq!(
            sanitize("x\u{202e}y\u{2066}z\u{2069}", 64),
            "x\u{fffd}y\u{fffd}z\u{fffd}"
        );
        assert_eq!(sanitize(&"é".repeat(100), 64).chars().count(), 64);
        assert_eq!(sanitize("Pixel 8", 64), "Pixel 8");
        // A tab or a new line is a control character too: a name is one line.
        assert_eq!(sanitize("a\nb", 64), "a\u{fffd}b");
    }

    #[test]
    fn the_class_of_device_names_the_kind() {
        let class = |major: u32, minor: u32| (major << 8) | (minor << 2);
        let kind = |class| kind_of(Some(class), None, None);
        assert_eq!(kind(class(1, 3)), BtKind::Computer);
        assert_eq!(kind(class(2, 3)), BtKind::Phone);
        assert_eq!(kind(class(2, 4)), BtKind::Modem);
        assert_eq!(kind(class(3, 0)), BtKind::Network);
        assert_eq!(kind(class(4, 1)), BtKind::Headset);
        assert_eq!(kind(class(4, 2)), BtKind::Headset);
        assert_eq!(kind(class(4, 6)), BtKind::Headphones);
        assert_eq!(kind(class(4, 5)), BtKind::AudioVideo);
        // Peripherals: bits 6 and 7 of the class say keyboard or pointing device.
        assert_eq!(kind((5 << 8) | 0x40), BtKind::Keyboard);
        assert_eq!(kind((5 << 8) | 0xc0), BtKind::Keyboard, "a combo is a keyboard");
        assert_eq!(kind((5 << 8) | 0x80), BtKind::Mouse);
        assert_eq!(kind((5 << 8) | 0x80 | (5 << 2)), BtKind::Tablet);
        assert_eq!(kind((5 << 8) | (2 << 2)), BtKind::Joypad);
        assert_eq!(kind((5 << 8) | (1 << 2)), BtKind::Joypad);
        assert_eq!(kind(5 << 8), BtKind::Peripheral);
        assert_eq!(kind((6 << 8) | 0x80), BtKind::Printer);
        assert_eq!(kind((6 << 8) | 0x20), BtKind::Camera);
        assert_eq!(kind(6 << 8), BtKind::Imaging);
        assert_eq!(kind(7 << 8), BtKind::Wearable);
        assert_eq!(kind(8 << 8), BtKind::Toy);
        assert_eq!(kind(9 << 8), BtKind::Health);
        assert_eq!(kind(31 << 8), BtKind::Unknown, "an unlisted major class");
    }

    #[test]
    fn appearance_and_icon_fill_in_when_the_class_is_absent() {
        // Class 0 is "no class": the appearance's category decides.
        assert_eq!(kind_of(Some(0), Some(0x03c1), None), BtKind::Keyboard);
        assert_eq!(kind_of(None, Some(0x03c2), None), BtKind::Mouse);
        assert_eq!(kind_of(None, Some(0x03c4), None), BtKind::Joypad);
        assert_eq!(kind_of(None, Some(0x03c5), None), BtKind::Tablet);
        assert_eq!(kind_of(None, Some(0x03c0), None), BtKind::Peripheral);
        assert_eq!(kind_of(None, Some(0x0040), None), BtKind::Phone);
        assert_eq!(kind_of(None, Some(0x0080), None), BtKind::Computer);
        assert_eq!(kind_of(None, Some(0x00c0), None), BtKind::Wearable);
        assert_eq!(kind_of(None, Some(0x0280), None), BtKind::AudioVideo);
        assert_eq!(kind_of(None, Some(0x0340), None), BtKind::Health);
        // Then BlueZ's own icon.
        assert_eq!(kind_of(None, None, Some("audio-headphones")), BtKind::Headphones);
        assert_eq!(kind_of(None, None, Some("input-gaming")), BtKind::Joypad);
        assert_eq!(kind_of(None, None, Some("nonsense")), BtKind::Unknown);
        assert_eq!(kind_of(None, None, None), BtKind::Unknown);
        // The class wins over the icon (a headset BlueZ calls an audio card).
        assert_eq!(
            kind_of(Some((4 << 8) | (1 << 2)), None, Some("audio-card")),
            BtKind::Headset
        );
    }

    #[test]
    fn uuids_become_profiles() {
        let uuid = |short: &str| format!("0000{short}-0000-1000-8000-00805f9b34fb");
        let profiles = |shorts: &[&str]| profiles_of(&shorts.iter().map(|short| uuid(short)).collect::<Vec<_>>());
        assert_eq!(profiles(&["110b"]), BtProfiles::AUDIO);
        assert_eq!(profiles(&["1124", "110A"]), BtProfiles::HID | BtProfiles::AUDIO);
        assert_eq!(profiles(&["1116"]), BtProfiles::NETWORK);
        assert_eq!(
            profiles(&["1106", "1105"]),
            BtProfiles::FILE_TRANSFER | BtProfiles::SEND_FILE
        );
        assert_eq!(profiles(&["1200"]), BtProfiles::empty());
        // Not in the Bluetooth base UUID: nothing.
        assert_eq!(
            profiles_of(&["0000110b-1234-1000-8000-00805f9b34fb".to_owned(), "garbage".to_owned()]),
            BtProfiles::empty()
        );
    }

    #[test]
    fn bluez_errors_become_failures() {
        assert_eq!(
            failure_named("org.bluez.Error.Failed", "Host is down"),
            BtFailure::HostDown
        );
        assert_eq!(
            failure_named("org.bluez.Error.Failed", "br-connection-profile-unavailable"),
            BtFailure::ProfileUnavailable
        );
        assert_eq!(
            failure_named("org.bluez.Error.Failed", "whatever"),
            BtFailure::ConnectionFailed
        );
        assert_eq!(failure_named("org.bluez.Error.NotReady", ""), BtFailure::NotReady);
        assert_eq!(failure_named("org.bluez.Error.InProgress", ""), BtFailure::InProgress);
        assert_eq!(
            failure_named("org.bluez.Error.AuthenticationFailed", ""),
            BtFailure::AuthFailed
        );
        assert_eq!(
            failure_named("org.bluez.Error.AuthenticationRejected", ""),
            BtFailure::AuthRejected
        );
        assert_eq!(
            failure_named("org.bluez.Error.AuthenticationTimeout", ""),
            BtFailure::AuthTimeout
        );
        assert_eq!(
            failure_named("org.bluez.Error.AuthenticationCanceled", ""),
            BtFailure::AuthCanceled
        );
        assert_eq!(
            failure_named("org.bluez.Error.ConnectionAttemptFailed", ""),
            BtFailure::ConnectionFailed
        );
        assert_eq!(
            failure_named("org.bluez.Error.NotAvailable", ""),
            BtFailure::ProfileUnavailable
        );
        let BtFailure::Other(text) = failure_named("org.bluez.Error.Odd", "x\u{7}y") else {
            panic!("an unknown error is Other");
        };
        assert_eq!(text, "Odd: x\u{fffd}y");
    }

    #[test]
    fn already_connected_is_not_a_failure_to_report() {
        let error = zbus::Error::MethodError(
            zbus::names::OwnedErrorName::try_from("org.bluez.Error.AlreadyConnected").unwrap(),
            Some("Already Connected".into()),
            zbus::message::Message::method_call("/", "M")
                .unwrap()
                .build(&())
                .unwrap(),
        );
        assert!(is_already_connected(&error));
        assert_eq!(failure_of(&error), None);
    }

    fn cache() -> ObjectCache {
        let mut cache = ObjectCache::new();
        let mut adapter = Properties::new();
        adapter.insert("Address".into(), value("00:1A:7D:DA:71:13"));
        adapter.insert("Alias".into(), value("skarn"));
        adapter.insert("Powered".into(), value(true));
        adapter.insert("Discovering".into(), value(false));
        adapter.insert("Pairable".into(), value(true));
        let mut device = Properties::new();
        device.insert("Address".into(), value(ADDRESS));
        device.insert("Alias".into(), value("AA-BB-CC-DD-EE-FF"));
        device.insert("Adapter".into(), value(path("/org/bluez/hci0")));
        device.insert("RSSI".into(), value(-63i16));
        device.insert("Class".into(), value((4u32 << 8) | (6 << 2)));
        device.insert("Paired".into(), value(true));
        let orphan = {
            let mut orphan = device.clone();
            orphan.insert("Adapter".into(), value(path("/org/bluez/hci9")));
            orphan
        };
        let mut battery = Properties::new();
        battery.insert("Percentage".into(), value(80u8));
        let one = |name: &str, properties: Properties| -> Interfaces { [(name.to_owned(), properties)].into() };
        cache.apply(Change::Added {
            path: path("/org/bluez/hci0"),
            interfaces: one(ADAPTER, adapter),
        });
        cache.apply(Change::Added {
            path: path("/org/bluez/hci0/dev_AA"),
            interfaces: one(DEVICE, device),
        });
        cache.apply(Change::Added {
            path: path("/org/bluez/hci0/dev_AA"),
            interfaces: one(BATTERY, battery),
        });
        cache.apply(Change::Added {
            path: path("/org/bluez/hci9/dev_BB"),
            interfaces: one(DEVICE, orphan),
        });
        cache
    }

    #[test]
    fn the_cache_becomes_adapters_and_devices() {
        let cache = cache();
        let adapters = adapters(&cache);
        assert_eq!(adapters.len(), 1);
        assert_eq!(
            (adapters[0].hci.as_str(), adapters[0].name.as_str(), adapters[0].powered),
            ("hci0", "skarn", true)
        );
        let devices = devices(&cache);
        assert_eq!(devices.len(), 1, "a device of an unknown adapter is skipped");
        let device = &devices[0];
        assert_eq!(device.name, "AA-BB-CC-DD-EE-FF");
        assert!(!device.named);
        assert_eq!(
            (device.kind, device.rssi, device.battery),
            (BtKind::Headphones, Some(-63), Some(80))
        );
        assert!(device.paired && !device.connected && !device.blocked && !device.trusted);
    }

    #[test]
    fn a_missing_or_mistyped_property_is_absent_not_a_panic() {
        let mut cache = cache();
        let mut changed = Properties::new();
        changed.insert("RSSI".into(), value("loud"));
        changed.insert("Paired".into(), value(3u32));
        cache.apply(Change::Properties {
            path: path("/org/bluez/hci0/dev_AA"),
            interface: DEVICE.into(),
            changed,
            invalidated: vec!["Class".into()],
        });
        let device = &devices(&cache)[0];
        assert_eq!(
            (device.rssi, device.paired, device.kind),
            (None, false, BtKind::Unknown)
        );
    }

    #[test]
    fn a_battery_beneath_the_device_counts_and_one_above_100_does_not() {
        let mut cache = cache();
        let mut properties = Properties::new();
        properties.insert("Percentage".into(), value(101u8));
        cache.apply(Change::Properties {
            path: path("/org/bluez/hci0/dev_AA"),
            interface: BATTERY.into(),
            changed: properties,
            invalidated: vec![],
        });
        assert_eq!(devices(&cache)[0].battery, None);
    }
}
