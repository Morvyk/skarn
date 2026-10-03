//! The network service's pure part (05 §2.3): NetworkManager's objects in, the replicated
//! objects out. Nothing here touches a bus, a clock or a file: it reads an
//! [`ObjectCache`](super::super::dbus_objects::ObjectCache) and the parsed profiles, and the tests
//! feed it literals.
//!
//! * [`classify`] turns an access point's flags into a [`WifiSecurity`];
//! * [`build`] groups access points by SSID (the strongest, or the active one, is the reference
//!   access point), joins them with the saved profiles and the active connections, and makes one
//!   [`NetRow`] per connectable thing and one [`NetDevice`] per device;
//! * [`damp`] is the hysteresis of a strength that jitters;
//! * [`failure_for_reason`] and [`sanitize`] map NetworkManager's words and strangers' SSIDs to
//!   what the panel may show.

use std::collections::{BTreeMap, HashMap, HashSet};

use skarn_panel_proto::panel::{
    ActiveInfo, AgentState, Airplane, ConnState, Connectivity, DeviceKind, DeviceState, KnownProfile, NetDevice,
    NetDeviceId, NetFailure, NetRow, NetRowId, NetStatus, PrimaryLink, RowKind, WifiRadio, WifiSecurity,
};
use zbus::zvariant::{OwnedObjectPath, OwnedValue};

use super::super::dbus_objects::{ObjectCache, Properties, get};

pub const MANAGER: &str = "org.freedesktop.NetworkManager";
pub const DEVICE: &str = "org.freedesktop.NetworkManager.Device";
pub const WIRED: &str = "org.freedesktop.NetworkManager.Device.Wired";
pub const WIRELESS: &str = "org.freedesktop.NetworkManager.Device.Wireless";
pub const ACCESS_POINT: &str = "org.freedesktop.NetworkManager.AccessPoint";
pub const ACTIVE: &str = "org.freedesktop.NetworkManager.Connection.Active";
pub const IP4: &str = "org.freedesktop.NetworkManager.IP4Config";
pub const IP6: &str = "org.freedesktop.NetworkManager.IP6Config";
pub const PROFILE: &str = "org.freedesktop.NetworkManager.Settings.Connection";
pub const MANAGER_PATH: &str = "/org/freedesktop/NetworkManager";

/// `NM_802_11_AP_FLAGS_PRIVACY`.
const AP_PRIVACY: u32 = 0x1;
/// `NM_802_11_AP_SEC_KEY_MGMT_*` and the ciphers.
const SEC_PSK: u32 = 0x100;
const SEC_8021X: u32 = 0x200;
const SEC_SAE: u32 = 0x400;
const SEC_OWE: u32 = 0x800;
const SEC_OWE_TM: u32 = 0x1000;
const SEC_EAP_SUITE_B_192: u32 = 0x2000;
/// `NM_WIFI_DEVICE_CAP_RSN`.
pub const CAP_RSN: u32 = 0x20;

/// Access points not seen for this long are NetworkManager's stale leftovers (05 §2.3).
pub const STALE_AP_S: i64 = 180;

/// Names are shown at most this long (05 §4.2, untrusted strings).
pub const NAME_CHARS: usize = 64;

/// The most addresses and servers a row carries (`bounds::NET_ADDRESSES`).
const MAX_ADDRESSES: usize = 8;

// ---------------------------------------------------------------------------------------------
// Words
// ---------------------------------------------------------------------------------------------

/// A name a stranger chose, made safe to draw: C0 and C1 controls and the bidirectional overrides
/// and isolates become U+FFFD, invalid UTF-8 becomes U+FFFD, and the result is cut at
/// [`NAME_CHARS`] characters.
pub fn sanitize(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes)
        .chars()
        .map(|c| {
            let bidi = matches!(c, '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}');
            if c.is_control() || bidi { '\u{FFFD}' } else { c }
        })
        .take(NAME_CHARS)
        .collect()
}

/// What a device's `Failed` state reason says (05 §2.3): `supplied` is whether a password of the
/// user's went into this attempt, which is what makes a refused secret a *wrong* one.
pub fn failure_for_reason(reason: u32, supplied: bool) -> NetFailure {
    match reason {
        7 if supplied => NetFailure::WrongPassword,
        7 => NetFailure::NoSecrets,
        8..=10 if supplied => NetFailure::WrongPassword,
        11 if supplied => NetFailure::WrongPassword,
        11 => NetFailure::Timeout,
        53 => NetFailure::SsidNotFound,
        15..=17 => NetFailure::Dhcp,
        4..=6 => NetFailure::Config,
        40 => NetFailure::CableUnplugged,
        other => NetFailure::Other(other),
    }
}

/// The failure a D-Bus error name stands for, when it is a refusal.
pub fn is_denial(error_name: &str) -> bool {
    error_name.ends_with("PermissionDenied")
        || error_name.ends_with("AccessDenied")
        || error_name.ends_with("InteractiveAuthorizationRequired")
}

// ---------------------------------------------------------------------------------------------
// Security
// ---------------------------------------------------------------------------------------------

/// The best security an access point offers, as far as v1 can show it (05 §1.3 N7): SAE, then
/// WPA2-PSK, WPA-PSK, WEP, OWE, none; the enterprise kinds are listed, not driven. `has_rsn` is
/// the device's `WirelessCapabilities` RSN bit: a WPA2/WPA3 transition access point advertises
/// both PSK and SAE, and SAE wins only when the card can do RSN.
pub fn classify(has_rsn: bool, flags: u32, wpa: u32, rsn: u32) -> WifiSecurity {
    if rsn & SEC_8021X != 0 {
        return if rsn & SEC_EAP_SUITE_B_192 != 0 {
            WifiSecurity::Wpa3Eap
        } else {
            WifiSecurity::Wpa2Eap
        };
    }
    if rsn & SEC_SAE != 0 {
        return if rsn & SEC_PSK != 0 && !has_rsn {
            WifiSecurity::Wpa2Psk
        } else {
            WifiSecurity::Sae
        };
    }
    if rsn & SEC_PSK != 0 {
        return WifiSecurity::Wpa2Psk;
    }
    if rsn & SEC_OWE != 0 {
        return WifiSecurity::Owe;
    }
    if wpa & SEC_8021X != 0 {
        return WifiSecurity::WpaEap;
    }
    if wpa & SEC_PSK != 0 {
        return WifiSecurity::WpaPsk;
    }
    if wpa != 0 || rsn & !SEC_OWE_TM != 0 {
        // Something is advertised, and nothing we know: do not offer it.
        return WifiSecurity::Unsupported;
    }
    if flags & AP_PRIVACY != 0 {
        WifiSecurity::Wep
    } else {
        WifiSecurity::None
    }
}

/// The security a saved profile says, for a network that is out of range.
fn security_of_profile(profile: &Profile) -> WifiSecurity {
    match profile.key_mgmt.as_deref() {
        None => WifiSecurity::None,
        Some("wpa-psk") => WifiSecurity::Wpa2Psk,
        Some("sae") => WifiSecurity::Sae,
        Some("none") => WifiSecurity::Wep,
        Some("owe") => WifiSecurity::Owe,
        Some("wpa-eap") => WifiSecurity::Wpa2Eap,
        Some("wpa-eap-suite-b-192") => WifiSecurity::Wpa3Eap,
        Some(_) => WifiSecurity::Unsupported,
    }
}

/// The icon bucket of a strength: 0, <20, <40, <60, <80, else full.
pub fn bucket(strength: u8) -> u8 {
    match strength {
        0 => 0,
        1..=19 => 1,
        20..=39 => 2,
        40..=59 => 3,
        60..=79 => 4,
        _ => 5,
    }
}

/// Keeps the published strength while the new one is a jitter: a row is published again only when
/// the strength moved by 4 or more, the icon bucket changed, or the row is activated (05 §2.2.1).
pub fn damp(published: &NetRow, new: &mut NetRow) {
    let steady = published.signal.abs_diff(new.signal) < 4
        && bucket(published.signal) == bucket(new.signal)
        && new.conn != ConnState::Activated
        && published.in_range == new.in_range;
    if steady {
        new.signal = published.signal;
    }
}

/// The channel of a frequency in MHz.
pub fn channel(frequency: u32) -> Option<u32> {
    match frequency {
        2484 => Some(14),
        2412..=2472 => Some((frequency - 2407) / 5),
        5160..=5885 => Some((frequency - 5000) / 5),
        5955..=7115 => Some((frequency - 5950) / 5),
        _ => None,
    }
}

// ---------------------------------------------------------------------------------------------
// Profiles
// ---------------------------------------------------------------------------------------------

/// What a saved profile is, for the panel's purposes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProfileKind {
    Wifi,
    Wired,
}

/// A saved profile as `GetSettings` told it (never with secrets).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Profile {
    pub path: String,
    pub uuid: String,
    pub id: String,
    pub kind: ProfileKind,
    pub ssid: Vec<u8>,
    /// `802-11-wireless.bssid`, lower case.
    pub bssid: Option<String>,
    pub hidden: bool,
    pub autoconnect: bool,
    pub timestamp: Option<u64>,
    pub key_mgmt: Option<String>,
    pub psk_flags: u32,
    /// `connection.interface-name`.
    pub iface: Option<String>,
}

/// A settings dictionary as `GetSettings` returns it.
pub type Dict = HashMap<String, HashMap<String, OwnedValue>>;

fn field<T: TryFrom<OwnedValue>>(dict: &Dict, setting: &str, key: &str) -> Option<T> {
    dict.get(setting)?.get(key)?.try_clone().ok()?.try_into().ok()
}

impl Profile {
    /// The profile `dict` describes; `None` for a kind v1 does not list (VPN, bridges, ...) or a
    /// profile with no id or no uuid.
    pub fn parse(path: &str, dict: &Dict) -> Option<Profile> {
        let kind = match field::<String>(dict, "connection", "type")?.as_str() {
            "802-11-wireless" => ProfileKind::Wifi,
            "802-3-ethernet" => ProfileKind::Wired,
            _ => return None,
        };
        let uuid: String = field(dict, "connection", "uuid")?;
        let id: String = field(dict, "connection", "id")?;
        if uuid.is_empty() || id.is_empty() {
            return None;
        }
        Some(Profile {
            path: path.to_owned(),
            uuid,
            id,
            kind,
            ssid: field(dict, "802-11-wireless", "ssid").unwrap_or_default(),
            bssid: field::<String>(dict, "802-11-wireless", "bssid").map(|bssid| bssid.to_lowercase()),
            hidden: field(dict, "802-11-wireless", "hidden").unwrap_or(false),
            autoconnect: field(dict, "connection", "autoconnect").unwrap_or(true),
            timestamp: field::<u64>(dict, "connection", "timestamp").filter(|stamp| *stamp > 0),
            key_mgmt: field(dict, "802-11-wireless-security", "key-mgmt"),
            psk_flags: field(dict, "802-11-wireless-security", "psk-flags").unwrap_or(0),
            iface: field::<String>(dict, "connection", "interface-name").filter(|name| !name.is_empty()),
        })
    }

    fn known(&self) -> KnownProfile {
        KnownProfile {
            uuid: self.uuid.clone(),
            id: self.id.clone(),
            autoconnect: self.autoconnect,
            last_used: self.timestamp,
            // `GetSettings` never says whether a secret exists; a system-owned password setting is
            // what a stored one looks like (05 §2.2.1).
            secrets_stored: self.psk_flags == 0 && matches!(self.key_mgmt.as_deref(), Some("wpa-psk" | "sae" | "none")),
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Ids
// ---------------------------------------------------------------------------------------------

/// What a row is, independent of the id: stable for a (device, SSID) pair or a wired device.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum RowKey {
    Wifi { device: String, ssid: Vec<u8> },
    Wired { device: String },
}

/// The ids handed out per object path or row, never reused (05 §2.2).
#[derive(Debug, Default)]
pub struct Ids {
    next: u64,
    prompt: u64,
    devices: HashMap<String, NetDeviceId>,
    rows: HashMap<RowKey, NetRowId>,
}

impl Ids {
    /// The next prompt's number (never reused).
    pub fn next_prompt(&mut self) -> u64 {
        self.prompt += 1;
        self.prompt
    }

    fn device(&mut self, path: &str) -> NetDeviceId {
        if let Some(id) = self.devices.get(path) {
            return *id;
        }
        self.next += 1;
        let id = NetDeviceId(self.next);
        self.devices.insert(path.to_owned(), id);
        id
    }

    fn row(&mut self, key: &RowKey) -> NetRowId {
        if let Some(id) = self.rows.get(key) {
            return *id;
        }
        self.next += 1;
        let id = NetRowId(self.next);
        self.rows.insert(key.clone(), id);
        id
    }
}

// ---------------------------------------------------------------------------------------------
// The model
// ---------------------------------------------------------------------------------------------

/// What the requests need to know about a row.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RowMeta {
    pub key: RowKey,
    pub device: String,
    /// The reference access point (Wi-Fi, in range).
    pub ap: Option<String>,
    pub profile: Option<String>,
    pub security: WifiSecurity,
    pub ssid: Vec<u8>,
    pub name: String,
    pub kind: RowKind,
    /// The Wi-Fi device's RSN capability, for the settings of a new connection.
    pub device_rsn: bool,
}

/// Everything one pass over NetworkManager's objects produced.
#[derive(Debug, Default)]
pub struct Model {
    pub status: Option<NetStatus>,
    pub devices: Vec<NetDevice>,
    pub device_paths: HashMap<NetDeviceId, String>,
    pub rows: Vec<NetRow>,
    pub meta: HashMap<NetRowId, RowMeta>,
}

/// What the service knows besides the cache.
pub struct Input<'a> {
    pub cache: &'a ObjectCache,
    pub profiles: &'a BTreeMap<String, Profile>,
    /// `CLOCK_BOOTTIME` seconds, which `AccessPoint.LastSeen` counts in.
    pub boottime_s: i64,
    pub failures: &'a HashMap<RowKey, NetFailure>,
    pub scanning: bool,
    pub agent: AgentState,
    pub rfkill: Option<Airplane>,
    pub editor_available: bool,
}

fn device_state(raw: u32) -> DeviceState {
    match raw {
        20 => DeviceState::Unavailable,
        30 => DeviceState::Disconnected,
        40 => DeviceState::Preparing,
        50 => DeviceState::Configuring,
        60 => DeviceState::NeedAuth,
        70 => DeviceState::IpConfig,
        80 => DeviceState::IpCheck,
        90 => DeviceState::Secondaries,
        100 => DeviceState::Activated,
        110 => DeviceState::Deactivating,
        120 => DeviceState::Failed,
        _ => DeviceState::Unmanaged,
    }
}

fn path_of(properties: &Properties, name: &str) -> Option<String> {
    let path: OwnedObjectPath = get(properties, name)?;
    (path.as_str() != "/").then(|| path.to_string())
}

fn paths_of(properties: &Properties, name: &str) -> Vec<String> {
    get::<Vec<OwnedObjectPath>>(properties, name)
        .unwrap_or_default()
        .into_iter()
        .map(|path| path.to_string())
        .collect()
}

/// An access point.
#[derive(Clone, Debug)]
struct Ap {
    path: String,
    ssid: Vec<u8>,
    bssid: String,
    strength: u8,
    flags: u32,
    wpa: u32,
    rsn: u32,
    frequency: u32,
}

fn read_ap(cache: &ObjectCache, path: &str, boottime_s: i64, active: Option<&str>) -> Option<Ap> {
    let properties = cache.interface(path, ACCESS_POINT)?;
    let ssid: Vec<u8> = get(properties, "Ssid")?;
    let last_seen: i32 = get(properties, "LastSeen").unwrap_or(-1);
    let stale = last_seen >= 0 && boottime_s - i64::from(last_seen) > STALE_AP_S;
    if ssid.is_empty() || (stale && active != Some(path)) {
        return None;
    }
    Some(Ap {
        path: path.to_owned(),
        ssid,
        bssid: get::<String>(properties, "HwAddress")
            .unwrap_or_default()
            .to_lowercase(),
        strength: get::<u8>(properties, "Strength").unwrap_or(0).min(100),
        flags: get(properties, "Flags").unwrap_or(0),
        wpa: get(properties, "WpaFlags").unwrap_or(0),
        rsn: get(properties, "RsnFlags").unwrap_or(0),
        frequency: get(properties, "Frequency").unwrap_or(0),
    })
}

/// One active connection, joined to what the rows need.
struct Active {
    uuid: String,
    devices: Vec<String>,
    state: ConnState,
    ip4: Option<String>,
    ip6: Option<String>,
}

fn read_actives(cache: &ObjectCache) -> Vec<Active> {
    cache
        .with_interface(ACTIVE)
        .map(|(_, properties)| Active {
            uuid: get(properties, "Uuid").unwrap_or_default(),
            devices: paths_of(properties, "Devices"),
            state: match get::<u32>(properties, "State").unwrap_or(0) {
                1 => ConnState::Activating,
                2 => ConnState::Activated,
                3 => ConnState::Deactivating,
                _ => ConnState::Idle,
            },
            ip4: path_of(properties, "Ip4Config"),
            ip6: path_of(properties, "Ip6Config"),
        })
        .collect()
}

fn dict_list(properties: &Properties, name: &str) -> Vec<HashMap<String, OwnedValue>> {
    get(properties, name).unwrap_or_default()
}

fn text_of(map: &HashMap<String, OwnedValue>, key: &str) -> Option<String> {
    String::try_from(map.get(key)?.try_clone().ok()?).ok()
}

/// The address details of an active connection.
fn active_info(
    cache: &ObjectCache,
    active: &Active,
    iface: &str,
    hw: &str,
    link_mbps: Option<u32>,
    ap: Option<&Ap>,
) -> ActiveInfo {
    let mut info = ActiveInfo {
        iface: iface.to_owned(),
        hw_address: hw.to_owned(),
        link_mbps,
        ..ActiveInfo::default()
    };
    if let Some(properties) = active.ip4.as_deref().and_then(|path| cache.interface(path, IP4)) {
        for address in dict_list(properties, "AddressData").iter().take(MAX_ADDRESSES) {
            if let (Some(text), Some(prefix)) = (
                text_of(address, "address"),
                address
                    .get("prefix")
                    .and_then(|p| u32::try_from(p.try_clone().ok()?).ok()),
            ) {
                info.ipv4.push(format!("{text}/{prefix}"));
            }
        }
        info.gateway4 = get::<String>(properties, "Gateway").filter(|gateway| !gateway.is_empty());
        for server in dict_list(properties, "NameserverData") {
            if let Some(text) = text_of(&server, "address") {
                if info.dns.len() < MAX_ADDRESSES {
                    info.dns.push(text);
                }
            }
        }
    }
    if let Some(properties) = active.ip6.as_deref().and_then(|path| cache.interface(path, IP6)) {
        for address in dict_list(properties, "AddressData").iter().take(MAX_ADDRESSES) {
            if let (Some(text), Some(prefix)) = (
                text_of(address, "address"),
                address
                    .get("prefix")
                    .and_then(|p| u32::try_from(p.try_clone().ok()?).ok()),
            ) {
                info.ipv6.push(format!("{text}/{prefix}"));
            }
        }
        info.gateway6 = get::<String>(properties, "Gateway").filter(|gateway| !gateway.is_empty());
        for server in get::<Vec<Vec<u8>>>(properties, "Nameservers").unwrap_or_default() {
            if let Ok(octets) = <[u8; 16]>::try_from(server.as_slice()) {
                let text = std::net::Ipv6Addr::from(octets).to_string();
                if info.dns.len() < MAX_ADDRESSES && !info.dns.contains(&text) {
                    info.dns.push(text);
                }
            }
        }
    }
    if let Some(ap) = ap {
        info.bssid = Some(ap.bssid.to_uppercase());
        info.frequency_mhz = Some(ap.frequency).filter(|frequency| *frequency > 0);
        info.channel = channel(ap.frequency);
    }
    info
}

/// Everything the objects in `input.cache` make of NetworkManager's state (05 §2.3), `ids` giving
/// each device and row its number.
pub fn build(input: &Input<'_>, ids: &mut Ids) -> Model {
    let cache = input.cache;
    let mut model = Model::default();
    let manager = cache.interface(MANAGER_PATH, MANAGER);
    let actives = read_actives(cache);

    // -- Devices ------------------------------------------------------------------------------
    struct Dev<'a> {
        path: &'a str,
        id: NetDeviceId,
        kind: DeviceKind,
        iface: String,
        properties: &'a Properties,
        has_rsn: bool,
    }
    let mut devices: Vec<Dev<'_>> = Vec::new();
    for (path, properties) in cache.with_interface(DEVICE) {
        let kind = match get::<u32>(properties, "DeviceType") {
            Some(1) => DeviceKind::Ethernet,
            Some(2) => DeviceKind::Wifi,
            _ => continue,
        };
        if !get::<bool>(properties, "Managed").unwrap_or(true) || !get::<bool>(properties, "Real").unwrap_or(true) {
            continue;
        }
        // The type's own interface may still be on its way (`InterfacesAdded` arrives per
        // interface): wait for it rather than publish a device without a MAC address.
        let own = match kind {
            DeviceKind::Ethernet => WIRED,
            DeviceKind::Wifi => WIRELESS,
        };
        let Some(type_properties) = cache.interface(path, own) else {
            continue;
        };
        let state_raw: u32 = get(properties, "State").unwrap_or(10);
        let reason: u32 = get::<(u32, u32)>(properties, "StateReason").map_or(0, |(_, reason)| reason);
        let iface: String = get(properties, "Interface").unwrap_or_default();
        let state = device_state(state_raw);
        let id = ids.device(path);
        let speed_mbps = match kind {
            DeviceKind::Ethernet => get::<u32>(type_properties, "Speed").filter(|speed| *speed > 0),
            DeviceKind::Wifi if state == DeviceState::Activated => get::<u32>(type_properties, "Bitrate")
                .map(|kbps| kbps / 1000)
                .filter(|speed| *speed > 0),
            DeviceKind::Wifi => None,
        };
        model.devices.push(NetDevice {
            id,
            kind,
            iface: iface.clone(),
            state,
            reason,
            carrier: (kind == DeviceKind::Ethernet).then(|| get(type_properties, "Carrier").unwrap_or(false)),
            speed_mbps,
            hw_address: get(type_properties, "HwAddress").unwrap_or_default(),
        });
        model.device_paths.insert(id, path.to_owned());
        devices.push(Dev {
            path,
            id,
            kind,
            iface,
            properties,
            has_rsn: get::<u32>(type_properties, "WirelessCapabilities").unwrap_or(0) & CAP_RSN != 0,
        });
    }

    // -- Rows ---------------------------------------------------------------------------------
    let wifi_profiles: Vec<&Profile> = input
        .profiles
        .values()
        .filter(|profile| profile.kind == ProfileKind::Wifi)
        .collect();
    let mut matched: HashSet<&str> = HashSet::new();
    let mut seen_keys: HashSet<RowKey> = HashSet::new();

    for dev in &devices {
        let device_path = dev.path.to_owned();
        let device_active = actives
            .iter()
            .find(|active| active.devices.iter().any(|d| d == dev.path) && active.state != ConnState::Idle);
        let available = paths_of(dev.properties, "AvailableConnections");
        match dev.kind {
            DeviceKind::Wifi => {
                let wireless = cache.interface(dev.path, WIRELESS);
                let active_ap = wireless.and_then(|properties| path_of(properties, "ActiveAccessPoint"));
                let mut groups: BTreeMap<Vec<u8>, Vec<Ap>> = BTreeMap::new();
                for path in wireless
                    .map(|properties| paths_of(properties, "AccessPoints"))
                    .unwrap_or_default()
                {
                    if let Some(ap) = read_ap(cache, &path, input.boottime_s, active_ap.as_deref()) {
                        groups.entry(ap.ssid.clone()).or_default().push(ap);
                    }
                }
                for (ssid, aps) in groups {
                    // The reference access point: the active one, else the strongest, ties to
                    // the later one (05 §1.3 N2).
                    let reference = aps
                        .iter()
                        .find(|ap| active_ap.as_deref() == Some(ap.path.as_str()))
                        .or_else(|| aps.iter().max_by_key(|ap| ap.strength))
                        .expect("a group has an access point");
                    let candidates: Vec<&&Profile> = wifi_profiles
                        .iter()
                        .filter(|profile| profile.ssid == ssid)
                        .filter(|profile| profile.iface.as_deref().is_none_or(|name| name == dev.iface))
                        .filter(|profile| {
                            profile
                                .bssid
                                .as_ref()
                                .is_none_or(|bssid| aps.iter().any(|ap| ap.bssid == *bssid))
                        })
                        .collect();
                    let profile = candidates
                        .iter()
                        .max_by_key(|profile| {
                            let is_active = actives.iter().any(|a| {
                                a.uuid == profile.uuid
                                    && a.devices.iter().any(|d| d == dev.path)
                                    && a.state != ConnState::Idle
                            });
                            (
                                is_active,
                                available.contains(&profile.path),
                                profile.timestamp.unwrap_or(0),
                                std::cmp::Reverse(profile.path.clone()),
                            )
                        })
                        .map(|profile| **profile);
                    if let Some(profile) = profile {
                        matched.insert(&profile.path);
                    }
                    let key = RowKey::Wifi {
                        device: device_path.clone(),
                        ssid: ssid.clone(),
                    };
                    seen_keys.insert(key.clone());
                    let security = classify(dev.has_rsn, reference.flags, reference.wpa, reference.rsn);
                    let active = profile.and_then(|profile| {
                        actives
                            .iter()
                            .find(|a| a.uuid == profile.uuid && a.devices.iter().any(|d| d == dev.path))
                    });
                    let conn = active.map_or(ConnState::Idle, |active| active.state);
                    let details = (conn == ConnState::Activated)
                        .then(|| {
                            active.map(|active| {
                                let link = model_link(&model, dev.id);
                                active_info(
                                    cache,
                                    active,
                                    &dev.iface,
                                    &model_hw(&model, dev.id),
                                    link,
                                    aps.iter().find(|ap| active_ap.as_deref() == Some(ap.path.as_str())),
                                )
                            })
                        })
                        .flatten();
                    let name = sanitize(&ssid);
                    let id = ids.row(&key);
                    model.meta.insert(
                        id,
                        RowMeta {
                            key: key.clone(),
                            device: device_path.clone(),
                            ap: Some(reference.path.clone()),
                            profile: profile.map(|profile| profile.path.clone()),
                            security,
                            ssid: ssid.clone(),
                            name: name.clone(),
                            kind: RowKind::Wifi,
                            device_rsn: dev.has_rsn,
                        },
                    );
                    model.rows.push(NetRow {
                        id,
                        device: dev.id,
                        kind: RowKind::Wifi,
                        name,
                        ssid: ssid.iter().take(32).copied().collect(),
                        signal: reference.strength,
                        security,
                        in_range: true,
                        hidden: profile.is_some_and(|profile| profile.hidden),
                        known: profile.map(Profile::known),
                        conn,
                        failure: input.failures.get(&key).cloned(),
                        active: details,
                    });
                }
            }
            DeviceKind::Ethernet => {
                let wired_profile = device_active
                    .and_then(|active| input.profiles.values().find(|profile| profile.uuid == active.uuid))
                    .filter(|profile| profile.kind == ProfileKind::Wired)
                    .or_else(|| {
                        available
                            .iter()
                            .filter_map(|path| input.profiles.get(path))
                            .find(|profile| profile.kind == ProfileKind::Wired)
                    });
                let key = RowKey::Wired {
                    device: device_path.clone(),
                };
                seen_keys.insert(key.clone());
                let active =
                    device_active.filter(|active| wired_profile.is_some_and(|profile| profile.uuid == active.uuid));
                let conn = active.map_or(ConnState::Idle, |active| active.state);
                let carrier = model.devices.iter().find(|d| d.id == dev.id).and_then(|d| d.carrier);
                let details = (conn == ConnState::Activated)
                    .then(|| {
                        active.map(|active| {
                            active_info(
                                cache,
                                active,
                                &dev.iface,
                                &model_hw(&model, dev.id),
                                model_link(&model, dev.id),
                                None,
                            )
                        })
                    })
                    .flatten();
                let name = wired_profile.map_or_else(
                    || sanitize(dev.iface.as_bytes()),
                    |profile| sanitize(profile.id.as_bytes()),
                );
                let id = ids.row(&key);
                model.meta.insert(
                    id,
                    RowMeta {
                        key: key.clone(),
                        device: device_path.clone(),
                        ap: None,
                        profile: wired_profile.map(|profile| profile.path.clone()),
                        security: WifiSecurity::None,
                        ssid: Vec::new(),
                        name: name.clone(),
                        kind: RowKind::Wired,
                        device_rsn: false,
                    },
                );
                if let Some(profile) = wired_profile {
                    matched.insert(&profile.path);
                }
                model.rows.push(NetRow {
                    id,
                    device: dev.id,
                    kind: RowKind::Wired,
                    name,
                    ssid: Vec::new(),
                    signal: 0,
                    security: WifiSecurity::None,
                    in_range: carrier != Some(false),
                    hidden: false,
                    known: wired_profile.map(Profile::known),
                    conn,
                    failure: input.failures.get(&key).cloned(),
                    active: details,
                });
            }
        }
    }

    // Saved Wi-Fi networks that are not in range anywhere: one row each on the first Wi-Fi
    // device, so that the "Saved networks" page can list and forget them.
    if let Some(first) = devices.iter().find(|dev| dev.kind == DeviceKind::Wifi) {
        let mut leftovers: BTreeMap<Vec<u8>, &Profile> = BTreeMap::new();
        for profile in &wifi_profiles {
            if matched.contains(profile.path.as_str()) {
                continue;
            }
            let best = leftovers.entry(profile.ssid.clone()).or_insert(profile);
            if (profile.timestamp, std::cmp::Reverse(&profile.path)) > (best.timestamp, std::cmp::Reverse(&best.path)) {
                *best = profile;
            }
        }
        for (ssid, profile) in leftovers {
            let key = RowKey::Wifi {
                device: first.path.to_owned(),
                ssid: ssid.clone(),
            };
            if !seen_keys.insert(key.clone()) {
                continue;
            }
            let active = actives
                .iter()
                .find(|a| a.uuid == profile.uuid && a.devices.iter().any(|d| d == first.path));
            let conn = active.map_or(ConnState::Idle, |active| active.state);
            let name = if ssid.is_empty() {
                sanitize(profile.id.as_bytes())
            } else {
                sanitize(&ssid)
            };
            let id = ids.row(&key);
            model.meta.insert(
                id,
                RowMeta {
                    key: key.clone(),
                    device: first.path.to_owned(),
                    ap: None,
                    profile: Some(profile.path.clone()),
                    security: security_of_profile(profile),
                    ssid: ssid.clone(),
                    name: name.clone(),
                    kind: RowKind::Wifi,
                    device_rsn: first.has_rsn,
                },
            );
            model.rows.push(NetRow {
                id,
                device: first.id,
                kind: RowKind::Wifi,
                name,
                ssid: ssid.iter().take(32).copied().collect(),
                signal: 0,
                security: security_of_profile(profile),
                in_range: false,
                hidden: profile.hidden,
                known: Some(profile.known()),
                conn,
                failure: input.failures.get(&key).cloned(),
                active: None,
            });
        }
    }

    // -- Status -------------------------------------------------------------------------------
    let wifi_present = devices.iter().any(|dev| dev.kind == DeviceKind::Wifi);
    let manager_bool = |name: &str, default: bool| manager.and_then(|p| get::<bool>(p, name)).unwrap_or(default);
    let connectivity = match manager.and_then(|p| get::<u32>(p, "Connectivity")) {
        Some(1) => Connectivity::None,
        Some(2) => Connectivity::Portal,
        Some(3) => Connectivity::Limited,
        Some(4) => Connectivity::Full,
        _ => Connectivity::Unknown,
    };
    let portal_url = manager
        .and_then(|p| get::<String>(p, "ConnectivityCheckUri"))
        .filter(|uri| {
            connectivity == Connectivity::Portal && (uri.starts_with("http://") || uri.starts_with("https://"))
        });
    let primary = manager
        .and_then(|p| path_of(p, "PrimaryConnection"))
        .and_then(|path| cache.interface(&path, ACTIVE))
        .map_or(PrimaryLink::None, |properties| {
            match get::<String>(properties, "Type").as_deref() {
                Some("802-3-ethernet") => PrimaryLink::Wired,
                Some("802-11-wireless") => PrimaryLink::Wifi,
                _ => PrimaryLink::Other,
            }
        });
    model.status = Some(NetStatus {
        networking: manager_bool("NetworkingEnabled", true),
        wifi: if wifi_present {
            WifiRadio::Present {
                enabled: manager_bool("WirelessEnabled", true),
                hardware_enabled: manager_bool("WirelessHardwareEnabled", true),
            }
        } else {
            WifiRadio::Absent
        },
        connectivity,
        portal_url,
        primary,
        scanning: input.scanning,
        agent: input.agent,
        rfkill: input.rfkill,
        editor_available: input.editor_available,
    });
    model
}

fn model_link(model: &Model, id: NetDeviceId) -> Option<u32> {
    model
        .devices
        .iter()
        .find(|device| device.id == id)
        .and_then(|device| device.speed_mbps)
}

fn model_hw(model: &Model, id: NetDeviceId) -> String {
    model
        .devices
        .iter()
        .find(|device| device.id == id)
        .map(|device| device.hw_address.clone())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests;
