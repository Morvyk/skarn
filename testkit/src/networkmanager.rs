//! `FakeNetworkManager`: `org.freedesktop.NetworkManager` on a private system bus (05 §5.3).
//!
//! Like [`crate::FakeLogind`], the fake runs its own zbus connection, answers calls whatever the
//! test's thread is doing, records them as text that never holds a password ([`calls`]), refuses to
//! start on the real system bus and releases its name when dropped.
//!
//! **What it models** (the interface XML is written by hand from the documented names and types):
//!
//! * the Manager (`WirelessEnabled` read-write, `WirelessHardwareEnabled`, `Connectivity`,
//!   `ConnectivityCheckUri`, `ActivateConnection`, `AddAndActivateConnection(2)`,
//!   `DeactivateConnection`), an ObjectManager at `/org/freedesktop`, the AgentManager (the caller
//!   of `Register` is recorded and called back), Settings and `Settings.Connection` (`GetSettings`,
//!   `Update`, `UpdateUnsaved`, `Update2`, `Delete`, `GetSecrets`, `Updated`);
//! * Ethernet and Wi-Fi devices with their `Device.Wired` / `Device.Wireless` interfaces, access
//!   points (several BSSIDs per SSID, an empty SSID, `LastSeen`), IP4 and IP6 configurations,
//!   active connections;
//! * an **activation state machine** with real-time steps (`Preparing`, `Config`, `NeedAuth`,
//!   `IpConfig`, `Activated`), a **wrong-password sequence** that calls the registered secret agent
//!   back with `REQUEST_NEW`, NetworkManager's own autoconnect, a scan that is refused inside
//!   [`World::scan_throttle`] of the last one and can make scripted access points appear, cable
//!   unplug and replug, the Wi-Fi radio, and `stop()` / `start()` for a daemon restart.
//!
//! **Spike 1 (05 §6, risk 1): does `Settings.Connection.Update` drop stored secrets?** The fake
//! models both answers: with [`FakeNetworkManager::keep_secrets_on_update`] on (the default) an
//! `Update` that omits a system-owned secret keeps it, with it off the secret is dropped, as a
//! daemon that replaces the whole profile would. Real NetworkManager settles which is true: row
//! NB7 of `docs/NETBT-TTY-CHECKLIST.md`; the helper is written to be safe either way.

mod activation;
mod objects;
mod world;

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use zbus::fdo::ObjectManager;
use zbus::zvariant::OwnedValue;

use crate::bus::{RealSystemBus, refuse_real_system_bus};
use crate::service::Service;
use crate::{Calls, PATIENCE, wait_until};

pub use objects::{
    AGENT_INTERFACE, AGENT_MANAGER_PATH, AGENT_PATH, NM_PATH, SETTINGS_PATH, active_path, ap_path, device_path,
    ip4_path, ip6_path, profile_path,
};
pub use world::{
    ApChange, DEVICE_ETHERNET, DEVICE_WIFI, SECURITY, WIRED, WIRELESS, active_state, boottime_millis, boottime_seconds,
    device_state, reason, secret_flags,
};

use objects::{AgentManagerIface, Inner, ManagerIface, SettingsIface, Shared};
use world::{Dict, Kind, Profile, owned};

/// The bus name.
pub const NAME: &str = "org.freedesktop.NetworkManager";
/// The Manager's object.
pub const MANAGER_PATH: &str = "/org/freedesktop/NetworkManager";
/// The ObjectManager's path: NetworkManager serves it one level above the Manager.
pub const ROOT_PATH: &str = "/org/freedesktop";

/// `NM_802_11_AP_FLAGS_PRIVACY`.
pub const AP_PRIVACY: u32 = 0x1;
/// `NM_802_11_AP_SEC_*`: ciphers and key management an access point advertises in `WpaFlags` and
/// `RsnFlags`.
pub const SEC_TKIP: u32 = 0x4;
pub const SEC_CCMP: u32 = 0x8;
pub const SEC_PSK: u32 = 0x100;
pub const SEC_8021X: u32 = 0x200;
pub const SEC_SAE: u32 = 0x400;
pub const SEC_OWE: u32 = 0x800;
pub const SEC_OWE_TM: u32 = 0x1000;
pub const SEC_EAP_SUITE_B_192: u32 = 0x2000;
/// `NM_WIFI_DEVICE_CAP_*` of a modern card: every cipher, WPA, RSN, 2.4 and 5 GHz.
pub const WIFI_CAPS: u32 = 0x1 | 0x2 | 0x4 | 0x8 | 0x10 | 0x20 | 0x200 | 0x400;

/// The guard of every constructor of the fake: `Err` for an address that is, or would be, the
/// machine's system bus (05 §5.3, "never the real system bus").
pub fn guard(address: &str) -> Result<(), RealSystemBus> {
    refuse_real_system_bus(Some(address))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct DeviceId(pub u32);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ApId(pub u32);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ProfileId(pub u32);

/// An access point to add.
#[derive(Clone, Debug)]
pub struct ApSpec {
    pub device: DeviceId,
    pub ssid: Vec<u8>,
    pub bssid: String,
    pub flags: u32,
    pub wpa: u32,
    pub rsn: u32,
    pub strength: u8,
    pub freq: u32,
}

impl ApSpec {
    /// An open access point.
    pub fn new(device: DeviceId, ssid: &str, strength: u8) -> ApSpec {
        // A BSSID made of the SSID's bytes, so that two names never share one.
        let mut bytes = [0x02u8, 0, 0, 0, 0, 0];
        for (index, byte) in ssid.bytes().enumerate() {
            bytes[1 + index % 5] ^= byte.wrapping_add(index as u8);
        }
        ApSpec {
            device,
            ssid: ssid.as_bytes().to_vec(),
            bssid: bytes.map(|byte| format!("{byte:02X}")).join(":"),
            flags: 0,
            wpa: 0,
            rsn: 0,
            strength,
            freq: 5180,
        }
    }

    pub fn bssid(mut self, bssid: &str) -> ApSpec {
        self.bssid = bssid.to_owned();
        self
    }

    pub fn freq(mut self, mhz: u32) -> ApSpec {
        self.freq = mhz;
        self
    }

    /// WPA2-Personal.
    pub fn wpa2_psk(mut self) -> ApSpec {
        self.flags = AP_PRIVACY;
        self.rsn = SEC_PSK | SEC_CCMP;
        self
    }

    /// WPA1-Personal only.
    pub fn wpa1_psk(mut self) -> ApSpec {
        self.flags = AP_PRIVACY;
        self.wpa = SEC_PSK | SEC_TKIP;
        self
    }

    /// WPA3-Personal.
    pub fn sae(mut self) -> ApSpec {
        self.flags = AP_PRIVACY;
        self.rsn = SEC_SAE | SEC_CCMP;
        self
    }

    /// WPA2/WPA3 transition mode: both PSK and SAE.
    pub fn wpa3_transition(mut self) -> ApSpec {
        self.flags = AP_PRIVACY;
        self.rsn = SEC_PSK | SEC_SAE | SEC_CCMP;
        self
    }

    /// Static WEP: the privacy flag and no WPA.
    pub fn wep(mut self) -> ApSpec {
        self.flags = AP_PRIVACY;
        self
    }

    /// Opportunistic Wireless Encryption.
    pub fn owe(mut self) -> ApSpec {
        self.flags = AP_PRIVACY;
        self.rsn = SEC_OWE | SEC_CCMP;
        self
    }

    /// WPA2-Enterprise.
    pub fn eap(mut self) -> ApSpec {
        self.flags = AP_PRIVACY;
        self.rsn = SEC_8021X | SEC_CCMP;
        self
    }

    /// WPA3-Enterprise 192 bit.
    pub fn eap_suite_b(mut self) -> ApSpec {
        self.flags = AP_PRIVACY;
        self.rsn = SEC_8021X | SEC_EAP_SUITE_B_192 | SEC_CCMP;
        self
    }
}

/// A saved profile to add.
#[derive(Clone, Debug)]
pub struct ProfileSpec {
    pub id: String,
    /// `None`: an Ethernet profile.
    pub ssid: Option<Vec<u8>>,
    pub key_mgmt: Option<String>,
    pub psk: Option<String>,
    pub psk_flags: u32,
    pub autoconnect: bool,
    pub priority: i32,
    pub timestamp: u64,
    pub hidden: bool,
}

impl ProfileSpec {
    /// An open Wi-Fi profile; the id is also the SSID.
    pub fn wifi(ssid: &str) -> ProfileSpec {
        ProfileSpec {
            id: ssid.to_owned(),
            ssid: Some(ssid.as_bytes().to_vec()),
            key_mgmt: None,
            psk: None,
            psk_flags: 0,
            autoconnect: true,
            priority: 0,
            timestamp: 0,
            hidden: false,
        }
    }

    pub fn wired(id: &str) -> ProfileSpec {
        ProfileSpec {
            id: id.to_owned(),
            ssid: None,
            key_mgmt: None,
            psk: None,
            psk_flags: 0,
            autoconnect: true,
            priority: 0,
            timestamp: 0,
            hidden: false,
        }
    }

    /// WPA-Personal with a stored (system-owned) password.
    pub fn psk(mut self, psk: &str) -> ProfileSpec {
        self.key_mgmt = Some("wpa-psk".into());
        self.psk = Some(psk.to_owned());
        self
    }

    /// WPA3-Personal with a stored password.
    pub fn sae(mut self, psk: &str) -> ProfileSpec {
        self.key_mgmt = Some("sae".into());
        self.psk = Some(psk.to_owned());
        self
    }

    /// WPA-Personal whose password NetworkManager does not hold (asked every time).
    pub fn psk_not_stored(mut self) -> ProfileSpec {
        self.key_mgmt = Some("wpa-psk".into());
        self.psk = None;
        self
    }

    pub fn autoconnect(mut self, on: bool) -> ProfileSpec {
        self.autoconnect = on;
        self
    }

    pub fn priority(mut self, priority: i32) -> ProfileSpec {
        self.priority = priority;
        self
    }

    /// `connection.timestamp`, Unix seconds.
    pub fn timestamp(mut self, seconds: u64) -> ProfileSpec {
        self.timestamp = seconds;
        self
    }

    pub fn hidden(mut self) -> ProfileSpec {
        self.hidden = true;
        self
    }

    fn settings(&self) -> (Dict, Option<String>) {
        let mut connection = HashMap::from([
            ("id".to_owned(), owned(self.id.as_str())),
            ("uuid".to_owned(), owned(world::fake_uuid())),
            (
                "type".to_owned(),
                owned(if self.ssid.is_some() { WIRELESS } else { WIRED }),
            ),
            ("autoconnect".to_owned(), owned(self.autoconnect)),
            ("timestamp".to_owned(), owned(self.timestamp)),
        ]);
        if self.priority != 0 {
            connection.insert("autoconnect-priority".to_owned(), owned(self.priority));
        }
        let mut dict = Dict::from([("connection".to_owned(), connection)]);
        if let Some(ssid) = &self.ssid {
            let mut wireless = HashMap::from([
                ("ssid".to_owned(), owned(ssid.clone())),
                ("mode".to_owned(), owned("infrastructure")),
            ]);
            if self.hidden {
                wireless.insert("hidden".to_owned(), owned(true));
            }
            dict.insert(WIRELESS.to_owned(), wireless);
            if let Some(key_mgmt) = &self.key_mgmt {
                dict.insert(
                    SECURITY.to_owned(),
                    HashMap::from([
                        ("key-mgmt".to_owned(), owned(key_mgmt.as_str())),
                        ("psk-flags".to_owned(), owned(self.psk_flags)),
                    ]),
                );
            }
        } else {
            dict.insert(WIRED.to_owned(), HashMap::new());
        }
        (dict, self.psk.clone())
    }
}

/// A `GetSecrets` call the fake made to the agent and is waiting on ([`FakeNetworkManager::ask_agent`]).
#[derive(Clone)]
pub struct AgentCall {
    outcome: Arc<Mutex<Option<Result<bool, String>>>>,
}

impl AgentCall {
    /// How it ended, if it has: `Ok(true)` with a secret in the answer, `Ok(false)` with none,
    /// `Err(name)` with the error's last word (`NoSecrets`, `UserCanceled`, `AgentCanceled`).
    pub fn finished(&self) -> Option<Result<bool, String>> {
        self.outcome.lock().unwrap().clone()
    }

    /// Waits for it to end.
    pub fn wait(&self) -> Result<bool, String> {
        wait_until("the agent call to end", PATIENCE, || self.finished())
    }
}

/// One active connection, for the tests' eyes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ActiveSummary {
    pub profile: String,
    pub iface: String,
    pub state: u32,
}

/// A fake NetworkManager. Stopped, with its name, when dropped.
pub struct FakeNetworkManager {
    service: Service,
    inner: Shared,
}

impl FakeNetworkManager {
    /// Serves NetworkManager on the private system bus at `address`. Panics on the real system bus.
    pub fn start(address: &str) -> FakeNetworkManager {
        FakeNetworkManager::try_start(address).unwrap_or_else(|err| panic!("{err}"))
    }

    /// Serves NetworkManager on the private system bus at `address`, or refuses when the address
    /// leads to the real system bus (checked before anything connects).
    pub fn try_start(address: &str) -> Result<FakeNetworkManager, RealSystemBus> {
        guard(address)?;
        let inner = Inner::new(Calls::default());
        let objects = inner.clone();
        let mut service = Service::start(address, "the fake NetworkManager", move |builder| {
            builder
                .name(NAME)?
                .serve_at(ROOT_PATH, ObjectManager)?
                .serve_at(NM_PATH, ManagerIface { s: objects.clone() })?
                .serve_at(AGENT_MANAGER_PATH, AgentManagerIface { s: objects.clone() })?
                .serve_at(SETTINGS_PATH, SettingsIface { s: objects })
        });
        service.owns(NAME);
        inner
            .connection
            .set(service.connection().clone())
            .expect("a connection is set once");
        Ok(FakeNetworkManager { service, inner })
    }

    fn run<T: Send + 'static>(
        &self,
        f: impl FnOnce(Shared) -> std::pin::Pin<Box<dyn std::future::Future<Output = T> + Send>> + Send + 'static,
    ) -> T {
        let inner = self.inner.clone();
        self.service.run(f(inner))
    }

    // -- What happened ------------------------------------------------------------------------

    /// The calls so far (never a password): `ActivateConnection HomeNet wlan0 ap3`,
    /// `AddAndActivateConnection ssid=Cafe key-mgmt=wpa-psk secret=set autoconnect=true ...`,
    /// `RequestScan wlan0`, `Delete Cafe`, `AgentGetSecrets Cafe 802-11-wireless-security flags=3`,
    /// `DeviceState wlan0 60 7`, ...
    pub fn calls(&self) -> Vec<String> {
        self.inner.calls.all()
    }

    /// Waits for a call that starts with `prefix`.
    pub fn wait_call(&self, prefix: &str) -> String {
        self.inner.calls.wait(prefix, PATIENCE)
    }

    /// How many calls start with `prefix`.
    pub fn count_calls(&self, prefix: &str) -> usize {
        self.calls().iter().filter(|call| call.starts_with(prefix)).count()
    }

    /// The agent identifiers registered so far, in order (also those replaced since).
    pub fn agent_registrations(&self) -> Vec<String> {
        self.inner.w().agent_registrations.clone()
    }

    /// Asks the registered secret agent for `setting`'s secrets of the profile named `profile`, as
    /// NetworkManager does (`GetSecrets` with `flags`, `secret_flags`). The call is held open: the
    /// returned handle says when it ended. The profile's settings (without secrets) go with it; a
    /// profile that does not exist is asked about as a made-up Wi-Fi profile.
    pub fn ask_agent(&self, profile: &str, setting: &str, flags: u32) -> AgentCall {
        let outcome: Arc<Mutex<Option<Result<bool, String>>>> = Arc::default();
        let (name, setting, shared, done) = (
            profile.to_owned(),
            setting.to_owned(),
            self.inner.clone(),
            outcome.clone(),
        );
        self.service.spawn(async move {
            let (path, dict) = {
                let world = shared.w();
                match world.profiles.values().find(|candidate| candidate.name() == name) {
                    Some(found) => (objects::profile_path(found.id), found.settings.clone()),
                    None => (
                        objects::profile_path(999),
                        Dict::from([
                            (
                                "connection".to_owned(),
                                HashMap::from([("id".to_owned(), owned(name.as_str()))]),
                            ),
                            (
                                SECURITY.to_owned(),
                                HashMap::from([("key-mgmt".to_owned(), owned("wpa-psk"))]),
                            ),
                        ]),
                    ),
                }
            };
            let sender = shared.w().agents.first().map(|agent| agent.sender.clone());
            let Some(sender) = sender else {
                *done.lock().unwrap() = Some(Err("no agent".to_owned()));
                return;
            };
            let body = (
                dict,
                zbus::zvariant::ObjectPath::try_from(path.as_str()).unwrap(),
                setting,
                Vec::<String>::new(),
                flags,
            );
            let reply = shared
                .conn()
                .call_method(
                    Some(sender.as_str()),
                    AGENT_PATH,
                    Some(AGENT_INTERFACE),
                    "GetSecrets",
                    &body,
                )
                .await;
            *done.lock().unwrap() = Some(match reply {
                Ok(message) => Ok(message
                    .body()
                    .deserialize::<Dict>()
                    .is_ok_and(|reply| reply.values().any(|section| !section.is_empty()))),
                Err(zbus::Error::MethodError(name, _, _)) => Err(name.rsplit('.').next().unwrap_or("").to_owned()),
                Err(other) => Err(other.to_string()),
            });
        });
        AgentCall { outcome }
    }

    /// `CancelGetSecrets` for the profile named `profile`, as NetworkManager sends it.
    pub fn cancel_agent(&self, profile: &str, setting: &str) {
        let (name, setting, shared) = (profile.to_owned(), setting.to_owned(), self.inner.clone());
        self.service.run(async move {
            let path = {
                let world = shared.w();
                world
                    .profiles
                    .values()
                    .find(|candidate| candidate.name() == name)
                    .map_or_else(|| objects::profile_path(999), |found| objects::profile_path(found.id))
            };
            let sender = shared.w().agents.first().map(|agent| agent.sender.clone());
            if let Some(sender) = sender {
                let _ = shared
                    .conn()
                    .call_method(
                        Some(sender.as_str()),
                        AGENT_PATH,
                        Some(AGENT_INTERFACE),
                        "CancelGetSecrets",
                        &(zbus::zvariant::ObjectPath::try_from(path.as_str()).unwrap(), setting),
                    )
                    .await;
            }
        });
    }

    /// The identifiers of the agents registered now.
    pub fn agents(&self) -> Vec<String> {
        self.inner
            .w()
            .agents
            .iter()
            .map(|agent| agent.identifier.clone())
            .collect()
    }

    // -- Devices ------------------------------------------------------------------------------

    /// An Ethernet device with its cable plugged in.
    pub fn add_ethernet(&self, iface: &str) -> DeviceId {
        self.add_device(iface, Kind::Ethernet, 0)
    }

    /// A Wi-Fi device with `caps` (`NM_WIFI_DEVICE_CAP_*`, [`WIFI_CAPS`]).
    pub fn add_wifi(&self, iface: &str, caps: u32) -> DeviceId {
        self.add_device(iface, Kind::Wifi, caps)
    }

    fn add_device(&self, iface: &str, kind: Kind, caps: u32) -> DeviceId {
        let iface = iface.to_owned();
        let id = self.run(move |s| {
            Box::pin(async move {
                let id = {
                    let mut world = s.w();
                    let id = world.id();
                    let state = match kind {
                        Kind::Ethernet => device_state::DISCONNECTED,
                        Kind::Wifi if world.wifi_enabled => device_state::DISCONNECTED,
                        Kind::Wifi => device_state::UNAVAILABLE,
                    };
                    world.devices.insert(
                        id,
                        world::Device {
                            id,
                            hw: format!("02:00:00:00:00:{id:02X}"),
                            iface,
                            kind,
                            state,
                            reason: reason::NONE,
                            carrier: true,
                            speed: 1000,
                            caps,
                            active: None,
                            ip4: None,
                            ip6: None,
                            last_scan: -1,
                            active_ap: None,
                            bitrate: 0,
                            managed: true,
                            last_request: None,
                        },
                    );
                    id
                };
                s.reconcile().await;
                s.manager_changed(&["Devices", "AllDevices"]).await;
                id
            })
        });
        DeviceId(id)
    }

    /// The device's `NMDeviceState`.
    pub fn device_state(&self, device: DeviceId) -> u32 {
        self.inner.w().devices.get(&device.0).map_or(0, |device| device.state)
    }

    /// Waits until the device is in `state`.
    pub fn wait_device_state(&self, device: DeviceId, state: u32) {
        wait_until(&format!("device {} to reach state {state}", device.0), PATIENCE, || {
            (self.device_state(device) == state).then_some(())
        });
    }

    /// Plugs or unplugs an Ethernet cable.
    pub fn set_carrier(&self, device: DeviceId, carrier: bool) {
        self.run(move |s| Box::pin(async move { activation::set_carrier(&s, device.0, carrier).await }));
    }

    /// The Ethernet link speed, Mbit/s.
    pub fn set_speed(&self, device: DeviceId, mbps: u32) {
        self.run(move |s| {
            Box::pin(async move {
                if let Some(device) = s.w().devices.get_mut(&device.0) {
                    device.speed = mbps;
                }
                s.wired_changed(device.0, &["Speed"]).await;
            })
        });
    }

    /// Sets the Wi-Fi radio: `enabled` is `WirelessEnabled`, `hardware` the hardware switch. With
    /// the hardware switch off the radio is off too.
    pub fn set_wifi_radio(&self, enabled: bool, hardware: bool) {
        self.run(move |s| {
            Box::pin(async move {
                s.w().wifi_hardware = hardware;
                s.manager_changed(&["WirelessHardwareEnabled"]).await;
                activation::set_wifi_enabled(&s, enabled && hardware).await;
            })
        });
    }

    /// Whether `WirelessEnabled` is on.
    pub fn wifi_enabled(&self) -> bool {
        self.inner.w().wifi_enabled
    }

    /// `Connectivity` (1 none, 2 portal, 3 limited, 4 full) and `ConnectivityCheckUri`.
    pub fn set_connectivity(&self, connectivity: u32, uri: &str) {
        let uri = uri.to_owned();
        self.run(move |s| {
            Box::pin(async move {
                {
                    let mut world = s.w();
                    world.connectivity = connectivity;
                    world.check_uri = uri;
                }
                s.manager_changed(&["Connectivity", "ConnectivityCheckUri"]).await;
            })
        });
    }

    // -- Access points ------------------------------------------------------------------------

    pub fn add_ap(&self, spec: ApSpec) -> ApId {
        let id = self.run(move |s| {
            Box::pin(async move {
                let id = activation::add_ap(&s, &spec);
                s.reconcile().await;
                s.wireless_changed(spec.device.0, &["AccessPoints"]).await;
                s.device_changed(spec.device.0, &["AvailableConnections"]).await;
                id
            })
        });
        ApId(id)
    }

    pub fn set_strength(&self, ap: ApId, strength: u8) {
        self.run(move |s| {
            Box::pin(async move {
                if let Some(entry) = s.w().aps.get_mut(&ap.0) {
                    entry.strength = strength;
                }
                s.ap_changed(ap.0, &["Strength"]).await;
            })
        });
    }

    pub fn remove_ap(&self, ap: ApId) {
        self.run(move |s| {
            Box::pin(async move {
                let device = s.w().aps.remove(&ap.0).map(|ap| ap.device);
                s.reconcile().await;
                if let Some(device) = device {
                    s.wireless_changed(device, &["AccessPoints"]).await;
                    s.device_changed(device, &["AvailableConnections"]).await;
                }
            })
        });
    }

    /// Makes the access point look `seconds` older (`LastSeen`): NetworkManager keeps stale
    /// access point objects around.
    pub fn age_ap(&self, ap: ApId, seconds: i32) {
        self.run(move |s| {
            Box::pin(async move {
                if let Some(entry) = s.w().aps.get_mut(&ap.0) {
                    entry.last_seen = boottime_seconds() - seconds;
                }
                s.ap_changed(ap.0, &["LastSeen"]).await;
            })
        });
    }

    /// The next scan that finishes applies `changes`, one list per scan, in order.
    pub fn script_scan(&self, changes: Vec<ApChange>) {
        self.inner.w().scripted_scans.push_back(changes);
    }

    /// How close together two accepted scans may be (10 s, NetworkManager's own limit).
    pub fn set_scan_throttle(&self, throttle: Duration) {
        self.inner.w().scan_throttle = throttle;
    }

    // -- Profiles -----------------------------------------------------------------------------

    pub fn add_profile(&self, spec: ProfileSpec) -> ProfileId {
        let (settings, psk) = spec.settings();
        let psk_key = match spec.key_mgmt.as_deref() {
            Some("wpa-psk" | "sae") => Some("psk"),
            _ => None,
        };
        let id = self.run(move |s| {
            Box::pin(async move {
                let id = activation::add_profile(&s, settings);
                if let (Some(psk), Some(key)) = (psk, psk_key) {
                    if let Some(profile) = s.w().profiles.get_mut(&id) {
                        profile.secrets.insert((SECURITY.to_owned(), key.to_owned()), psk);
                    }
                }
                s.reconcile().await;
                s.settings_changed().await;
                id
            })
        });
        ProfileId(id)
    }

    /// The profile with this `connection.id`.
    pub fn profile(&self, name: &str) -> Option<ProfileId> {
        self.inner
            .w()
            .profiles
            .values()
            .find(|profile| profile.name() == name)
            .map(|profile| ProfileId(profile.id))
    }

    /// The `connection.id`s of every saved profile.
    pub fn profile_names(&self) -> Vec<String> {
        self.inner.w().profiles.values().map(Profile::name).collect()
    }

    /// `connection.autoconnect` of the named profile.
    pub fn profile_autoconnect(&self, name: &str) -> Option<bool> {
        self.inner
            .w()
            .profiles
            .values()
            .find(|profile| profile.name() == name)
            .map(Profile::autoconnect)
    }

    /// A string of the named profile's settings (`("802-11-wireless-security", "key-mgmt")`).
    pub fn profile_string(&self, name: &str, setting: &str, key: &str) -> Option<String> {
        self.inner
            .w()
            .profiles
            .values()
            .find(|profile| profile.name() == name)
            .and_then(|profile| profile.string(setting, key))
    }

    /// A boolean of the named profile's settings.
    pub fn profile_bool(&self, name: &str, setting: &str, key: &str) -> Option<bool> {
        self.inner
            .w()
            .profiles
            .values()
            .find(|profile| profile.name() == name)
            .map(|profile| profile.boolean(setting, key, false))
    }

    /// Whether the named profile holds a stored password.
    pub fn profile_has_secret(&self, name: &str) -> bool {
        self.inner
            .w()
            .profiles
            .values()
            .find(|profile| profile.name() == name)
            .is_some_and(|profile| !profile.secrets.is_empty())
    }

    /// Whether the named profile's stored password is `expected`. The password itself is never
    /// handed out, so that a test failure cannot print it.
    pub fn profile_secret_is(&self, name: &str, expected: &str) -> bool {
        self.inner
            .w()
            .profiles
            .values()
            .find(|profile| profile.name() == name)
            .is_some_and(|profile| profile.secrets.values().any(|secret| secret == expected))
    }

    /// Whether a password was ever put into a profile or an update the fake saw: no `calls()` line
    /// carries one, so this is how a test says "the PSK reached NetworkManager".
    pub fn any_profile_secret_is(&self, expected: &str) -> bool {
        self.inner
            .w()
            .profiles
            .values()
            .any(|profile| profile.secrets.values().any(|secret| secret == expected))
    }

    /// Whether `Update` keeps a system-owned secret the update omits (the default), or drops it.
    pub fn keep_secrets_on_update(&self, keep: bool) {
        self.inner.w().keep_secrets = keep;
    }

    /// Whether the activation of profile `name` is blocked from autoconnecting (the user
    /// disconnected it).
    pub fn is_blocked(&self, name: &str) -> bool {
        let world = self.inner.w();
        world
            .profiles
            .values()
            .find(|profile| profile.name() == name)
            .is_some_and(|profile| world.blocked.contains(&profile.id))
    }

    /// The next call of `method` (`ActivateConnection`, `AddAndActivateConnection`, `Delete`,
    /// `Update`, `Disconnect`, `SetWirelessEnabled`, `RequestScan`, `GetSecrets`, ...) is refused
    /// with `PermissionDenied`, as polkit would.
    pub fn deny_next(&self, method: &str) {
        self.inner.w().deny.insert(method.to_owned());
    }

    // -- Activation ---------------------------------------------------------------------------

    /// The password the network `ssid` accepts; none set means any password does.
    pub fn set_expected_psk(&self, ssid: &str, psk: &str) {
        self.inner
            .w()
            .expected_psk
            .insert(ssid.as_bytes().to_vec(), psk.to_owned());
    }

    /// The next activation fails in `Config` with this state reason.
    pub fn fail_next_activation(&self, reason: u32) {
        self.inner.w().fail_next = Some(reason);
    }

    /// How long each step of an activation takes (15 ms by default).
    pub fn set_step(&self, step: Duration) {
        self.inner.w().step = step;
    }

    /// The agent registrations are refused, as NetworkManager does for a process outside a
    /// logind session.
    pub fn refuse_agents(&self, refuse: bool) {
        self.inner.w().refuse_agents = refuse;
    }

    /// The active connections now.
    pub fn active_connections(&self) -> Vec<ActiveSummary> {
        let world = self.inner.w();
        world
            .actives
            .values()
            .map(|active| ActiveSummary {
                profile: world
                    .profiles
                    .get(&active.profile)
                    .map(Profile::name)
                    .unwrap_or_default(),
                iface: world
                    .devices
                    .get(&active.device)
                    .map(|device| device.iface.clone())
                    .unwrap_or_default(),
                state: active.state,
            })
            .collect()
    }

    /// Waits until the profile `name` is an active connection in `state`.
    pub fn wait_active(&self, name: &str, state: u32) {
        wait_until(&format!("{name} to be active in state {state}"), PATIENCE, || {
            self.active_connections()
                .iter()
                .any(|active| active.profile == name && active.state == state)
                .then_some(())
        });
    }

    /// NetworkManager's own autoconnect, once: every idle device activates its best profile.
    pub fn autoconnect_now(&self) {
        self.run(move |s| Box::pin(async move { activation::kick_autoconnect(&s).await }));
    }

    // -- A restart ----------------------------------------------------------------------------

    /// The daemon stops: its name is released, the agents are forgotten, the connections go.
    pub fn stop(&self) {
        self.run(move |s| {
            Box::pin(async move {
                {
                    let mut world = s.w();
                    world.running = false;
                    world.generation += 1;
                    world.agents.clear();
                    world.actives.clear();
                    world.ips.clear();
                    for device in world.devices.values_mut() {
                        device.active = None;
                        device.ip4 = None;
                        device.ip6 = None;
                        device.active_ap = None;
                        device.state = if device.kind == Kind::Ethernet && !device.carrier {
                            device_state::UNAVAILABLE
                        } else {
                            device_state::DISCONNECTED
                        };
                    }
                }
                let _ = s.conn().release_name(NAME).await;
                s.reconcile().await;
            })
        });
    }

    /// The daemon starts again: it takes its name back and autoconnects.
    pub fn start_again(&self) {
        self.run(move |s| {
            Box::pin(async move {
                s.w().running = true;
                let _ = s.conn().request_name(NAME).await;
                activation::kick_autoconnect(&s).await;
            })
        });
    }

    /// Keeps the raw interface of a value around for tests that decode a reply by hand.
    pub fn value(text: &str) -> OwnedValue {
        owned(text)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_real_system_bus_is_refused() {
        assert!(guard("unix:path=/run/dbus/system_bus_socket").is_err());
        assert!(guard("unix:path=/var/run/dbus/system_bus_socket").is_err());
        assert!(guard("unix:path=/tmp/private-bus/socket").is_ok());
        assert!(FakeNetworkManager::try_start("unix:path=/run/dbus/system_bus_socket").is_err());
    }

    #[test]
    fn two_names_never_share_a_bssid() {
        let (a, b) = (
            ApSpec::new(DeviceId(1), "HomeNet", 50),
            ApSpec::new(DeviceId(1), "Cafe", 50),
        );
        assert_ne!(a.bssid, b.bssid);
        assert_eq!(a.bssid.len(), 17);
    }
}
