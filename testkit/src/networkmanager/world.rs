//! What the fake NetworkManager knows: its devices, access points, saved profiles, active
//! connections and IP configurations, as plain data behind one mutex. The D-Bus objects of
//! [`super::objects`] read from it and [`super::activation`] changes it.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use tokio::sync::Notify;
use zbus::zvariant::{OwnedValue, Value};

/// A connection's settings as D-Bus carries them: `a{sa{sv}}`.
pub type Dict = HashMap<String, HashMap<String, OwnedValue>>;

/// `NMDeviceType`.
pub const DEVICE_ETHERNET: u32 = 1;
pub const DEVICE_WIFI: u32 = 2;

/// `NMDeviceState`.
pub mod device_state {
    pub const UNMANAGED: u32 = 10;
    pub const UNAVAILABLE: u32 = 20;
    pub const DISCONNECTED: u32 = 30;
    pub const PREPARE: u32 = 40;
    pub const CONFIG: u32 = 50;
    pub const NEED_AUTH: u32 = 60;
    pub const IP_CONFIG: u32 = 70;
    pub const IP_CHECK: u32 = 80;
    pub const SECONDARIES: u32 = 90;
    pub const ACTIVATED: u32 = 100;
    pub const DEACTIVATING: u32 = 110;
    pub const FAILED: u32 = 120;
}

/// `NMDeviceStateReason`, the ones the fake and its tests use.
pub mod reason {
    pub const UNKNOWN: u32 = 0;
    pub const NONE: u32 = 1;
    pub const CONFIG_FAILED: u32 = 4;
    pub const NO_SECRETS: u32 = 7;
    pub const SUPPLICANT_DISCONNECT: u32 = 8;
    pub const SUPPLICANT_CONFIG_FAILED: u32 = 9;
    pub const SUPPLICANT_FAILED: u32 = 10;
    pub const SUPPLICANT_TIMEOUT: u32 = 11;
    pub const DHCP_START_FAILED: u32 = 15;
    pub const DHCP_ERROR: u32 = 16;
    pub const DHCP_FAILED: u32 = 17;
    pub const USER_REQUESTED: u32 = 39;
    pub const CARRIER: u32 = 40;
    pub const SSID_NOT_FOUND: u32 = 53;
}

/// `NMActiveConnectionState`.
pub mod active_state {
    pub const ACTIVATING: u32 = 1;
    pub const ACTIVATED: u32 = 2;
    pub const DEACTIVATING: u32 = 3;
    pub const DEACTIVATED: u32 = 4;
}

/// `NMSecretAgentGetSecretsFlags`.
pub mod secret_flags {
    pub const ALLOW_INTERACTION: u32 = 0x1;
    pub const REQUEST_NEW: u32 = 0x2;
    pub const USER_REQUESTED: u32 = 0x4;
}

/// Setting keys whose values are secrets: `GetSettings` never returns them.
const SECRET_KEYS: &[&str] = &[
    "psk",
    "wep-key0",
    "wep-key1",
    "wep-key2",
    "wep-key3",
    "leap-password",
    "password",
    "private-key-password",
];

pub const WIRELESS: &str = "802-11-wireless";
pub const SECURITY: &str = "802-11-wireless-security";
pub const WIRED: &str = "802-3-ethernet";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Kind {
    Ethernet,
    Wifi,
}

pub(super) struct Device {
    pub id: u32,
    pub iface: String,
    pub kind: Kind,
    pub state: u32,
    pub reason: u32,
    pub carrier: bool,
    pub speed: u32,
    pub hw: String,
    pub caps: u32,
    pub active: Option<u32>,
    pub ip4: Option<u32>,
    pub ip6: Option<u32>,
    /// `CLOCK_BOOTTIME` milliseconds of the last finished scan; -1 never.
    pub last_scan: i64,
    pub active_ap: Option<u32>,
    pub bitrate: u32,
    pub managed: bool,
    /// When the last `RequestScan` was accepted.
    pub last_request: Option<std::time::Instant>,
}

pub(super) struct Ap {
    pub id: u32,
    pub device: u32,
    pub ssid: Vec<u8>,
    pub bssid: String,
    pub flags: u32,
    pub wpa: u32,
    pub rsn: u32,
    pub strength: u8,
    pub freq: u32,
    /// `CLOCK_BOOTTIME` seconds.
    pub last_seen: i32,
}

pub(super) struct Profile {
    pub id: u32,
    pub settings: Dict,
    /// `(setting, key)` -> secret. Only system-owned ones are kept here.
    pub secrets: BTreeMap<(String, String), String>,
    pub unsaved: bool,
}

impl Profile {
    pub fn string(&self, setting: &str, key: &str) -> Option<String> {
        let value = self.settings.get(setting)?.get(key)?;
        String::try_from(value.try_clone().ok()?).ok()
    }

    pub fn uuid(&self) -> String {
        self.string("connection", "uuid").unwrap_or_default()
    }

    pub fn name(&self) -> String {
        self.string("connection", "id").unwrap_or_default()
    }

    pub fn kind(&self) -> Option<Kind> {
        match self.string("connection", "type")?.as_str() {
            WIRELESS => Some(Kind::Wifi),
            WIRED => Some(Kind::Ethernet),
            _ => None,
        }
    }

    pub fn ssid(&self) -> Vec<u8> {
        self.settings
            .get(WIRELESS)
            .and_then(|section| section.get("ssid"))
            .and_then(|value| Vec::<u8>::try_from(value.try_clone().ok()?).ok())
            .unwrap_or_default()
    }

    pub fn boolean(&self, setting: &str, key: &str, default: bool) -> bool {
        self.settings
            .get(setting)
            .and_then(|section| section.get(key))
            .and_then(|value| bool::try_from(value.try_clone().ok()?).ok())
            .unwrap_or(default)
    }

    pub fn autoconnect(&self) -> bool {
        self.boolean("connection", "autoconnect", true)
    }

    pub fn priority(&self) -> i32 {
        self.settings
            .get("connection")
            .and_then(|section| section.get("autoconnect-priority"))
            .and_then(|value| i32::try_from(value.try_clone().ok()?).ok())
            .unwrap_or(0)
    }

    pub fn timestamp(&self) -> u64 {
        self.settings
            .get("connection")
            .and_then(|section| section.get("timestamp"))
            .and_then(|value| u64::try_from(value.try_clone().ok()?).ok())
            .unwrap_or(0)
    }

    pub fn secret(&self, setting: &str, key: &str) -> Option<&String> {
        self.secrets.get(&(setting.to_owned(), key.to_owned()))
    }

    /// The setting and key a Wi-Fi profile's password lives under, from its `key-mgmt`.
    pub fn password_key(&self) -> Option<(&'static str, &'static str)> {
        match self.string(SECURITY, "key-mgmt")?.as_str() {
            "wpa-psk" | "sae" => Some((SECURITY, "psk")),
            "none" => Some((SECURITY, "wep-key0")),
            _ => None,
        }
    }
}

pub(super) struct Active {
    pub id: u32,
    pub profile: u32,
    pub device: u32,
    pub ap: Option<u32>,
    pub state: u32,
    pub specific: String,
    pub ip4: Option<u32>,
    pub ip6: Option<u32>,
    /// Woken when the activation is cancelled while it waits for an agent.
    pub cancel: Arc<Notify>,
    pub user_requested: bool,
}

pub(super) struct IpConfig {
    pub id: u32,
    pub v6: bool,
    pub address: String,
    pub prefix: u32,
    pub gateway: String,
    pub dns: Vec<String>,
}

#[derive(Clone, Debug)]
pub(super) struct Agent {
    pub identifier: String,
    pub sender: String,
}

/// What a test makes the next scan show or hide.
#[derive(Clone, Debug)]
pub enum ApChange {
    /// An access point appears on its device.
    Appear(super::ApSpec),
    /// The access points with this SSID (all its BSSIDs) vanish from `device`.
    Vanish { device: super::DeviceId, ssid: Vec<u8> },
}

pub(super) struct World {
    pub next: u32,
    pub devices: BTreeMap<u32, Device>,
    pub aps: BTreeMap<u32, Ap>,
    pub profiles: BTreeMap<u32, Profile>,
    pub actives: BTreeMap<u32, Active>,
    pub ips: BTreeMap<u32, IpConfig>,
    pub wifi_enabled: bool,
    pub wifi_hardware: bool,
    pub connectivity: u32,
    pub check_uri: String,
    pub agents: Vec<Agent>,
    pub agent_registrations: Vec<String>,
    pub refuse_agents: bool,
    pub expected_psk: HashMap<Vec<u8>, String>,
    pub fail_next: Option<u32>,
    pub scripted_scans: std::collections::VecDeque<Vec<ApChange>>,
    pub keep_secrets: bool,
    /// Profiles the user disconnected by hand: they do not autoconnect again until activated.
    pub blocked: HashSet<u32>,
    /// A refusal for the next call of a method (polkit saying no).
    pub deny: HashSet<String>,
    pub step: Duration,
    pub scan_throttle: Duration,
    pub scan_delay: Duration,
    /// Bumped by `stop()`: running activations end.
    pub generation: u64,
    pub running: bool,
}

impl World {
    pub fn new() -> World {
        World {
            next: 1,
            devices: BTreeMap::new(),
            aps: BTreeMap::new(),
            profiles: BTreeMap::new(),
            actives: BTreeMap::new(),
            ips: BTreeMap::new(),
            wifi_enabled: true,
            wifi_hardware: true,
            connectivity: 4,
            check_uri: String::new(),
            agents: Vec::new(),
            agent_registrations: Vec::new(),
            refuse_agents: false,
            expected_psk: HashMap::new(),
            fail_next: None,
            scripted_scans: Default::default(),
            keep_secrets: true,
            blocked: HashSet::new(),
            deny: HashSet::new(),
            step: Duration::from_millis(15),
            scan_throttle: Duration::from_secs(10),
            scan_delay: Duration::from_millis(40),
            generation: 0,
            running: true,
        }
    }

    pub fn id(&mut self) -> u32 {
        let id = self.next;
        self.next += 1;
        id
    }

    /// The access points a device lists: none while the radio is off.
    pub fn visible_aps(&self, device: u32) -> Vec<u32> {
        if !self.wifi_enabled {
            return Vec::new();
        }
        self.aps
            .values()
            .filter(|ap| ap.device == device)
            .map(|ap| ap.id)
            .collect()
    }

    /// The profiles `device` could activate right now.
    pub fn available(&self, device: u32) -> Vec<u32> {
        let Some(dev) = self.devices.get(&device) else {
            return Vec::new();
        };
        if dev.state <= device_state::UNAVAILABLE {
            return Vec::new();
        }
        let ssids: Vec<Vec<u8>> = self
            .visible_aps(device)
            .iter()
            .filter_map(|ap| self.aps.get(ap))
            .map(|ap| ap.ssid.clone())
            .collect();
        self.profiles
            .values()
            .filter(|profile| match (profile.kind(), dev.kind) {
                (Some(Kind::Ethernet), Kind::Ethernet) => true,
                (Some(Kind::Wifi), Kind::Wifi) => {
                    profile.boolean(WIRELESS, "hidden", false) || ssids.contains(&profile.ssid())
                }
                _ => false,
            })
            .map(|profile| profile.id)
            .collect()
    }

    /// The active connection that counts as the primary one: a wired one first.
    pub fn primary(&self) -> Option<u32> {
        let activated = |kind| {
            self.actives
                .values()
                .find(|active| {
                    active.state == active_state::ACTIVATED
                        && self
                            .devices
                            .get(&active.device)
                            .is_some_and(|device| device.kind == kind)
                })
                .map(|active| active.id)
        };
        activated(Kind::Ethernet).or_else(|| activated(Kind::Wifi))
    }

    pub fn ip_for(&mut self, device: u32, v6: bool) -> u32 {
        let id = self.id();
        let (address, prefix, gateway, dns) = if v6 {
            (
                format!("fd00:{device:x}::23"),
                64,
                format!("fd00:{device:x}::1"),
                vec![format!("fd00:{device:x}::1")],
            )
        } else {
            (
                format!("192.168.{}.23", 10 + device),
                24,
                format!("192.168.{}.1", 10 + device),
                vec![format!("192.168.{}.1", 10 + device), "9.9.9.9".to_owned()],
            )
        };
        self.ips.insert(
            id,
            IpConfig {
                id,
                v6,
                address,
                prefix,
                gateway,
                dns,
            },
        );
        id
    }
}

/// The settings and the secrets of a dictionary that came over the bus: the secrets move out of
/// the dictionary, as `GetSettings` never returns them.
pub(super) fn split_secrets(mut dict: Dict) -> (Dict, BTreeMap<(String, String), String>) {
    let mut secrets = BTreeMap::new();
    for (setting, section) in dict.iter_mut() {
        for key in SECRET_KEYS {
            if let Some(value) = section.remove(*key) {
                if let Ok(text) = String::try_from(value) {
                    secrets.insert((setting.clone(), (*key).to_owned()), text);
                }
            }
        }
    }
    (dict, secrets)
}

/// A value of the dictionary as text; `None` for another type.
pub(super) fn string_of(value: &OwnedValue) -> Option<String> {
    String::try_from(value.try_clone().ok()?).ok()
}

pub(super) fn owned<'a>(value: impl Into<Value<'a>>) -> OwnedValue {
    value.into().try_to_owned().expect("a value without fds")
}

/// Seconds of `CLOCK_BOOTTIME`, which `AccessPoint.LastSeen` counts in.
pub fn boottime_seconds() -> i32 {
    (boottime_millis() / 1000) as i32
}

/// Milliseconds of `CLOCK_BOOTTIME`, which `Wireless.LastScan` counts in.
pub fn boottime_millis() -> i64 {
    let now = rustix::time::clock_gettime(rustix::time::ClockId::Boottime);
    now.tv_sec * 1000 + now.tv_nsec / 1_000_000
}

pub(super) fn unix_seconds() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or(0)
}

static UUIDS: AtomicU64 = AtomicU64::new(1);

/// A fake but well-formed UUID, unique within the process.
pub(super) fn fake_uuid() -> String {
    let n = UUIDS.fetch_add(1, Ordering::Relaxed);
    format!("00000000-0000-4000-8000-{n:012x}")
}
