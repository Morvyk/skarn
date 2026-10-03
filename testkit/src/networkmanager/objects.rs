//! The D-Bus objects of the fake NetworkManager. Each is a thin skin over [`World`]: the property
//! getters read it and the methods change it (and the activation task of [`super::activation`]
//! does the slow part). Property names are the real ones (zbus would otherwise PascalCase them),
//! and the errors are enums with NetworkManager's prefixes, so the helper sees real error names.
//!
//! The interface XML is written here by hand from the documented names and types, not copied from
//! NetworkManager's GPL files.

use std::collections::{BTreeSet, HashMap};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};

use tokio::sync::Mutex as AsyncMutex;
use zbus::object_server::SignalEmitter;
use zbus::zvariant::{ObjectPath, OwnedObjectPath, OwnedValue};
use zbus::{Connection, interface};

use super::activation;
use super::world::{
    Active, Agent, Dict, Kind, Profile, World, boottime_millis, device_state, owned, split_secrets, string_of,
};
use crate::Calls;

pub const NM_PATH: &str = "/org/freedesktop/NetworkManager";
pub const AGENT_MANAGER_PATH: &str = "/org/freedesktop/NetworkManager/AgentManager";
pub const SETTINGS_PATH: &str = "/org/freedesktop/NetworkManager/Settings";
pub const AGENT_INTERFACE: &str = "org.freedesktop.NetworkManager.SecretAgent";
pub const AGENT_PATH: &str = "/org/freedesktop/NetworkManager/SecretAgent";

pub fn device_path(id: u32) -> String {
    format!("{NM_PATH}/Devices/{id}")
}
pub fn ap_path(id: u32) -> String {
    format!("{NM_PATH}/AccessPoint/{id}")
}
pub fn profile_path(id: u32) -> String {
    format!("{SETTINGS_PATH}/{id}")
}
pub fn active_path(id: u32) -> String {
    format!("{NM_PATH}/ActiveConnection/{id}")
}
pub fn ip4_path(id: u32) -> String {
    format!("{NM_PATH}/IP4Config/{id}")
}
pub fn ip6_path(id: u32) -> String {
    format!("{NM_PATH}/IP6Config/{id}")
}

fn op(path: impl AsRef<str>) -> OwnedObjectPath {
    OwnedObjectPath::try_from(path.as_ref().to_owned()).expect("a valid object path")
}

fn ops(paths: impl IntoIterator<Item = String>) -> Vec<OwnedObjectPath> {
    paths.into_iter().map(op).collect()
}

fn none() -> OwnedObjectPath {
    op("/")
}

/// The id at the end of one of our object paths.
pub(super) fn id_of(path: &str) -> Option<u32> {
    path.rsplit('/').next()?.parse().ok()
}

// ---------------------------------------------------------------------------------------------
// Errors
// ---------------------------------------------------------------------------------------------

#[derive(Debug, zbus::DBusError)]
#[zbus(prefix = "org.freedesktop.NetworkManager")]
pub enum ManagerError {
    #[zbus(error)]
    ZBus(zbus::Error),
    PermissionDenied(String),
    UnknownConnection(String),
    UnknownDevice(String),
    ConnectionNotActive(String),
    ConnectionAlreadyActive(String),
    UnmanagedDevice(String),
}

#[derive(Debug, zbus::DBusError)]
#[zbus(prefix = "org.freedesktop.NetworkManager.Settings")]
pub enum SettingsError {
    #[zbus(error)]
    ZBus(zbus::Error),
    PermissionDenied(String),
    InvalidConnection(String),
}

#[derive(Debug, zbus::DBusError)]
#[zbus(prefix = "org.freedesktop.NetworkManager.Device")]
pub enum DeviceError {
    #[zbus(error)]
    ZBus(zbus::Error),
    NotAllowed(String),
    NotActive(String),
}

#[derive(Debug, zbus::DBusError)]
#[zbus(prefix = "org.freedesktop.NetworkManager.AgentManager")]
pub enum AgentManagerError {
    #[zbus(error)]
    ZBus(zbus::Error),
    PermissionDenied(String),
    InvalidIdentifier(String),
    NotRegistered(String),
}

// ---------------------------------------------------------------------------------------------
// The shared state
// ---------------------------------------------------------------------------------------------

/// What every object of the fake holds.
pub(super) struct Inner {
    pub world: Mutex<World>,
    pub calls: Calls,
    pub connection: OnceLock<Connection>,
    /// The object paths served now, so that a change of the world adds and removes exactly the
    /// difference.
    exported: AsyncMutex<BTreeSet<String>>,
}

pub(super) type Shared = Arc<Inner>;

impl Inner {
    pub fn new(calls: Calls) -> Shared {
        Arc::new(Inner {
            world: Mutex::new(World::new()),
            calls,
            connection: OnceLock::new(),
            exported: AsyncMutex::new(BTreeSet::new()),
        })
    }

    pub fn w(&self) -> MutexGuard<'_, World> {
        self.world.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub fn conn(&self) -> &Connection {
        self.connection.get().expect("the fake is connected")
    }

    /// Whether the next call of `method` is refused (and consumes the refusal).
    pub fn denied(&self, method: &str) -> bool {
        self.w().deny.remove(method)
    }

    /// Serves exactly the objects the world describes: adds the new, removes the gone.
    pub async fn reconcile(self: &Arc<Self>) {
        let wanted = {
            let world = self.w();
            let mut wanted: Vec<(String, Kind2)> = Vec::new();
            for device in world.devices.values() {
                wanted.push((device_path(device.id), Kind2::Device(device.id)));
            }
            for ap in world.aps.values() {
                if world.wifi_enabled {
                    wanted.push((ap_path(ap.id), Kind2::Ap(ap.id)));
                }
            }
            for profile in world.profiles.values() {
                wanted.push((profile_path(profile.id), Kind2::Profile(profile.id)));
            }
            for active in world.actives.values() {
                wanted.push((active_path(active.id), Kind2::Active(active.id)));
            }
            for ip in world.ips.values() {
                let path = if ip.v6 { ip6_path(ip.id) } else { ip4_path(ip.id) };
                wanted.push((path, Kind2::Ip(ip.id, ip.v6)));
            }
            wanted
        };
        let server = self.conn().object_server();
        let mut exported = self.exported.lock().await;
        let paths: BTreeSet<&String> = wanted.iter().map(|(path, _)| path).collect();
        let gone: Vec<String> = exported.iter().filter(|path| !paths.contains(path)).cloned().collect();
        for path in gone {
            let _ = server.remove::<DeviceIface, _>(path.as_str()).await;
            let _ = server.remove::<WiredIface, _>(path.as_str()).await;
            let _ = server.remove::<WirelessIface, _>(path.as_str()).await;
            let _ = server.remove::<ApIface, _>(path.as_str()).await;
            let _ = server.remove::<ConnIface, _>(path.as_str()).await;
            let _ = server.remove::<ActiveIface, _>(path.as_str()).await;
            let _ = server.remove::<Ip4Iface, _>(path.as_str()).await;
            let _ = server.remove::<Ip6Iface, _>(path.as_str()).await;
            exported.remove(&path);
        }
        for (path, kind) in wanted {
            if exported.contains(&path) {
                continue;
            }
            let shared = self.clone();
            let result: zbus::Result<bool> = async {
                match kind {
                    Kind2::Device(id) => {
                        let device_kind = shared.w().devices.get(&id).map(|device| device.kind);
                        server.at(path.as_str(), DeviceIface { s: shared.clone(), id }).await?;
                        match device_kind {
                            Some(Kind::Ethernet) => {
                                server.at(path.as_str(), WiredIface { s: shared.clone(), id }).await
                            }
                            _ => server.at(path.as_str(), WirelessIface { s: shared.clone(), id }).await,
                        }
                    }
                    Kind2::Ap(id) => server.at(path.as_str(), ApIface { s: shared.clone(), id }).await,
                    Kind2::Profile(id) => server.at(path.as_str(), ConnIface { s: shared.clone(), id }).await,
                    Kind2::Active(id) => server.at(path.as_str(), ActiveIface { s: shared.clone(), id }).await,
                    Kind2::Ip(id, false) => server.at(path.as_str(), Ip4Iface { s: shared.clone(), id }).await,
                    Kind2::Ip(id, true) => server.at(path.as_str(), Ip6Iface { s: shared.clone(), id }).await,
                }
            }
            .await;
            if result.is_ok() {
                exported.insert(path);
            }
        }
    }

    /// `PropertiesChanged` for properties of the manager.
    pub async fn manager_changed(&self, names: &[&str]) {
        let server = self.conn().object_server();
        if let Ok(iface) = server.interface::<_, ManagerIface>(NM_PATH).await {
            let guard = iface.get().await;
            guard.notify(iface.signal_emitter(), names).await;
        }
    }

    pub async fn device_changed(&self, id: u32, names: &[&str]) {
        let server = self.conn().object_server();
        if let Ok(iface) = server.interface::<_, DeviceIface>(device_path(id).as_str()).await {
            let guard = iface.get().await;
            guard.notify(iface.signal_emitter(), names).await;
        }
    }

    pub async fn wired_changed(&self, id: u32, names: &[&str]) {
        let server = self.conn().object_server();
        if let Ok(iface) = server.interface::<_, WiredIface>(device_path(id).as_str()).await {
            let guard = iface.get().await;
            guard.notify(iface.signal_emitter(), names).await;
        }
    }

    pub async fn wireless_changed(&self, id: u32, names: &[&str]) {
        let server = self.conn().object_server();
        if let Ok(iface) = server.interface::<_, WirelessIface>(device_path(id).as_str()).await {
            let guard = iface.get().await;
            guard.notify(iface.signal_emitter(), names).await;
        }
    }

    pub async fn ap_changed(&self, id: u32, names: &[&str]) {
        let server = self.conn().object_server();
        if let Ok(iface) = server.interface::<_, ApIface>(ap_path(id).as_str()).await {
            let guard = iface.get().await;
            guard.notify(iface.signal_emitter(), names).await;
        }
    }

    pub async fn active_changed(&self, id: u32, names: &[&str]) {
        let server = self.conn().object_server();
        if let Ok(iface) = server.interface::<_, ActiveIface>(active_path(id).as_str()).await {
            let guard = iface.get().await;
            guard.notify(iface.signal_emitter(), names).await;
        }
    }

    /// The `Updated` signal of a profile.
    pub async fn profile_updated(&self, id: u32) {
        if let Ok(emitter) = SignalEmitter::new(self.conn(), profile_path(id)) {
            let _ = ConnIface::updated(&emitter).await;
        }
    }

    /// `Device.StateChanged` and the properties that go with it.
    pub async fn device_state(&self, id: u32, new: u32, reason: u32) {
        let old = {
            let mut world = self.w();
            let Some(device) = world.devices.get_mut(&id) else {
                return;
            };
            let old = device.state;
            device.state = new;
            device.reason = reason;
            old
        };
        self.calls
            .push(format!("DeviceState {} {new} {reason}", self.iface_of(id)));
        self.device_changed(id, &["State", "StateReason"]).await;
        if let Ok(emitter) = SignalEmitter::new(self.conn(), device_path(id)) {
            let _ = DeviceIface::state_changed_signal(&emitter, new, old, reason).await;
        }
    }

    pub fn iface_of(&self, device: u32) -> String {
        self.w()
            .devices
            .get(&device)
            .map(|device| device.iface.clone())
            .unwrap_or_default()
    }

    /// Sets the manager's `Connectivity`-independent summary properties after a change of
    /// connections.
    pub async fn connections_changed(&self) {
        self.manager_changed(&["ActiveConnections", "PrimaryConnection", "State"])
            .await;
    }
}

enum Kind2 {
    Device(u32),
    Ap(u32),
    Profile(u32),
    Active(u32),
    Ip(u32, bool),
}

macro_rules! object {
    ($name:ident) => {
        pub(super) struct $name {
            pub s: Shared,
            pub id: u32,
        }
    };
}

// ---------------------------------------------------------------------------------------------
// The manager
// ---------------------------------------------------------------------------------------------

pub(super) struct ManagerIface {
    pub s: Shared,
}

impl ManagerIface {
    async fn notify(&self, em: &SignalEmitter<'_>, names: &[&str]) {
        for name in names {
            let _ = match *name {
                "Devices" => self.devices_changed(em).await,
                "AllDevices" => self.all_devices_changed(em).await,
                "NetworkingEnabled" => self.networking_enabled_changed(em).await,
                "WirelessEnabled" => self.wireless_enabled_changed(em).await,
                "WirelessHardwareEnabled" => self.wireless_hardware_enabled_changed(em).await,
                "ActiveConnections" => self.active_connections_changed(em).await,
                "PrimaryConnection" => self.primary_connection_changed(em).await,
                "State" => self.state_changed(em).await,
                "Connectivity" => self.connectivity_changed(em).await,
                "ConnectivityCheckUri" => self.connectivity_check_uri_changed(em).await,
                _ => Ok(()),
            };
        }
    }

    fn deny(&self, method: &str) -> Result<(), ManagerError> {
        if self.s.denied(method) {
            Err(ManagerError::PermissionDenied("not authorized".into()))
        } else {
            Ok(())
        }
    }
}

#[interface(name = "org.freedesktop.NetworkManager")]
impl ManagerIface {
    #[zbus(property)]
    fn devices(&self) -> Vec<OwnedObjectPath> {
        let world = self.s.w();
        ops(world.devices.keys().map(|id| device_path(*id)))
    }

    #[zbus(property)]
    fn all_devices(&self) -> Vec<OwnedObjectPath> {
        let world = self.s.w();
        ops(world.devices.keys().map(|id| device_path(*id)))
    }

    #[zbus(property)]
    fn networking_enabled(&self) -> bool {
        true
    }

    #[zbus(property)]
    fn wireless_enabled(&self) -> bool {
        self.s.w().wifi_enabled
    }

    #[zbus(property)]
    async fn set_wireless_enabled(&mut self, enabled: bool) -> zbus::Result<()> {
        self.s.calls.push(format!("SetWirelessEnabled {enabled}"));
        if self.s.denied("SetWirelessEnabled") {
            return Err(zbus::Error::MethodError(
                zbus::names::OwnedErrorName::try_from("org.freedesktop.NetworkManager.PermissionDenied").unwrap(),
                Some("not authorized".into()),
                zbus::message::Message::method_call("/", "M")
                    .unwrap()
                    .build(&())
                    .unwrap(),
            ));
        }
        let hardware = self.s.w().wifi_hardware;
        if hardware {
            // Not awaited here: the setter holds this object's lock, and the change emits its
            // own `PropertiesChanged` through it.
            let shared = self.s.clone();
            tokio::spawn(async move { activation::set_wifi_enabled(&shared, enabled).await });
        }
        Ok(())
    }

    #[zbus(property)]
    fn wireless_hardware_enabled(&self) -> bool {
        self.s.w().wifi_hardware
    }

    #[zbus(property)]
    fn active_connections(&self) -> Vec<OwnedObjectPath> {
        let world = self.s.w();
        ops(world.actives.keys().map(|id| active_path(*id)))
    }

    #[zbus(property)]
    fn primary_connection(&self) -> OwnedObjectPath {
        let world = self.s.w();
        world.primary().map(|id| op(active_path(id))).unwrap_or_else(none)
    }

    #[zbus(property)]
    fn state(&self) -> u32 {
        if self.s.w().actives.is_empty() { 20 } else { 70 }
    }

    #[zbus(property)]
    fn connectivity(&self) -> u32 {
        self.s.w().connectivity
    }

    #[zbus(property)]
    fn connectivity_check_uri(&self) -> String {
        self.s.w().check_uri.clone()
    }

    #[zbus(property)]
    fn version(&self) -> String {
        "1.58.1".to_owned()
    }

    fn get_devices(&self) -> Vec<OwnedObjectPath> {
        self.devices()
    }

    fn get_all_devices(&self) -> Vec<OwnedObjectPath> {
        self.devices()
    }

    async fn activate_connection(
        &self,
        connection: ObjectPath<'_>,
        device: ObjectPath<'_>,
        specific_object: ObjectPath<'_>,
    ) -> Result<OwnedObjectPath, ManagerError> {
        let (profile_id, device_id) = (id_of(connection.as_str()), id_of(device.as_str()));
        {
            let world = self.s.w();
            let device_name = device_id
                .and_then(|id| world.devices.get(&id))
                .map(|device| device.iface.clone())
                .unwrap_or_else(|| "?".into());
            let profile_name = profile_id
                .and_then(|id| world.profiles.get(&id))
                .map(Profile::name)
                .unwrap_or_else(|| "/".into());
            self.s.calls.push(format!(
                "ActivateConnection {profile_name} {device_name} {}",
                if specific_object.as_str() == "/" {
                    "/".to_owned()
                } else {
                    format!("ap{}", id_of(specific_object.as_str()).unwrap_or(0))
                }
            ));
        }
        self.deny("ActivateConnection")?;
        let device_id = device_id
            .filter(|id| self.s.w().devices.contains_key(id))
            .ok_or_else(|| ManagerError::UnknownDevice("no such device".into()))?;
        let profile = match (connection.as_str(), profile_id) {
            ("/", _) => activation::default_profile(&self.s, device_id),
            (_, Some(id)) if self.s.w().profiles.contains_key(&id) => id,
            _ => return Err(ManagerError::UnknownConnection("no such connection".into())),
        };
        self.s.reconcile().await;
        let ap = id_of(specific_object.as_str()).filter(|_| specific_object.as_str() != "/");
        let active = activation::begin(&self.s, profile, device_id, ap, true)
            .await
            .map_err(ManagerError::ConnectionAlreadyActive)?;
        Ok(op(active_path(active)))
    }

    async fn add_and_activate_connection(
        &self,
        connection: Dict,
        device: ObjectPath<'_>,
        specific_object: ObjectPath<'_>,
    ) -> Result<(OwnedObjectPath, OwnedObjectPath), ManagerError> {
        self.add_and_activate(connection, device, specific_object, "AddAndActivateConnection")
            .await
    }

    #[zbus(name = "AddAndActivateConnection2")]
    async fn add_and_activate_connection2(
        &self,
        connection: Dict,
        device: ObjectPath<'_>,
        specific_object: ObjectPath<'_>,
        _options: HashMap<String, OwnedValue>,
    ) -> Result<(OwnedObjectPath, OwnedObjectPath, HashMap<String, OwnedValue>), ManagerError> {
        let (profile, active) = self
            .add_and_activate(connection, device, specific_object, "AddAndActivateConnection2")
            .await?;
        Ok((profile, active, HashMap::new()))
    }

    async fn deactivate_connection(&self, active_connection: ObjectPath<'_>) -> Result<(), ManagerError> {
        self.s.calls.push("DeactivateConnection");
        self.deny("DeactivateConnection")?;
        let id = id_of(active_connection.as_str()).filter(|id| self.s.w().actives.contains_key(id));
        let Some(id) = id else {
            return Err(ManagerError::ConnectionNotActive("not active".into()));
        };
        activation::deactivate(&self.s, id, super::world::reason::USER_REQUESTED).await;
        Ok(())
    }

    #[zbus(signal)]
    async fn device_added(emitter: &SignalEmitter<'_>, device: OwnedObjectPath) -> zbus::Result<()>;

    #[zbus(signal)]
    async fn device_removed(emitter: &SignalEmitter<'_>, device: OwnedObjectPath) -> zbus::Result<()>;
}

impl ManagerIface {
    async fn add_and_activate(
        &self,
        connection: Dict,
        device: ObjectPath<'_>,
        specific_object: ObjectPath<'_>,
        method: &str,
    ) -> Result<(OwnedObjectPath, OwnedObjectPath), ManagerError> {
        let ap = id_of(specific_object.as_str()).filter(|_| specific_object.as_str() != "/");
        self.s
            .calls
            .push(describe_add(&self.s, method, &connection, device.as_str(), ap));
        self.deny("AddAndActivateConnection")?;
        let device_id = id_of(device.as_str())
            .filter(|id| self.s.w().devices.contains_key(id))
            .ok_or_else(|| ManagerError::UnknownDevice("no such device".into()))?;
        let profile = activation::add_profile(&self.s, connection);
        self.s.reconcile().await;
        if let Ok(emitter) = SignalEmitter::new(self.s.conn(), SETTINGS_PATH) {
            let _ = SettingsIface::new_connection(&emitter, op(profile_path(profile))).await;
        }
        self.s.settings_changed().await;
        let active = activation::begin(&self.s, profile, device_id, ap, true)
            .await
            .map_err(ManagerError::ConnectionAlreadyActive)?;
        Ok((op(profile_path(profile)), op(active_path(active))))
    }
}

/// One line for `calls()`: what was asked, never a password (`psk=set` says one came).
fn describe_add(s: &Shared, method: &str, settings: &Dict, device: &str, ap: Option<u32>) -> String {
    let text = |setting: &str, key: &str| {
        settings
            .get(setting)
            .and_then(|section| section.get(key))
            .and_then(string_of)
    };
    let boolean = |setting: &str, key: &str| {
        settings
            .get(setting)
            .and_then(|section| section.get(key))
            .and_then(|value| bool::try_from(value.try_clone().ok()?).ok())
    };
    let ssid = settings
        .get("802-11-wireless")
        .and_then(|section| section.get("ssid"))
        .and_then(|value| Vec::<u8>::try_from(value.try_clone().ok()?).ok())
        .map(|ssid| String::from_utf8_lossy(&ssid).into_owned())
        .unwrap_or_default();
    let secret = settings
        .get("802-11-wireless-security")
        .is_some_and(|section| section.contains_key("psk") || section.contains_key("wep-key0"));
    let iface = id_of(device).map(|id| s.iface_of(id)).unwrap_or_else(|| "?".into());
    format!(
        "{method} ssid={ssid} key-mgmt={} secret={} autoconnect={} permissions={} hidden={} device={iface} ap={}",
        text("802-11-wireless-security", "key-mgmt").unwrap_or_else(|| "-".into()),
        if secret { "set" } else { "none" },
        boolean("connection", "autoconnect").map_or("-".to_owned(), |value| value.to_string()),
        settings
            .get("connection")
            .and_then(|section| section.get("permissions"))
            .map_or("none".to_owned(), |value| format!("{}", value.value_signature())),
        boolean("802-11-wireless", "hidden").map_or("-".to_owned(), |value| value.to_string()),
        ap.map_or("/".to_owned(), |ap| format!("ap{ap}")),
    )
}

impl Inner {
    pub async fn settings_changed(&self) {
        let server = self.conn().object_server();
        if let Ok(iface) = server.interface::<_, SettingsIface>(SETTINGS_PATH).await {
            let guard = iface.get().await;
            let _ = guard.connections_changed(iface.signal_emitter()).await;
        }
    }
}

// ---------------------------------------------------------------------------------------------
// The agent manager and the settings
// ---------------------------------------------------------------------------------------------

pub(super) struct AgentManagerIface {
    pub s: Shared,
}

impl AgentManagerIface {
    fn do_register(
        &self,
        header: &zbus::message::Header<'_>,
        identifier: &str,
        caps: u32,
    ) -> Result<(), AgentManagerError> {
        self.s.calls.push(format!("AgentRegister {identifier} caps={caps}"));
        let valid = (3..=255).contains(&identifier.len())
            && identifier
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'));
        if !valid {
            return Err(AgentManagerError::InvalidIdentifier("bad identifier".into()));
        }
        let sender = header.sender().map(|sender| sender.to_string()).unwrap_or_default();
        let mut world = self.s.w();
        if world.refuse_agents {
            return Err(AgentManagerError::PermissionDenied("not in a session".into()));
        }
        if world
            .agents
            .iter()
            .any(|agent| agent.identifier == identifier && agent.sender != sender)
        {
            return Err(AgentManagerError::PermissionDenied("identifier in use".into()));
        }
        world.agents.retain(|agent| agent.sender != sender);
        world.agents.push(Agent {
            identifier: identifier.to_owned(),
            sender,
        });
        world.agent_registrations.push(identifier.to_owned());
        Ok(())
    }
}

#[interface(name = "org.freedesktop.NetworkManager.AgentManager")]
impl AgentManagerIface {
    fn register(
        &self,
        #[zbus(header)] header: zbus::message::Header<'_>,
        identifier: String,
    ) -> Result<(), AgentManagerError> {
        AgentManagerIface::do_register(self, &header, &identifier, 0)
    }

    fn register_with_capabilities(
        &self,
        #[zbus(header)] header: zbus::message::Header<'_>,
        identifier: String,
        capabilities: u32,
    ) -> Result<(), AgentManagerError> {
        AgentManagerIface::do_register(self, &header, &identifier, capabilities)
    }

    fn unregister(&self, #[zbus(header)] header: zbus::message::Header<'_>) -> Result<(), AgentManagerError> {
        self.s.calls.push("AgentUnregister");
        let sender = header.sender().map(|sender| sender.to_string()).unwrap_or_default();
        let mut world = self.s.w();
        let before = world.agents.len();
        world.agents.retain(|agent| agent.sender != sender);
        if world.agents.len() == before {
            return Err(AgentManagerError::NotRegistered("not registered".into()));
        }
        Ok(())
    }
}

pub(super) struct SettingsIface {
    pub s: Shared,
}

#[interface(name = "org.freedesktop.NetworkManager.Settings")]
impl SettingsIface {
    #[zbus(property)]
    fn connections(&self) -> Vec<OwnedObjectPath> {
        let world = self.s.w();
        ops(world.profiles.keys().map(|id| profile_path(*id)))
    }

    fn list_connections(&self) -> Vec<OwnedObjectPath> {
        self.connections()
    }

    fn get_connection_by_uuid(&self, uuid: String) -> Result<OwnedObjectPath, SettingsError> {
        let world = self.s.w();
        world
            .profiles
            .values()
            .find(|profile| profile.uuid() == uuid)
            .map(|profile| op(profile_path(profile.id)))
            .ok_or_else(|| SettingsError::InvalidConnection("no such connection".into()))
    }

    async fn add_connection(&self, connection: Dict) -> Result<OwnedObjectPath, SettingsError> {
        self.s.calls.push("AddConnection");
        if self.s.denied("AddConnection") {
            return Err(SettingsError::PermissionDenied("not authorized".into()));
        }
        let id = activation::add_profile(&self.s, connection);
        self.s.reconcile().await;
        self.s.settings_changed().await;
        Ok(op(profile_path(id)))
    }

    #[zbus(signal)]
    pub(super) async fn new_connection(emitter: &SignalEmitter<'_>, connection: OwnedObjectPath) -> zbus::Result<()>;

    #[zbus(signal)]
    async fn connection_removed(emitter: &SignalEmitter<'_>, connection: OwnedObjectPath) -> zbus::Result<()>;
}

object!(ConnIface);

impl ConnIface {
    fn deny(&self, method: &str) -> Result<(), SettingsError> {
        if self.s.denied(method) {
            Err(SettingsError::PermissionDenied("not authorized".into()))
        } else {
            Ok(())
        }
    }

    /// Replaces the settings, keeping system-owned secrets the update does not mention while
    /// `keep_secrets` is on: the answer to the spike (05 §6, risk 1) is a switch here.
    async fn replace(&self, settings: Dict, method: &str) -> Result<(), SettingsError> {
        self.s.calls.push(format!("{method} {}", self.name()));
        self.deny(method)?;
        let (settings, secrets) = split_secrets(settings);
        {
            let mut world = self.s.w();
            let keep = world.keep_secrets;
            let Some(profile) = world.profiles.get_mut(&self.id) else {
                return Err(SettingsError::InvalidConnection("gone".into()));
            };
            if profile.string("connection", "uuid")
                != settings
                    .get("connection")
                    .and_then(|section| section.get("uuid"))
                    .and_then(string_of)
            {
                return Err(SettingsError::InvalidConnection("the uuid cannot change".into()));
            }
            profile.settings = settings;
            if keep {
                profile.secrets.extend(secrets);
            } else {
                profile.secrets = secrets;
            }
        }
        self.s.profile_updated(self.id).await;
        Ok(())
    }

    fn name(&self) -> String {
        self.s.w().profiles.get(&self.id).map(Profile::name).unwrap_or_default()
    }
}

#[interface(name = "org.freedesktop.NetworkManager.Settings.Connection")]
impl ConnIface {
    #[zbus(property)]
    fn unsaved(&self) -> bool {
        self.s.w().profiles.get(&self.id).is_some_and(|profile| profile.unsaved)
    }

    #[zbus(property)]
    fn flags(&self) -> u32 {
        0
    }

    #[zbus(property)]
    fn filename(&self) -> String {
        format!("/etc/NetworkManager/system-connections/{}.nmconnection", self.name())
    }

    fn get_settings(&self) -> Result<Dict, SettingsError> {
        self.s.calls.push(format!("GetSettings {}", self.name()));
        let world = self.s.w();
        let profile = world
            .profiles
            .get(&self.id)
            .ok_or_else(|| SettingsError::InvalidConnection("gone".into()))?;
        Ok(profile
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
            .collect())
    }

    /// The system-owned secrets of one setting. A call a test sees in `calls()`; the helper
    /// makes it only to carry a secret across an `Update` (05 §6, risk 1).
    fn get_secrets(&self, setting_name: String) -> Result<Dict, SettingsError> {
        self.s.calls.push(format!("GetSecrets {} {setting_name}", self.name()));
        self.deny("GetSecrets")?;
        let world = self.s.w();
        let profile = world
            .profiles
            .get(&self.id)
            .ok_or_else(|| SettingsError::InvalidConnection("gone".into()))?;
        let mut section = HashMap::new();
        for ((setting, key), value) in &profile.secrets {
            if *setting == setting_name {
                section.insert(key.clone(), owned(value.as_str()));
            }
        }
        let mut dict = Dict::new();
        if !section.is_empty() {
            dict.insert(setting_name, section);
        }
        Ok(dict)
    }

    fn clear_secrets(&self) -> Result<(), SettingsError> {
        self.s.calls.push(format!("ClearSecrets {}", self.name()));
        if let Some(profile) = self.s.w().profiles.get_mut(&self.id) {
            profile.secrets.clear();
        }
        Ok(())
    }

    async fn update(&self, properties: Dict) -> Result<(), SettingsError> {
        self.replace(properties, "Update").await
    }

    async fn update_unsaved(&self, properties: Dict) -> Result<(), SettingsError> {
        self.replace(properties, "UpdateUnsaved").await
    }

    async fn update2(
        &self,
        settings: Dict,
        _flags: u32,
        _args: HashMap<String, OwnedValue>,
    ) -> Result<HashMap<String, OwnedValue>, SettingsError> {
        self.replace(settings, "Update2").await?;
        Ok(HashMap::new())
    }

    fn save(&self) -> Result<(), SettingsError> {
        self.s.calls.push(format!("Save {}", self.name()));
        Ok(())
    }

    async fn delete(&self) -> Result<(), SettingsError> {
        self.s.calls.push(format!("Delete {}", self.name()));
        self.deny("Delete")?;
        if !self.s.w().profiles.contains_key(&self.id) {
            return Err(SettingsError::InvalidConnection("gone".into()));
        }
        // A profile that is active is deactivated first, as NetworkManager does.
        let active = {
            let world = self.s.w();
            world
                .actives
                .values()
                .find(|active| active.profile == self.id)
                .map(|active| active.id)
        };
        if let Some(active) = active {
            activation::deactivate(&self.s, active, super::world::reason::USER_REQUESTED).await;
        }
        {
            let mut world = self.s.w();
            world.profiles.remove(&self.id);
            world.blocked.remove(&self.id);
        }
        if let Ok(emitter) = SignalEmitter::new(self.s.conn(), profile_path(self.id)) {
            let _ = ConnIface::removed(&emitter).await;
        }
        self.s.reconcile().await;
        if let Ok(emitter) = SignalEmitter::new(self.s.conn(), SETTINGS_PATH) {
            let _ = SettingsIface::connection_removed(&emitter, op(profile_path(self.id))).await;
        }
        self.s.settings_changed().await;
        Ok(())
    }

    #[zbus(signal)]
    pub(super) async fn updated(emitter: &SignalEmitter<'_>) -> zbus::Result<()>;

    #[zbus(signal)]
    pub(super) async fn removed(emitter: &SignalEmitter<'_>) -> zbus::Result<()>;
}

// ---------------------------------------------------------------------------------------------
// Devices
// ---------------------------------------------------------------------------------------------

object!(DeviceIface);

impl DeviceIface {
    async fn notify(&self, em: &SignalEmitter<'_>, names: &[&str]) {
        for name in names {
            let _ = match *name {
                "State" => self.state_changed(em).await,
                "StateReason" => self.state_reason_changed(em).await,
                "ActiveConnection" => self.active_connection_changed(em).await,
                "Ip4Config" => self.ip4_config_changed(em).await,
                "Ip6Config" => self.ip6_config_changed(em).await,
                "AvailableConnections" => self.available_connections_changed(em).await,
                "Managed" => self.managed_changed(em).await,
                _ => Ok(()),
            };
        }
    }

    fn device<T>(&self, f: impl FnOnce(&super::world::Device) -> T, default: T) -> T {
        self.s.w().devices.get(&self.id).map(f).unwrap_or(default)
    }
}

#[interface(name = "org.freedesktop.NetworkManager.Device")]
impl DeviceIface {
    #[zbus(property)]
    fn udi(&self) -> String {
        format!("/sys/devices/fake/{}", self.id)
    }

    #[zbus(property)]
    fn interface(&self) -> String {
        self.device(|device| device.iface.clone(), String::new())
    }

    #[zbus(property)]
    fn ip_interface(&self) -> String {
        self.interface()
    }

    #[zbus(property)]
    fn driver(&self) -> String {
        "fake".to_owned()
    }

    #[zbus(property, name = "State")]
    fn state_prop(&self) -> u32 {
        self.device(|device| device.state, device_state::UNMANAGED)
    }

    #[zbus(property)]
    fn state_reason(&self) -> (u32, u32) {
        self.device(|device| (device.state, device.reason), (0, 0))
    }

    #[zbus(property)]
    fn active_connection(&self) -> OwnedObjectPath {
        self.device(|device| device.active.map(|id| op(active_path(id))), None)
            .unwrap_or_else(none)
    }

    #[zbus(property)]
    fn ip4_config(&self) -> OwnedObjectPath {
        self.device(|device| device.ip4.map(|id| op(ip4_path(id))), None)
            .unwrap_or_else(none)
    }

    #[zbus(property)]
    fn ip6_config(&self) -> OwnedObjectPath {
        self.device(|device| device.ip6.map(|id| op(ip6_path(id))), None)
            .unwrap_or_else(none)
    }

    #[zbus(property)]
    fn device_type(&self) -> u32 {
        self.device(
            |device| match device.kind {
                Kind::Ethernet => super::world::DEVICE_ETHERNET,
                Kind::Wifi => super::world::DEVICE_WIFI,
            },
            0,
        )
    }

    #[zbus(property)]
    fn managed(&self) -> bool {
        self.device(|device| device.managed, false)
    }

    #[zbus(property)]
    fn real(&self) -> bool {
        true
    }

    #[zbus(property)]
    fn autoconnect(&self) -> bool {
        true
    }

    #[zbus(property)]
    fn available_connections(&self) -> Vec<OwnedObjectPath> {
        let world = self.s.w();
        ops(world.available(self.id).into_iter().map(profile_path))
    }

    /// `Device.Disconnect()`: the user asks the device to drop its connection. The connection is
    /// blocked from autoconnecting until it is activated by hand.
    async fn disconnect(&self) -> Result<(), DeviceError> {
        let iface = self.s.iface_of(self.id);
        self.s.calls.push(format!("Disconnect {iface}"));
        if self.s.denied("Disconnect") {
            return Err(DeviceError::NotAllowed("not authorized".into()));
        }
        let active = self.s.w().devices.get(&self.id).and_then(|device| device.active);
        let Some(active) = active else {
            return Err(DeviceError::NotActive("the device is not active".into()));
        };
        let profile = self.s.w().actives.get(&active).map(|active| active.profile);
        if let Some(profile) = profile {
            self.s.w().blocked.insert(profile);
        }
        activation::deactivate(&self.s, active, super::world::reason::USER_REQUESTED).await;
        Ok(())
    }

    #[zbus(signal, name = "StateChanged")]
    pub(super) async fn state_changed_signal(
        emitter: &SignalEmitter<'_>,
        new_state: u32,
        old_state: u32,
        reason: u32,
    ) -> zbus::Result<()>;
}

object!(WiredIface);

impl WiredIface {
    async fn notify(&self, em: &SignalEmitter<'_>, names: &[&str]) {
        for name in names {
            let _ = match *name {
                "Carrier" => self.carrier_changed(em).await,
                "Speed" => self.speed_changed(em).await,
                _ => Ok(()),
            };
        }
    }

    fn device<T>(&self, f: impl FnOnce(&super::world::Device) -> T, default: T) -> T {
        self.s.w().devices.get(&self.id).map(f).unwrap_or(default)
    }
}

#[interface(name = "org.freedesktop.NetworkManager.Device.Wired")]
impl WiredIface {
    #[zbus(property)]
    fn hw_address(&self) -> String {
        self.device(|device| device.hw.clone(), String::new())
    }

    #[zbus(property)]
    fn perm_hw_address(&self) -> String {
        self.hw_address()
    }

    #[zbus(property)]
    fn speed(&self) -> u32 {
        self.device(|device| if device.carrier { device.speed } else { 0 }, 0)
    }

    #[zbus(property)]
    fn carrier(&self) -> bool {
        self.device(|device| device.carrier, false)
    }
}

object!(WirelessIface);

impl WirelessIface {
    async fn notify(&self, em: &SignalEmitter<'_>, names: &[&str]) {
        for name in names {
            let _ = match *name {
                "AccessPoints" => self.access_points_changed(em).await,
                "ActiveAccessPoint" => self.active_access_point_changed(em).await,
                "Bitrate" => self.bitrate_changed(em).await,
                "LastScan" => self.last_scan_changed(em).await,
                _ => Ok(()),
            };
        }
    }

    fn device<T>(&self, f: impl FnOnce(&super::world::Device) -> T, default: T) -> T {
        self.s.w().devices.get(&self.id).map(f).unwrap_or(default)
    }
}

#[interface(name = "org.freedesktop.NetworkManager.Device.Wireless")]
impl WirelessIface {
    #[zbus(property)]
    fn hw_address(&self) -> String {
        self.device(|device| device.hw.clone(), String::new())
    }

    #[zbus(property)]
    fn perm_hw_address(&self) -> String {
        self.hw_address()
    }

    #[zbus(property)]
    fn mode(&self) -> u32 {
        2
    }

    #[zbus(property)]
    fn bitrate(&self) -> u32 {
        self.device(
            |device| {
                if device.state == device_state::ACTIVATED {
                    device.bitrate
                } else {
                    0
                }
            },
            0,
        )
    }

    #[zbus(property)]
    fn access_points(&self) -> Vec<OwnedObjectPath> {
        let world = self.s.w();
        ops(world.visible_aps(self.id).into_iter().map(ap_path))
    }

    #[zbus(property)]
    fn active_access_point(&self) -> OwnedObjectPath {
        self.device(|device| device.active_ap.map(|id| op(ap_path(id))), None)
            .unwrap_or_else(none)
    }

    #[zbus(property)]
    fn wireless_capabilities(&self) -> u32 {
        self.device(|device| device.caps, 0)
    }

    #[zbus(property)]
    fn last_scan(&self) -> i64 {
        self.device(|device| device.last_scan, -1)
    }

    fn get_access_points(&self) -> Vec<OwnedObjectPath> {
        self.access_points()
    }

    fn get_all_access_points(&self) -> Vec<OwnedObjectPath> {
        self.access_points()
    }

    async fn request_scan(&self, _options: HashMap<String, OwnedValue>) -> Result<(), DeviceError> {
        let iface = self.s.iface_of(self.id);
        self.s.calls.push(format!("RequestScan {iface}"));
        if self.s.denied("RequestScan") {
            return Err(DeviceError::NotAllowed("not authorized".into()));
        }
        let delay = {
            let mut world = self.s.w();
            let (throttle, delay, enabled) = (world.scan_throttle, world.scan_delay, world.wifi_enabled);
            let Some(device) = world.devices.get_mut(&self.id) else {
                return Err(DeviceError::NotAllowed("gone".into()));
            };
            if !enabled || device.state <= device_state::UNAVAILABLE {
                return Err(DeviceError::NotAllowed("Scanning not allowed while unavailable".into()));
            }
            let now = std::time::Instant::now();
            let recent_scan =
                device.last_scan >= 0 && boottime_millis() - device.last_scan < throttle.as_millis() as i64;
            let recent_request = device
                .last_request
                .is_some_and(|last| now.duration_since(last) < throttle);
            if recent_scan || recent_request {
                return Err(DeviceError::NotAllowed(
                    "Scanning not allowed immediately following previous scan".into(),
                ));
            }
            device.last_request = Some(now);
            delay
        };
        let shared = self.s.clone();
        let id = self.id;
        tokio::spawn(async move {
            tokio::time::sleep(delay).await;
            activation::finish_scan(&shared, id).await;
        });
        Ok(())
    }

    #[zbus(signal)]
    async fn access_point_added(emitter: &SignalEmitter<'_>, access_point: OwnedObjectPath) -> zbus::Result<()>;

    #[zbus(signal)]
    async fn access_point_removed(emitter: &SignalEmitter<'_>, access_point: OwnedObjectPath) -> zbus::Result<()>;
}

object!(ApIface);

impl ApIface {
    async fn notify(&self, em: &SignalEmitter<'_>, names: &[&str]) {
        for name in names {
            let _ = match *name {
                "Strength" => self.strength_changed(em).await,
                "LastSeen" => self.last_seen_changed(em).await,
                _ => Ok(()),
            };
        }
    }

    fn ap<T>(&self, f: impl FnOnce(&super::world::Ap) -> T, default: T) -> T {
        self.s.w().aps.get(&self.id).map(f).unwrap_or(default)
    }
}

#[interface(name = "org.freedesktop.NetworkManager.AccessPoint")]
impl ApIface {
    #[zbus(property)]
    fn flags(&self) -> u32 {
        self.ap(|ap| ap.flags, 0)
    }

    #[zbus(property)]
    fn wpa_flags(&self) -> u32 {
        self.ap(|ap| ap.wpa, 0)
    }

    #[zbus(property)]
    fn rsn_flags(&self) -> u32 {
        self.ap(|ap| ap.rsn, 0)
    }

    #[zbus(property)]
    fn ssid(&self) -> Vec<u8> {
        self.ap(|ap| ap.ssid.clone(), Vec::new())
    }

    #[zbus(property)]
    fn frequency(&self) -> u32 {
        self.ap(|ap| ap.freq, 0)
    }

    #[zbus(property)]
    fn hw_address(&self) -> String {
        self.ap(|ap| ap.bssid.clone(), String::new())
    }

    #[zbus(property)]
    fn mode(&self) -> u32 {
        2
    }

    #[zbus(property)]
    fn max_bitrate(&self) -> u32 {
        866_000
    }

    #[zbus(property)]
    fn bandwidth(&self) -> u32 {
        80
    }

    #[zbus(property)]
    fn strength(&self) -> u8 {
        self.ap(|ap| ap.strength, 0)
    }

    #[zbus(property)]
    fn last_seen(&self) -> i32 {
        self.ap(|ap| ap.last_seen, -1)
    }
}

// ---------------------------------------------------------------------------------------------
// Active connections and IP configurations
// ---------------------------------------------------------------------------------------------

object!(ActiveIface);

impl ActiveIface {
    async fn notify(&self, em: &SignalEmitter<'_>, names: &[&str]) {
        for name in names {
            let _ = match *name {
                "State" => self.state_changed(em).await,
                "Ip4Config" => self.ip4_config_changed(em).await,
                "Ip6Config" => self.ip6_config_changed(em).await,
                _ => Ok(()),
            };
        }
    }

    fn active<T>(&self, f: impl FnOnce(&Active, &Profile) -> T, default: T) -> T {
        let world = self.s.w();
        match world
            .actives
            .get(&self.id)
            .and_then(|active| Some((active, world.profiles.get(&active.profile)?)))
        {
            Some((active, profile)) => f(active, profile),
            None => default,
        }
    }
}

#[interface(name = "org.freedesktop.NetworkManager.Connection.Active")]
impl ActiveIface {
    #[zbus(property)]
    fn connection(&self) -> OwnedObjectPath {
        self.active(|active, _| op(profile_path(active.profile)), none())
    }

    #[zbus(property)]
    fn specific_object(&self) -> OwnedObjectPath {
        self.active(|active, _| op(&active.specific), none())
    }

    #[zbus(property)]
    fn id(&self) -> String {
        self.active(|_, profile| profile.name(), String::new())
    }

    #[zbus(property)]
    fn uuid(&self) -> String {
        self.active(|_, profile| profile.uuid(), String::new())
    }

    #[zbus(property, name = "Type")]
    fn kind(&self) -> String {
        self.active(
            |_, profile| profile.string("connection", "type").unwrap_or_default(),
            String::new(),
        )
    }

    #[zbus(property)]
    fn devices(&self) -> Vec<OwnedObjectPath> {
        self.active(|active, _| vec![op(device_path(active.device))], Vec::new())
    }

    #[zbus(property, name = "State")]
    fn state_prop(&self) -> u32 {
        self.active(|active, _| active.state, 0)
    }

    #[zbus(property)]
    fn state_flags(&self) -> u32 {
        0
    }

    #[zbus(property)]
    fn default(&self) -> bool {
        self.s.w().primary() == Some(self.id)
    }

    #[zbus(property)]
    fn default6(&self) -> bool {
        false
    }

    #[zbus(property)]
    fn ip4_config(&self) -> OwnedObjectPath {
        self.active(|active, _| active.ip4.map(|id| op(ip4_path(id))), None)
            .unwrap_or_else(none)
    }

    #[zbus(property)]
    fn ip6_config(&self) -> OwnedObjectPath {
        self.active(|active, _| active.ip6.map(|id| op(ip6_path(id))), None)
            .unwrap_or_else(none)
    }

    #[zbus(property)]
    fn vpn(&self) -> bool {
        false
    }

    #[zbus(signal, name = "StateChanged")]
    pub(super) async fn state_changed_signal(emitter: &SignalEmitter<'_>, state: u32, reason: u32) -> zbus::Result<()>;
}

object!(Ip4Iface);

impl Ip4Iface {
    fn ip<T>(&self, f: impl FnOnce(&super::world::IpConfig) -> T, default: T) -> T {
        self.s.w().ips.get(&self.id).map(f).unwrap_or(default)
    }
}

#[interface(name = "org.freedesktop.NetworkManager.IP4Config")]
impl Ip4Iface {
    #[zbus(property)]
    fn address_data(&self) -> Vec<HashMap<String, OwnedValue>> {
        self.ip(
            |ip| {
                vec![HashMap::from([
                    ("address".to_owned(), owned(ip.address.as_str())),
                    ("prefix".to_owned(), owned(ip.prefix)),
                ])]
            },
            Vec::new(),
        )
    }

    #[zbus(property)]
    fn gateway(&self) -> String {
        self.ip(|ip| ip.gateway.clone(), String::new())
    }

    #[zbus(property)]
    fn nameserver_data(&self) -> Vec<HashMap<String, OwnedValue>> {
        self.ip(
            |ip| {
                ip.dns
                    .iter()
                    .map(|dns| HashMap::from([("address".to_owned(), owned(dns.as_str()))]))
                    .collect()
            },
            Vec::new(),
        )
    }

    #[zbus(property)]
    fn domains(&self) -> Vec<String> {
        Vec::new()
    }
}

object!(Ip6Iface);

impl Ip6Iface {
    fn ip<T>(&self, f: impl FnOnce(&super::world::IpConfig) -> T, default: T) -> T {
        self.s.w().ips.get(&self.id).map(f).unwrap_or(default)
    }
}

#[interface(name = "org.freedesktop.NetworkManager.IP6Config")]
impl Ip6Iface {
    #[zbus(property)]
    fn address_data(&self) -> Vec<HashMap<String, OwnedValue>> {
        self.ip(
            |ip| {
                vec![HashMap::from([
                    ("address".to_owned(), owned(ip.address.as_str())),
                    ("prefix".to_owned(), owned(ip.prefix)),
                ])]
            },
            Vec::new(),
        )
    }

    #[zbus(property)]
    fn gateway(&self) -> String {
        self.ip(|ip| ip.gateway.clone(), String::new())
    }

    /// IPv6 servers as 16 raw bytes each.
    #[zbus(property)]
    fn nameservers(&self) -> Vec<Vec<u8>> {
        self.ip(
            |ip| {
                ip.dns
                    .iter()
                    .filter_map(|dns| dns.parse::<std::net::Ipv6Addr>().ok())
                    .map(|dns| dns.octets().to_vec())
                    .collect()
            },
            Vec::new(),
        )
    }

    #[zbus(property)]
    fn domains(&self) -> Vec<String> {
        Vec::new()
    }
}
