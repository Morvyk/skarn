//! The fake's activation state machine and the other slow things NetworkManager does by itself:
//! scans, autoconnect and cable and radio changes. Each step takes `World::step` of real time
//! (15 ms by default) so that a test sees the intermediate device states and stays fast.
//!
//! The wrong-password sequence is NetworkManager's: the device reaches `NeedAuth` with reason
//! `NoSecrets`, the registered secret agent is asked for the secret again (`GetSecrets` with
//! `REQUEST_NEW | ALLOW_INTERACTION`) and its answer is compared with the password the test
//! expects for the SSID (`set_expected_psk`); three wrong answers, or a refusal, end the activation
//! with the device `Failed` and the reason `NoSecrets`. The profile stays: NetworkManager does not
//! delete it, the client does.

use std::collections::HashMap;
use std::sync::Arc;

use zbus::object_server::SignalEmitter;
use zbus::zvariant::{ObjectPath, OwnedValue};

use super::objects::{AGENT_INTERFACE, AGENT_PATH, ActiveIface, Shared, active_path, ap_path, profile_path};
use super::world::{
    Active, Ap, ApChange, Dict, Kind, Profile, WIRED, WIRELESS, active_state, boottime_millis, boottime_seconds,
    device_state, fake_uuid, owned, reason, secret_flags, split_secrets, string_of, unix_seconds,
};

/// How many times an agent is asked after a wrong password before the activation fails.
const MAX_ASKS: u32 = 3;

/// A profile NetworkManager makes up for `ActivateConnection("/", device)`.
pub(super) fn default_profile(s: &Shared, device: u32) -> u32 {
    let mut world = s.w();
    let iface = world
        .devices
        .get(&device)
        .map(|device| device.iface.clone())
        .unwrap_or_default();
    let id = world.id();
    let settings = Dict::from([(
        "connection".to_owned(),
        HashMap::from([
            ("id".to_owned(), owned(format!("Wired connection {id}"))),
            ("uuid".to_owned(), owned(fake_uuid())),
            ("type".to_owned(), owned(WIRED)),
            ("interface-name".to_owned(), owned(iface)),
        ]),
    )]);
    world.profiles.insert(
        id,
        Profile {
            id,
            settings,
            secrets: Default::default(),
            unsaved: false,
        },
    );
    id
}

/// Stores a profile from a settings dictionary: the secrets move out, a missing UUID is made up.
pub(super) fn add_profile(s: &Shared, settings: Dict) -> u32 {
    let (mut settings, secrets) = split_secrets(settings);
    let connection = settings.entry("connection".to_owned()).or_default();
    if !connection.contains_key("uuid") {
        connection.insert("uuid".to_owned(), owned(fake_uuid()));
    }
    let mut world = s.w();
    let id = world.id();
    world.profiles.insert(
        id,
        Profile {
            id,
            settings,
            secrets,
            unsaved: false,
        },
    );
    id
}

/// Starts activating `profile` on `device`; the device's current connection, if any, goes first.
/// Returns the active connection's id.
pub(super) async fn begin(
    s: &Shared,
    profile: u32,
    device: u32,
    ap: Option<u32>,
    user_requested: bool,
) -> Result<u32, String> {
    let current = s.w().devices.get(&device).and_then(|device| device.active);
    if let Some(current) = current {
        deactivate(s, current, reason::NONE).await;
    }
    let (id, generation) = {
        let mut world = s.w();
        let id = world.id();
        let ok = world.profiles.contains_key(&profile) && world.devices.contains_key(&device);
        if !ok {
            return Err("unknown profile or device".into());
        }
        world.blocked.remove(&profile);
        world.actives.insert(
            id,
            Active {
                id,
                profile,
                device,
                ap,
                state: active_state::ACTIVATING,
                specific: ap.map_or("/".to_owned(), ap_path),
                ip4: None,
                ip6: None,
                cancel: Arc::new(tokio::sync::Notify::new()),
                user_requested,
            },
        );
        if let Some(device) = world.devices.get_mut(&device) {
            device.active = Some(id);
        }
        (id, world.generation)
    };
    s.reconcile().await;
    s.connections_changed().await;
    s.device_changed(device, &["ActiveConnection"]).await;
    let shared = s.clone();
    tokio::spawn(async move { run(shared, id, generation).await });
    Ok(id)
}

/// Whether the activation `id` is still going on (and the fake was not stopped meanwhile).
fn going(s: &Shared, id: u32, generation: u64) -> bool {
    let world = s.w();
    world.generation == generation
        && world
            .actives
            .get(&id)
            .is_some_and(|active| active.state == active_state::ACTIVATING)
}

async fn pause(s: &Shared) {
    let step = s.w().step;
    tokio::time::sleep(step).await;
}

async fn run(s: Shared, id: u32, generation: u64) {
    let Some((device, profile_id, ap, user)) = s
        .w()
        .actives
        .get(&id)
        .map(|active| (active.device, active.profile, active.ap, active.user_requested))
    else {
        return;
    };
    let Some(kind) = s.w().devices.get(&device).map(|device| device.kind) else {
        return;
    };
    s.device_state(device, device_state::PREPARE, reason::NONE).await;
    pause(&s).await;
    if !going(&s, id, generation) {
        return;
    }
    s.device_state(device, device_state::CONFIG, reason::NONE).await;
    pause(&s).await;
    if !going(&s, id, generation) {
        return;
    }
    let failure = s.w().fail_next.take();
    if let Some(reason) = failure {
        fail(&s, id, device, reason).await;
        return;
    }

    if kind == Kind::Wifi {
        let (ssid, hidden, secured) = {
            let world = s.w();
            let Some(profile) = world.profiles.get(&profile_id) else {
                return;
            };
            let secured = profile.password_key().is_some();
            (profile.ssid(), profile.boolean(WIRELESS, "hidden", false), secured)
        };
        let visible = {
            let world = s.w();
            world
                .visible_aps(device)
                .iter()
                .any(|ap| world.aps.get(ap).is_some_and(|ap| ap.ssid == ssid))
        };
        if !visible && !hidden {
            fail(&s, id, device, reason::SSID_NOT_FOUND).await;
            return;
        }
        if secured && !secrets(&s, id, device, profile_id, &ssid, user, generation).await {
            return;
        }
    }

    s.device_state(device, device_state::IP_CONFIG, reason::NONE).await;
    pause(&s).await;
    if !going(&s, id, generation) {
        return;
    }
    {
        let mut world = s.w();
        let (ip4, ip6) = (world.ip_for(device, false), world.ip_for(device, true));
        if let Some(active) = world.actives.get_mut(&id) {
            active.ip4 = Some(ip4);
            active.ip6 = Some(ip6);
            active.state = active_state::ACTIVATED;
        }
        let ap = ap.or_else(|| {
            let ssid = world.profiles.get(&profile_id).map(Profile::ssid).unwrap_or_default();
            world
                .aps
                .values()
                .filter(|ap| ap.device == device && ap.ssid == ssid && kind == Kind::Wifi)
                .max_by_key(|ap| ap.strength)
                .map(|ap| ap.id)
        });
        if let Some(device) = world.devices.get_mut(&device) {
            device.ip4 = Some(ip4);
            device.ip6 = Some(ip6);
            device.active_ap = ap.filter(|_| kind == Kind::Wifi);
            device.bitrate = 866_000;
        }
        if let Some(profile) = world.profiles.get_mut(&profile_id) {
            profile
                .settings
                .entry("connection".to_owned())
                .or_default()
                .insert("timestamp".to_owned(), owned(unix_seconds()));
        }
    }
    s.reconcile().await;
    s.device_state(device, device_state::ACTIVATED, reason::NONE).await;
    s.device_changed(device, &["Ip4Config", "Ip6Config"]).await;
    s.wireless_changed(device, &["ActiveAccessPoint", "Bitrate"]).await;
    s.active_changed(id, &["State", "Ip4Config", "Ip6Config"]).await;
    if let Ok(emitter) = SignalEmitter::new(s.conn(), active_path(id)) {
        let _ = ActiveIface::state_changed_signal(&emitter, active_state::ACTIVATED, reason::NONE).await;
    }
    s.profile_updated(profile_id).await;
    s.connections_changed().await;
}

/// The secrets part of a Wi-Fi activation. `true` when a password that the network accepts was
/// found; `false` when the activation ended (failed or cancelled) and the caller must stop.
async fn secrets(s: &Shared, id: u32, device: u32, profile: u32, ssid: &[u8], user: bool, generation: u64) -> bool {
    let key = {
        let world = s.w();
        world.profiles.get(&profile).and_then(Profile::password_key)
    };
    let Some((setting, key)) = key else {
        return true;
    };
    let mut current = s
        .w()
        .profiles
        .get(&profile)
        .and_then(|profile| profile.secret(setting, key).cloned());
    let expected = s.w().expected_psk.get(ssid).cloned();
    let started_with_secret = current.is_some();
    let (mut asked, mut request_new) = (0, started_with_secret);
    loop {
        let accepted = current
            .as_ref()
            .is_some_and(|secret| expected.as_ref().is_none_or(|expected| expected == secret));
        if accepted {
            return true;
        }
        // Either no secret at all, or the one NetworkManager tried did not work.
        s.device_state(device, device_state::NEED_AUTH, reason::NO_SECRETS)
            .await;
        pause(s).await;
        if !going(s, id, generation) {
            return false;
        }
        if asked >= MAX_ASKS + u32::from(!started_with_secret) {
            fail(s, id, device, reason::NO_SECRETS).await;
            return false;
        }
        asked += 1;
        let mut flags = secret_flags::ALLOW_INTERACTION;
        if request_new {
            flags |= secret_flags::REQUEST_NEW;
        }
        if user {
            flags |= secret_flags::USER_REQUESTED;
        }
        match ask_agents(s, id, profile, setting, key, flags).await {
            Asked::Secret(secret) => {
                if let Some(profile) = s.w().profiles.get_mut(&profile) {
                    profile
                        .secrets
                        .insert((setting.to_owned(), key.to_owned()), secret.clone());
                }
                current = Some(secret);
                request_new = true;
                s.device_state(device, device_state::CONFIG, reason::NONE).await;
                pause(s).await;
                if !going(s, id, generation) {
                    return false;
                }
            }
            Asked::Cancelled => return false,
            Asked::Refused => {
                fail(s, id, device, reason::NO_SECRETS).await;
                return false;
            }
        }
    }
}

enum Asked {
    Secret(String),
    /// The activation was cancelled while the agent was thinking.
    Cancelled,
    /// No agent gave a secret.
    Refused,
}

/// Asks the registered agents in order until one gives the secret; `UserCanceled` ends it.
async fn ask_agents(s: &Shared, id: u32, profile: u32, setting: &str, key: &str, flags: u32) -> Asked {
    let (agents, dict, name, cancel) = {
        let world = s.w();
        let Some(profile) = world.profiles.get(&profile) else {
            return Asked::Refused;
        };
        let cancel = world.actives.get(&id).map(|active| active.cancel.clone());
        let dict: Dict = profile
            .settings
            .iter()
            .map(|(setting, section)| {
                (
                    setting.clone(),
                    section
                        .iter()
                        .filter_map(|(key, value)| Some((key.clone(), value.try_clone().ok()?)))
                        .collect(),
                )
            })
            .collect();
        (world.agents.clone(), dict, profile.name(), cancel)
    };
    let Some(cancel) = cancel else {
        return Asked::Cancelled;
    };
    let path = profile_path(profile);
    for agent in agents {
        s.calls.push(format!("AgentGetSecrets {name} {setting} flags={flags}"));
        let body = (
            dict.clone(),
            ObjectPath::try_from(path.as_str()).unwrap(),
            setting.to_owned(),
            Vec::<String>::new(),
            flags,
        );
        let call = s.conn().call_method(
            Some(agent.sender.as_str()),
            AGENT_PATH,
            Some(AGENT_INTERFACE),
            "GetSecrets",
            &body,
        );
        tokio::select! {
            reply = call => match reply {
                Ok(message) => {
                    let secret = message
                        .body()
                        .deserialize::<HashMap<String, HashMap<String, OwnedValue>>>()
                        .ok()
                        .and_then(|reply| reply.get(setting)?.get(key).and_then(string_of));
                    if let Some(secret) = secret {
                        return Asked::Secret(secret);
                    }
                }
                Err(zbus::Error::MethodError(error, _, _)) if error.as_str().ends_with(".UserCanceled") => {
                    s.calls.push("AgentReply UserCanceled");
                    return Asked::Refused;
                }
                Err(zbus::Error::MethodError(error, _, _)) => {
                    s.calls.push(format!("AgentReply {}", error.rsplit('.').next().unwrap_or("")));
                }
                Err(_) => {
                    s.w().agents.retain(|other| other.sender != agent.sender);
                }
            },
            () = cancel.notified() => {
                s.calls.push(format!("AgentCancel {name} {setting}"));
                // Not awaited: NetworkManager does not wait for the agent to acknowledge.
                let connection = s.conn().clone();
                let (sender, path, setting) = (agent.sender.clone(), path.clone(), setting.to_owned());
                tokio::spawn(async move {
                    let _ = connection
                        .call_method(
                            Some(sender.as_str()),
                            AGENT_PATH,
                            Some(AGENT_INTERFACE),
                            "CancelGetSecrets",
                            &(ObjectPath::try_from(path.as_str()).unwrap(), setting),
                        )
                        .await;
                });
                return Asked::Cancelled;
            }
        }
    }
    Asked::Refused
}

/// The activation failed: the device is `Failed` with `reason`, the active connection is gone, and
/// the device falls back to `Disconnected`.
async fn fail(s: &Shared, id: u32, device: u32, reason_: u32) {
    s.device_state(device, device_state::FAILED, reason_).await;
    finish_active(s, id, device, reason_).await;
    pause(s).await;
    let idle = s.w().devices.get(&device).is_some_and(|device| device.active.is_none());
    if idle {
        s.device_state(device, device_state::DISCONNECTED, reason::NONE).await;
    }
}

/// Marks the active connection deactivated and removes it, with its IP configurations.
async fn finish_active(s: &Shared, id: u32, device: u32, reason_: u32) {
    let exists = {
        let mut world = s.w();
        match world.actives.get_mut(&id) {
            Some(active) => {
                active.state = active_state::DEACTIVATED;
                true
            }
            None => false,
        }
    };
    if !exists {
        return;
    }
    s.active_changed(id, &["State"]).await;
    if let Ok(emitter) = SignalEmitter::new(s.conn(), active_path(id)) {
        let _ = ActiveIface::state_changed_signal(&emitter, active_state::DEACTIVATED, reason_).await;
    }
    {
        let mut world = s.w();
        if let Some(active) = world.actives.remove(&id) {
            active.cancel.notify_waiters();
            for ip in [active.ip4, active.ip6].into_iter().flatten() {
                world.ips.remove(&ip);
            }
        }
        if let Some(device) = world.devices.get_mut(&device) {
            if device.active == Some(id) {
                device.active = None;
                device.ip4 = None;
                device.ip6 = None;
                device.active_ap = None;
            }
        }
    }
    s.reconcile().await;
    s.device_changed(device, &["ActiveConnection", "Ip4Config", "Ip6Config"])
        .await;
    s.wireless_changed(device, &["ActiveAccessPoint", "Bitrate"]).await;
    s.connections_changed().await;
}

/// Deactivates a connection: `Deactivating`, then `Disconnected`, both with `reason_`.
pub(super) async fn deactivate(s: &Shared, id: u32, reason_: u32) {
    let (device, cancel) = {
        let mut world = s.w();
        let Some(active) = world.actives.get_mut(&id) else {
            return;
        };
        active.state = active_state::DEACTIVATING;
        active.cancel.notify_waiters();
        (active.device, active.cancel.clone())
    };
    drop(cancel);
    s.active_changed(id, &["State"]).await;
    if let Ok(emitter) = SignalEmitter::new(s.conn(), active_path(id)) {
        let _ = ActiveIface::state_changed_signal(&emitter, active_state::DEACTIVATING, reason_).await;
    }
    s.device_state(device, device_state::DEACTIVATING, reason_).await;
    pause(s).await;
    finish_active(s, id, device, reason_).await;
    let idle = s.w().devices.get(&device).is_some_and(|device| device.active.is_none());
    if idle {
        let carrier = s
            .w()
            .devices
            .get(&device)
            .is_some_and(|device| device.kind == Kind::Wifi || device.carrier);
        if carrier {
            s.device_state(device, device_state::DISCONNECTED, reason_).await;
        }
    }
}

/// A scan finished: `LastScan` moves, the next scripted changes appear, every access point is
/// seen again.
pub(super) async fn finish_scan(s: &Shared, device: u32) {
    let changes = {
        let mut world = s.w();
        if let Some(dev) = world.devices.get_mut(&device) {
            dev.last_scan = boottime_millis();
        }
        let seen = boottime_seconds();
        for ap in world.aps.values_mut().filter(|ap| ap.device == device) {
            ap.last_seen = seen;
        }
        world.scripted_scans.pop_front().unwrap_or_default()
    };
    apply_changes(s, changes).await;
    s.wireless_changed(device, &["LastScan", "AccessPoints"]).await;
}

/// Adds and removes access points as a scan would.
pub(super) async fn apply_changes(s: &Shared, changes: Vec<ApChange>) {
    let mut devices = Vec::new();
    for change in changes {
        match change {
            ApChange::Appear(spec) => {
                devices.push(spec.device.0);
                add_ap(s, &spec);
            }
            ApChange::Vanish { device, ssid } => {
                devices.push(device.0);
                s.w().aps.retain(|_, ap| !(ap.device == device.0 && ap.ssid == ssid));
            }
        }
    }
    s.reconcile().await;
    for device in devices {
        s.wireless_changed(device, &["AccessPoints"]).await;
        s.device_changed(device, &["AvailableConnections"]).await;
    }
}

pub(super) fn add_ap(s: &Shared, spec: &super::ApSpec) -> u32 {
    let mut world = s.w();
    let id = world.id();
    world.aps.insert(
        id,
        Ap {
            id,
            device: spec.device.0,
            ssid: spec.ssid.clone(),
            bssid: spec.bssid.clone(),
            flags: spec.flags,
            wpa: spec.wpa,
            rsn: spec.rsn,
            strength: spec.strength,
            freq: spec.freq,
            last_seen: boottime_seconds(),
        },
    );
    id
}

/// Wi-Fi radio on or off (`WirelessEnabled`): the devices become unavailable and lose their
/// access points, or come back and autoconnect.
pub(super) async fn set_wifi_enabled(s: &Shared, enabled: bool) {
    let changed = {
        let mut world = s.w();
        let changed = world.wifi_enabled != enabled;
        world.wifi_enabled = enabled;
        changed
    };
    if !changed {
        return;
    }
    let wifi: Vec<u32> = s
        .w()
        .devices
        .values()
        .filter(|device| device.kind == Kind::Wifi)
        .map(|device| device.id)
        .collect();
    for device in &wifi {
        if !enabled {
            let active = s.w().devices.get(device).and_then(|device| device.active);
            if let Some(active) = active {
                deactivate(s, active, reason::NONE).await;
            }
            s.device_state(*device, device_state::UNAVAILABLE, reason::NONE).await;
        } else {
            s.device_state(*device, device_state::DISCONNECTED, reason::NONE).await;
        }
    }
    s.reconcile().await;
    s.manager_changed(&["WirelessEnabled"]).await;
    for device in wifi {
        s.wireless_changed(device, &["AccessPoints"]).await;
        s.device_changed(device, &["AvailableConnections"]).await;
    }
    if enabled {
        kick_autoconnect(s).await;
    }
}

/// NetworkManager's own autoconnect: every idle device that has a profile to use activates the
/// best one (highest priority, then most recently used). Profiles with `autoconnect = false`,
/// and ones the user disconnected by hand, stay down.
pub(super) async fn kick_autoconnect(s: &Shared) {
    let plan: Vec<(u32, u32, Option<u32>)> = {
        let world = s.w();
        let mut plan = Vec::new();
        for device in world.devices.values() {
            if device.state != device_state::DISCONNECTED || device.active.is_some() {
                continue;
            }
            let mut candidates: Vec<&Profile> = world
                .available(device.id)
                .into_iter()
                .filter_map(|id| world.profiles.get(&id))
                .filter(|profile| profile.autoconnect() && !world.blocked.contains(&profile.id))
                .collect();
            candidates.sort_by_key(|profile| {
                (
                    std::cmp::Reverse(profile.priority()),
                    std::cmp::Reverse(profile.timestamp()),
                )
            });
            if let Some(profile) = candidates.first() {
                let ap = world
                    .aps
                    .values()
                    .filter(|ap| ap.device == device.id && ap.ssid == profile.ssid() && device.kind == Kind::Wifi)
                    .max_by_key(|ap| ap.strength)
                    .map(|ap| ap.id);
                plan.push((profile.id, device.id, ap));
            }
        }
        plan
    };
    for (profile, device, ap) in plan {
        let _ = begin(s, profile, device, ap, false).await;
    }
}

/// The cable of an Ethernet device is plugged or unplugged.
pub(super) async fn set_carrier(s: &Shared, device: u32, carrier: bool) {
    {
        let mut world = s.w();
        let Some(dev) = world.devices.get_mut(&device) else {
            return;
        };
        dev.carrier = carrier;
    }
    s.wired_changed(device, &["Carrier", "Speed"]).await;
    if carrier {
        s.device_state(device, device_state::DISCONNECTED, reason::CARRIER)
            .await;
        s.device_changed(device, &["AvailableConnections"]).await;
        kick_autoconnect(s).await;
    } else {
        let active = s.w().devices.get(&device).and_then(|device| device.active);
        if let Some(active) = active {
            // The link vanished under the connection: no `Deactivating`, straight to `Unavailable`.
            s.device_state(device, device_state::UNAVAILABLE, reason::CARRIER).await;
            finish_active(s, active, device, reason::CARRIER).await;
        } else {
            s.device_state(device, device_state::UNAVAILABLE, reason::CARRIER).await;
        }
        s.device_changed(device, &["AvailableConnections"]).await;
    }
}
