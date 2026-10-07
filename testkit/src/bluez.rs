//! `FakeBluez`: `org.bluez` on a private system bus (05 §5.3).
//!
//! The fake serves what bluetoothd serves to a panel: an ObjectManager at `/`, `AgentManager1` at
//! `/org/bluez`, one `Adapter1` per adapter at `/org/bluez/hciN`, one `Device1` per device at
//! `/org/bluez/hciN/dev_XX_XX_XX_XX_XX_XX` (with a `Battery1` on the same path when the device has
//! a battery). Everything a test sets is data in one place ([`FakeBluez`]'s state); the interfaces
//! read it on every call, and a change the test makes is announced with `PropertiesChanged` as
//! BlueZ announces its own.
//!
//! * **Discovery** is counted per caller: `StartDiscovery` adds the caller's unique name to the
//!   adapter's sessions, `StopDiscovery` removes it (an error `org.bluez.Error.Failed` when the
//!   caller has none), `Discovering` is true while any session exists, and a caller that leaves the
//!   bus loses its session (what lets a crashed helper leave nothing running).
//! * **Pairing** is scripted ([`PairScript`]): `Pair()` runs the device's script, calling the
//!   registered agent's methods as bluetoothd does and holding each call open until the agent
//!   answers (or [`FakeBluez::set_agent_timeout`] runs out); [`FakeBluez::remote_pairing`] runs a
//!   script with no `Pair()` in flight, as a nearby device that pairs with the computer does;
//!   [`FakeBluez::cancel_from_bluetoothd`] calls every agent's `Cancel()` and fails what is in
//!   flight with `AuthenticationCanceled`.
//! * **Restarts**: [`FakeBluez::stop`] releases the name and drops every object and every session
//!   and agent registration, as a bluetoothd that exited does; [`FakeBluez::start`] serves the
//!   same adapters and devices again.
//! * **rfkill**: [`FakeBluez::set_rfkill`] rewrites the seam file the helper reads
//!   (`SKARN_PANEL_RFKILL`) and powers the adapters off; a `Powered = true` while the file says
//!   blocked is refused, and one after the helper wrote an unblock is accepted.
//!
//! Like [`crate::FakeLogind`], the fake refuses to start on the real system bus, records its calls
//! as text that **never holds a PIN or a passkey**, and releases its name when dropped.
//!
//! Two traps zbus sets, both handled here: a property's name is the PascalCase of its method, so
//! `rssi` would be served as `Rssi` (BlueZ's is `RSSI`: the name is explicit), and an error's name
//! comes from a `DBusError` enum, so `org.bluez.Error.NotReady` is a real name.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use futures_util::StreamExt;
use tokio::sync::Notify;
use zbus::fdo::ObjectManager;
use zbus::message::Header;
use zbus::names::InterfaceName;
use zbus::object_server::SignalEmitter;
use zbus::zvariant::{ObjectPath, OwnedObjectPath, Value};
use zbus::{Connection, interface, proxy};

use crate::bus::{RealSystemBus, refuse_real_system_bus};
use crate::service::Service;
use crate::{Calls, PATIENCE};

/// The bus name.
pub const NAME: &str = "org.bluez";
/// The ObjectManager's path: BlueZ serves it at the root.
pub const ROOT_PATH: &str = "/";
/// `AgentManager1`'s object.
pub const MANAGER_PATH: &str = "/org/bluez";

/// The guard of every constructor of the fake: `Err` for an address that is, or would be, the
/// machine's system bus (05 §5.3, "never the real system bus").
pub fn guard(address: &str) -> Result<(), RealSystemBus> {
    refuse_real_system_bus(Some(address))
}

/// An adapter's object path.
pub fn adapter_path(hci: &str) -> String {
    format!("/org/bluez/{hci}")
}

/// A device's object path.
pub fn device_path(hci: &str, address: &str) -> String {
    format!("/org/bluez/{hci}/dev_{}", address.replace(':', "_"))
}

/// The address with its colons turned into dashes: BlueZ's `Alias` for a device with no name.
pub fn dashed(address: &str) -> String {
    address.replace(':', "-")
}

/// How a pairing goes, as bluetoothd drives it through the agent.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PairScript {
    /// No agent call: the devices agree on their own (a "just works" pairing).
    JustWorks,
    /// `RequestConfirmation(device, passkey)`: the user compares the six digits.
    NumericComparison { passkey: u32 },
    /// `RequestPasskey(device)`: the user types the digits the device shows; a wrong one fails
    /// with `AuthenticationFailed`.
    Passkey { expect: u32 },
    /// `RequestPinCode(device)`; a wrong one fails with `AuthenticationFailed`.
    PinCode { expect: String },
    /// `DisplayPasskey(device, passkey, entered)` with `entered` counting up to `steps`.
    DisplayPasskey { passkey: u32, steps: u16 },
    /// `DisplayPinCode(device, pin)`.
    DisplayPin { pin: String },
    /// `RequestAuthorization(device)`: an incoming pairing nobody typed anything for.
    Authorization,
    /// `AuthorizeService(device, uuid)`: a paired device wants to use a service.
    ServiceAuthorization { uuid: String },
}

/// An adapter to serve.
#[derive(Clone, Debug)]
pub struct AdapterSpec {
    pub hci: String,
    pub address: String,
    pub name: String,
    pub powered: bool,
    pub pairable: bool,
}

impl AdapterSpec {
    /// A powered, pairable adapter `hci` (`"hci0"`) with a fixture address.
    pub fn new(hci: &str) -> AdapterSpec {
        AdapterSpec {
            hci: hci.to_owned(),
            address: "00:1A:7D:DA:71:13".to_owned(),
            name: "skarn-test".to_owned(),
            powered: true,
            pairable: true,
        }
    }

    pub fn address(mut self, address: &str) -> AdapterSpec {
        self.address = address.to_owned();
        self
    }

    pub fn powered(mut self, powered: bool) -> AdapterSpec {
        self.powered = powered;
        self
    }
}

/// A device to serve. `Name` and `RSSI` may be absent, as BlueZ leaves them out.
#[derive(Clone, Debug)]
pub struct DeviceSpec {
    pub adapter: String,
    pub address: String,
    pub name: Option<String>,
    /// `None`: BlueZ's fallback, the name and then the dashed address.
    pub alias: Option<String>,
    pub icon: Option<String>,
    pub class: Option<u32>,
    pub appearance: Option<u16>,
    pub uuids: Vec<String>,
    pub paired: bool,
    pub trusted: bool,
    pub connected: bool,
    pub blocked: bool,
    pub rssi: Option<i16>,
    pub battery: Option<u8>,
    pub pair_script: PairScript,
}

impl DeviceSpec {
    /// An unpaired device, with no name, on `adapter`.
    pub fn new(adapter: &str, address: &str) -> DeviceSpec {
        DeviceSpec {
            adapter: adapter.to_owned(),
            address: address.to_owned(),
            name: None,
            alias: None,
            icon: None,
            class: None,
            appearance: None,
            uuids: Vec::new(),
            paired: false,
            trusted: false,
            connected: false,
            blocked: false,
            rssi: None,
            battery: None,
            pair_script: PairScript::JustWorks,
        }
    }

    pub fn name(mut self, name: &str) -> DeviceSpec {
        self.name = Some(name.to_owned());
        self
    }

    pub fn alias(mut self, alias: &str) -> DeviceSpec {
        self.alias = Some(alias.to_owned());
        self
    }

    pub fn icon(mut self, icon: &str) -> DeviceSpec {
        self.icon = Some(icon.to_owned());
        self
    }

    pub fn class(mut self, class: u32) -> DeviceSpec {
        self.class = Some(class);
        self
    }

    pub fn appearance(mut self, appearance: u16) -> DeviceSpec {
        self.appearance = Some(appearance);
        self
    }

    pub fn uuid(mut self, uuid: &str) -> DeviceSpec {
        self.uuids.push(uuid.to_owned());
        self
    }

    pub fn paired(mut self) -> DeviceSpec {
        self.paired = true;
        self
    }

    pub fn trusted(mut self) -> DeviceSpec {
        self.trusted = true;
        self
    }

    pub fn connected(mut self) -> DeviceSpec {
        self.connected = true;
        self
    }

    pub fn blocked(mut self) -> DeviceSpec {
        self.blocked = true;
        self
    }

    pub fn rssi(mut self, rssi: i16) -> DeviceSpec {
        self.rssi = Some(rssi);
        self
    }

    pub fn battery(mut self, percent: u8) -> DeviceSpec {
        self.battery = Some(percent);
        self
    }

    pub fn pair_script(mut self, script: PairScript) -> DeviceSpec {
        self.pair_script = script;
        self
    }
}

/// What a test can read of a device.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeviceView {
    pub paired: bool,
    pub trusted: bool,
    pub connected: bool,
    pub blocked: bool,
    pub rssi: Option<i16>,
}

/// An agent as `RegisterAgent` recorded it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AgentRegistration {
    /// The caller's unique name.
    pub sender: String,
    pub path: String,
    pub capability: String,
    /// `RequestDefaultAgent` was called for it.
    pub default: bool,
}

struct AdapterData {
    address: String,
    name: String,
    alias: Option<String>,
    powered: bool,
    pairable: bool,
    discoverable: bool,
    discovering: bool,
}

struct DeviceData {
    hci: String,
    spec: DeviceSpec,
    fail_connect: Option<String>,
    fail_pair: Option<String>,
}

impl DeviceData {
    fn alias(&self) -> String {
        self.spec
            .alias
            .clone()
            .or_else(|| self.spec.name.clone())
            .unwrap_or_else(|| dashed(&self.spec.address))
    }
}

struct Inner {
    adapters: BTreeMap<String, AdapterData>,
    /// By object path.
    devices: BTreeMap<String, DeviceData>,
    /// Adapter name -> the unique names that hold a discovery session.
    sessions: BTreeMap<String, BTreeSet<String>>,
    agents: Vec<AgentRegistration>,
    refused_capabilities: BTreeSet<String>,
    rfkill: Option<PathBuf>,
    agent_timeout: Duration,
    connect_delay: Duration,
    /// How long each `DisplayPasskey` step lasts, so that a screen can show it.
    display_delay: Duration,
    /// Pairings in flight, by device path: waking one fails it with `AuthenticationCanceled`.
    cancels: HashMap<String, Arc<Notify>>,
    remote: Vec<(String, Result<(), String>)>,
    running: bool,
}

struct State {
    calls: Calls,
    inner: Mutex<Inner>,
}

impl State {
    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

/// A fake bluetoothd. Stopped, with its name, when dropped.
pub struct FakeBluez {
    service: Service,
    state: Arc<State>,
}

impl FakeBluez {
    /// Serves BlueZ on the private system bus at `address`, with no adapter. Panics on the real
    /// system bus.
    pub fn start(address: &str) -> FakeBluez {
        FakeBluez::try_start(address).unwrap_or_else(|err| panic!("{err}"))
    }

    /// Serves BlueZ on the private system bus at `address`, or refuses when the address leads to
    /// the real system bus (checked before anything connects).
    pub fn try_start(address: &str) -> Result<FakeBluez, RealSystemBus> {
        guard(address)?;
        let state = Arc::new(State {
            calls: Calls::default(),
            inner: Mutex::new(Inner {
                adapters: BTreeMap::new(),
                devices: BTreeMap::new(),
                sessions: BTreeMap::new(),
                agents: Vec::new(),
                refused_capabilities: BTreeSet::new(),
                rfkill: None,
                agent_timeout: Duration::from_secs(60),
                connect_delay: Duration::ZERO,
                display_delay: Duration::ZERO,
                cancels: HashMap::new(),
                remote: Vec::new(),
                running: false,
            }),
        });
        let mut service = Service::start(address, "the fake bluez", Ok);
        service.owns(NAME);
        let fake = FakeBluez { service, state };
        fake.start_serving();
        fake.watch_callers();
        Ok(fake)
    }

    /// The bus daemon tells when a caller leaves; its sessions and agents leave with it.
    fn watch_callers(&self) {
        let connection = self.service.connection().clone();
        let state = self.state.clone();
        self.service.spawn(async move {
            let Ok(dbus) = zbus::fdo::DBusProxy::new(&connection).await else {
                return;
            };
            let Ok(mut changes) = dbus.receive_name_owner_changed().await else {
                return;
            };
            while let Some(change) = changes.next().await {
                let Ok(args) = change.args() else { continue };
                if args.new_owner().is_some() || !args.name().as_str().starts_with(':') {
                    continue;
                }
                let sender = args.name().to_string();
                state.lock().agents.retain(|agent| agent.sender != sender);
                let adapters: Vec<String> = {
                    let mut inner = state.lock();
                    let mut touched = Vec::new();
                    for (hci, sessions) in inner.sessions.iter_mut() {
                        if sessions.remove(&sender) {
                            touched.push(hci.clone());
                        }
                    }
                    touched
                };
                for hci in adapters {
                    refresh_discovering(&connection, &state, &hci).await;
                }
            }
        });
    }

    fn start_serving(&self) {
        let connection = self.service.connection().clone();
        let state = self.state.clone();
        self.service
            .run(async move { serve_all(&connection, &state).await })
            .expect("cannot serve the fake bluez");
    }

    /// The calls so far, as text: `StartDiscovery hci0`, `Connect hci0/dev_AA_BB_…`, `Pair …`,
    /// `agent.RequestConfirmation …`. Never a PIN or a passkey.
    pub fn calls(&self) -> Vec<String> {
        self.state.calls.all()
    }

    /// Waits for a call that starts with `prefix`.
    pub fn wait_call(&self, prefix: &str) -> String {
        self.state.calls.wait(prefix, PATIENCE)
    }

    /// Serves another adapter (and announces it).
    pub fn add_adapter(&self, spec: AdapterSpec) {
        let connection = self.service.connection().clone();
        let state = self.state.clone();
        self.service
            .run(async move {
                let hci = spec.hci.clone();
                state.lock().adapters.insert(
                    hci.clone(),
                    AdapterData {
                        address: spec.address,
                        name: spec.name,
                        alias: None,
                        powered: spec.powered,
                        pairable: spec.pairable,
                        discoverable: false,
                        discovering: false,
                    },
                );
                let running = state.lock().running;
                if running {
                    register_adapter(&connection, &state, &hci).await?;
                }
                Ok::<_, zbus::Error>(())
            })
            .expect("cannot add the adapter");
    }

    /// Serves another device (and announces it).
    pub fn add_device(&self, spec: DeviceSpec) -> String {
        let connection = self.service.connection().clone();
        let state = self.state.clone();
        let path = device_path(&spec.adapter, &spec.address);
        let key = path.clone();
        self.service
            .run(async move {
                state.lock().devices.insert(
                    key.clone(),
                    DeviceData {
                        hci: spec.adapter.clone(),
                        spec,
                        fail_connect: None,
                        fail_pair: None,
                    },
                );
                let running = state.lock().running;
                if running {
                    register_device(&connection, &state, &key).await?;
                }
                Ok::<_, zbus::Error>(())
            })
            .expect("cannot add the device");
        path
    }

    /// Removes a device (and announces it: `InterfacesRemoved`), as BlueZ does when a cached
    /// device expires.
    pub fn remove_device(&self, path: &str) {
        let connection = self.service.connection().clone();
        let state = self.state.clone();
        let path = path.to_owned();
        self.service.run(async move {
            state.lock().devices.remove(&path);
            unregister_device(&connection, &path).await;
        });
    }

    /// Changes a device's RSSI (`None`: out of range) and announces it.
    pub fn set_rssi(&self, path: &str, rssi: Option<i16>) {
        self.change_device(path, &["RSSI"], move |device| device.spec.rssi = rssi);
    }

    /// Gives a device a name (`None`: BlueZ drops it) and announces `Name` and `Alias`.
    pub fn set_name(&self, path: &str, name: Option<&str>) {
        let name = name.map(str::to_owned);
        self.change_device(path, &["Name", "Alias"], move |device| device.spec.name = name);
    }

    /// Changes `Connected` as if the device did it by itself.
    pub fn set_connected(&self, path: &str, connected: bool) {
        self.change_device(path, &["Connected"], move |device| device.spec.connected = connected);
    }

    /// Changes `Paired` (and `Bonded`).
    pub fn set_paired(&self, path: &str, paired: bool) {
        self.change_device(path, &["Paired", "Bonded"], move |device| device.spec.paired = paired);
    }

    /// Changes the battery: `None` removes the `Battery1` interface.
    pub fn set_battery(&self, path: &str, battery: Option<u8>) {
        let connection = self.service.connection().clone();
        let state = self.state.clone();
        let path = path.to_owned();
        self.service.run(async move {
            let before = {
                let mut inner = state.lock();
                let Some(device) = inner.devices.get_mut(&path) else {
                    return;
                };
                let before = device.spec.battery;
                device.spec.battery = battery;
                before
            };
            match (before, battery) {
                (None, Some(_)) => {
                    let _ = connection
                        .object_server()
                        .at(path.as_str(), Battery::new(state.clone(), path.clone()))
                        .await;
                }
                (Some(_), None) => {
                    let _ = connection.object_server().remove::<Battery, _>(path.as_str()).await;
                }
                (Some(_), Some(_)) => {
                    emit(
                        &connection,
                        &path,
                        "org.bluez.Battery1",
                        vec![("Percentage", Value::U8(battery.unwrap()))],
                        &[],
                    )
                    .await;
                }
                (None, None) => {}
            }
        });
    }

    fn change_device(
        &self,
        path: &str,
        names: &'static [&'static str],
        change: impl FnOnce(&mut DeviceData) + Send + 'static,
    ) {
        let connection = self.service.connection().clone();
        let state = self.state.clone();
        let path = path.to_owned();
        self.service.run(async move {
            {
                let mut inner = state.lock();
                let Some(device) = inner.devices.get_mut(&path) else {
                    return;
                };
                change(device);
            }
            notify_device(&connection, &state, &path, names).await;
        });
    }

    /// Another program powers the adapter on or off (`Powered` changes on its own).
    pub fn set_powered_externally(&self, hci: &str, powered: bool) {
        let connection = self.service.connection().clone();
        let state = self.state.clone();
        let hci = hci.to_owned();
        self.service.run(async move {
            set_powered(&connection, &state, &hci, powered).await;
        });
    }

    /// The adapter's `Powered`.
    pub fn powered(&self, hci: &str) -> bool {
        self.state
            .lock()
            .adapters
            .get(hci)
            .is_some_and(|adapter| adapter.powered)
    }

    /// The adapter's `Discovering`.
    pub fn discovering(&self, hci: &str) -> bool {
        self.state
            .lock()
            .adapters
            .get(hci)
            .is_some_and(|adapter| adapter.discovering)
    }

    /// The unique names that hold a discovery session on `hci`.
    pub fn sessions(&self, hci: &str) -> Vec<String> {
        self.state
            .lock()
            .sessions
            .get(hci)
            .map(|sessions| sessions.iter().cloned().collect())
            .unwrap_or_default()
    }

    /// A device's flags, as the fake holds them.
    pub fn device(&self, path: &str) -> Option<DeviceView> {
        self.state.lock().devices.get(path).map(|device| DeviceView {
            paired: device.spec.paired,
            trusted: device.spec.trusted,
            connected: device.spec.connected,
            blocked: device.spec.blocked,
            rssi: device.spec.rssi,
        })
    }

    /// Whether the fake serves `path` at the moment.
    pub fn has_device(&self, path: &str) -> bool {
        self.state.lock().devices.contains_key(path)
    }

    /// The agents registered now, in order.
    pub fn agents(&self) -> Vec<AgentRegistration> {
        self.state.lock().agents.clone()
    }

    /// Makes `RegisterAgent` refuse `capability` with `InvalidArguments`.
    pub fn refuse_capability(&self, capability: &str) {
        self.state.lock().refused_capabilities.insert(capability.to_owned());
    }

    /// The next `Connect()` of `path` fails with the error `name` (`org.bluez.Error.NotReady`, …),
    /// once.
    pub fn fail_connect(&self, path: &str, name: &str) {
        if let Some(device) = self.state.lock().devices.get_mut(path) {
            device.fail_connect = Some(name.to_owned());
        }
    }

    /// The next `Pair()` of `path` fails with the error `name`, once.
    pub fn fail_pair(&self, path: &str, name: &str) {
        if let Some(device) = self.state.lock().devices.get_mut(path) {
            device.fail_pair = Some(name.to_owned());
        }
    }

    /// How long `Connect()` takes before it answers (zero by default).
    pub fn set_connect_delay(&self, delay: Duration) {
        self.state.lock().connect_delay = delay;
    }

    /// How long each step of a `DisplayPasskey` pairing lasts (zero by default).
    pub fn set_display_delay(&self, delay: Duration) {
        self.state.lock().display_delay = delay;
    }

    /// How long bluetoothd waits for the agent before it gives up (60 s by default): `Pair()`
    /// fails with `AuthenticationTimeout` and the agent's `Cancel()` is called.
    pub fn set_agent_timeout(&self, timeout: Duration) {
        self.state.lock().agent_timeout = timeout;
    }

    /// Changes how a device pairs from now on.
    pub fn set_pair_script(&self, path: &str, script: PairScript) {
        if let Some(device) = self.state.lock().devices.get_mut(path) {
            device.spec.pair_script = script;
        }
    }

    /// bluetoothd cancels what is in flight: every agent's `Cancel()` is called and each pairing
    /// fails with `AuthenticationCanceled`.
    pub fn cancel_from_bluetoothd(&self) {
        let cancels: Vec<Arc<Notify>> = self.state.lock().cancels.values().cloned().collect();
        if cancels.is_empty() {
            let connection = self.service.connection().clone();
            let state = self.state.clone();
            self.service
                .run(async move { cancel_agents(&connection, &state).await });
        }
        for cancel in cancels {
            cancel.notify_one();
        }
    }

    /// A nearby device pairs with the computer: `script` runs against the agent with no `Pair()`
    /// in flight. The outcome is read with [`FakeBluez::wait_remote_result`].
    pub fn remote_pairing(&self, path: &str, script: PairScript) {
        let connection = self.service.connection().clone();
        let state = self.state.clone();
        let path = path.to_owned();
        self.service.spawn(async move {
            let result = run_session(&connection, &state, &path, script.clone()).await;
            if result.is_ok() && !matches!(script, PairScript::ServiceAuthorization { .. }) {
                {
                    let mut inner = state.lock();
                    if let Some(device) = inner.devices.get_mut(&path) {
                        device.spec.paired = true;
                    }
                }
                notify_device(&connection, &state, &path, &["Paired", "Bonded"]).await;
            }
            let outcome = result.map_err(|err| error_name(&err));
            state.lock().remote.push((path, outcome));
        });
    }

    /// Waits for a remote pairing of `path` to end: `Ok`, or the name of the error bluetoothd
    /// would have answered the device with.
    pub fn wait_remote_result(&self, path: &str) -> Result<(), String> {
        crate::wait_until(&format!("the remote pairing of {path}"), PATIENCE, || {
            let mut inner = self.state.lock();
            let index = inner.remote.iter().position(|(candidate, _)| candidate == path)?;
            Some(inner.remote.remove(index).1)
        })
    }

    /// The registered agents lose their connection (the program that registered them left the
    /// bus): bluetoothd forgets them.
    pub fn drop_agent_connection(&self) {
        self.state.lock().agents.clear();
    }

    /// Points the fake at the file the helper reads as `/dev/rfkill` (`SKARN_PANEL_RFKILL`). The
    /// file gets one `ADD` event for a Bluetooth switch, unblocked.
    pub fn use_rfkill(&self, path: PathBuf) {
        write_rfkill(&path, false, false);
        self.state.lock().rfkill = Some(path);
    }

    /// Blocks or unblocks the Bluetooth switch in the rfkill file, and, when blocking, powers the
    /// adapters off (what the kernel and bluetoothd do together).
    pub fn set_rfkill(&self, soft: bool, hard: bool) {
        let path = self.state.lock().rfkill.clone().expect("use_rfkill first");
        write_rfkill(&path, soft, hard);
        if soft || hard {
            let connection = self.service.connection().clone();
            let state = self.state.clone();
            self.service.run(async move {
                let names: Vec<String> = state.lock().adapters.keys().cloned().collect();
                for hci in names {
                    set_powered(&connection, &state, &hci, false).await;
                }
            });
        }
    }

    /// bluetoothd exits: the name is released, every object goes, sessions and agent
    /// registrations with them. The adapters and devices are remembered for [`FakeBluez::start`].
    pub fn stop(&self) {
        let connection = self.service.connection().clone();
        let state = self.state.clone();
        self.service.run(async move {
            if let Ok(name) = zbus::names::WellKnownName::try_from(NAME) {
                let _ = connection.release_name(name).await;
            }
            unserve_all(&connection, &state).await;
        });
    }

    /// bluetoothd starts again, with the adapters and devices it had.
    pub fn start_again(&self) {
        self.start_serving();
    }
}

// ---------------------------------------------------------------------------------------------
// Serving
// ---------------------------------------------------------------------------------------------

async fn serve_all(connection: &Connection, state: &Arc<State>) -> zbus::Result<()> {
    let server = connection.object_server();
    server.at(ROOT_PATH, ObjectManager).await?;
    server.at(MANAGER_PATH, AgentManager { state: state.clone() }).await?;
    let adapters: Vec<String> = state.lock().adapters.keys().cloned().collect();
    for hci in adapters {
        register_adapter(connection, state, &hci).await?;
    }
    let devices: Vec<String> = state.lock().devices.keys().cloned().collect();
    for path in devices {
        register_device(connection, state, &path).await?;
    }
    state.lock().running = true;
    connection.request_name(NAME).await?;
    Ok(())
}

async fn unserve_all(connection: &Connection, state: &Arc<State>) {
    let (adapters, devices): (Vec<String>, Vec<String>) = {
        let mut inner = state.lock();
        inner.running = false;
        inner.sessions.clear();
        inner.agents.clear();
        for adapter in inner.adapters.values_mut() {
            adapter.discovering = false;
        }
        (
            inner.adapters.keys().cloned().collect(),
            inner.devices.keys().cloned().collect(),
        )
    };
    for path in devices {
        unregister_device(connection, &path).await;
    }
    let server = connection.object_server();
    for hci in adapters {
        let _ = server.remove::<Adapter, _>(adapter_path(&hci).as_str()).await;
    }
    let _ = server.remove::<AgentManager, _>(MANAGER_PATH).await;
    // The ObjectManager at the root stays: zbus cannot take the root node away, and with no name
    // nobody asks it.
}

async fn register_adapter(connection: &Connection, state: &Arc<State>, hci: &str) -> zbus::Result<()> {
    connection
        .object_server()
        .at(
            adapter_path(hci),
            Adapter {
                state: state.clone(),
                hci: hci.to_owned(),
            },
        )
        .await?;
    Ok(())
}

async fn register_device(connection: &Connection, state: &Arc<State>, path: &str) -> zbus::Result<()> {
    let server = connection.object_server();
    server
        .at(
            path,
            Device {
                state: state.clone(),
                path: path.to_owned(),
            },
        )
        .await?;
    let battery = state.lock().devices.get(path).and_then(|device| device.spec.battery);
    if battery.is_some() {
        server.at(path, Battery::new(state.clone(), path.to_owned())).await?;
    }
    Ok(())
}

async fn unregister_device(connection: &Connection, path: &str) {
    let server = connection.object_server();
    let _ = server.remove::<Battery, _>(path).await;
    let _ = server.remove::<Device, _>(path).await;
}

/// Sends `PropertiesChanged` for `interface` on `path`.
async fn emit(
    connection: &Connection,
    path: &str,
    interface: &'static str,
    changed: Vec<(&'static str, Value<'static>)>,
    invalidated: &[&'static str],
) {
    let Ok(emitter) = SignalEmitter::new(connection, path.to_owned()) else {
        return;
    };
    let changed: HashMap<&str, Value<'_>> = changed.into_iter().collect();
    let _ = zbus::fdo::Properties::properties_changed(
        &emitter,
        InterfaceName::from_static_str_unchecked(interface),
        changed,
        std::borrow::Cow::Borrowed(invalidated),
    )
    .await;
}

fn device_value(device: &DeviceData, name: &str) -> Option<Value<'static>> {
    let spec = &device.spec;
    Some(match name {
        "Address" => Value::from(spec.address.clone()),
        "AddressType" => Value::from("public".to_owned()),
        "Name" => Value::from(spec.name.clone()?),
        "Alias" => Value::from(device.alias()),
        "Icon" => Value::from(spec.icon.clone()?),
        "Class" => Value::U32(spec.class?),
        "Appearance" => Value::U16(spec.appearance?),
        "UUIDs" => Value::from(spec.uuids.clone()),
        "Paired" | "Bonded" => Value::Bool(spec.paired),
        "Connected" => Value::Bool(spec.connected),
        "Trusted" => Value::Bool(spec.trusted),
        "Blocked" => Value::Bool(spec.blocked),
        "RSSI" => Value::I16(spec.rssi?),
        _ => return None,
    })
}

async fn notify_device(connection: &Connection, state: &Arc<State>, path: &str, names: &[&'static str]) {
    let (changed, invalidated) = {
        let inner = state.lock();
        let Some(device) = inner.devices.get(path) else {
            return;
        };
        let mut changed = Vec::new();
        let mut invalidated = Vec::new();
        for name in names {
            match device_value(device, name) {
                Some(value) => changed.push((*name, value)),
                None => invalidated.push(*name),
            }
        }
        (changed, invalidated)
    };
    emit(connection, path, "org.bluez.Device1", changed, &invalidated).await;
}

async fn set_powered(connection: &Connection, state: &Arc<State>, hci: &str, powered: bool) {
    let changed = {
        let mut inner = state.lock();
        let Some(adapter) = inner.adapters.get_mut(hci) else {
            return;
        };
        let changed = adapter.powered != powered;
        adapter.powered = powered;
        if !powered {
            adapter.discovering = false;
            inner.sessions.remove(hci);
        }
        changed
    };
    if changed {
        emit(
            connection,
            &adapter_path(hci),
            "org.bluez.Adapter1",
            vec![("Powered", Value::Bool(powered))],
            &[],
        )
        .await;
        if !powered {
            emit(
                connection,
                &adapter_path(hci),
                "org.bluez.Adapter1",
                vec![("Discovering", Value::Bool(false))],
                &[],
            )
            .await;
        }
    }
}

/// Makes `Discovering` agree with the sessions, announcing a change.
async fn refresh_discovering(connection: &Connection, state: &Arc<State>, hci: &str) {
    let now = {
        let mut inner = state.lock();
        let held = inner.sessions.get(hci).is_some_and(|sessions| !sessions.is_empty());
        let Some(adapter) = inner.adapters.get_mut(hci) else {
            return;
        };
        if adapter.discovering == held {
            return;
        }
        adapter.discovering = held;
        held
    };
    emit(
        connection,
        &adapter_path(hci),
        "org.bluez.Adapter1",
        vec![("Discovering", Value::Bool(now))],
        &[],
    )
    .await;
}

// ---------------------------------------------------------------------------------------------
// Errors
// ---------------------------------------------------------------------------------------------

/// bluetoothd's errors, by their real names.
#[derive(Debug, zbus::DBusError)]
#[zbus(prefix = "org.bluez.Error")]
enum Error {
    #[zbus(error)]
    ZBus(zbus::Error),
    Failed(String),
    NotReady(String),
    NotAvailable(String),
    NotSupported(String),
    NotConnected(String),
    AlreadyConnected(String),
    AlreadyExists(String),
    DoesNotExist(String),
    InProgress(String),
    InvalidArguments(String),
    AuthenticationFailed(String),
    AuthenticationCanceled(String),
    AuthenticationRejected(String),
    AuthenticationTimeout(String),
    ConnectionAttemptFailed(String),
}

impl Error {
    /// The error called `name` (`org.bluez.Error.NotReady`), with a message.
    fn named(name: &str, message: &str) -> Error {
        let message = message.to_owned();
        match name.rsplit('.').next().unwrap_or(name) {
            "NotReady" => Error::NotReady(message),
            "NotAvailable" => Error::NotAvailable(message),
            "NotSupported" => Error::NotSupported(message),
            "NotConnected" => Error::NotConnected(message),
            "AlreadyConnected" => Error::AlreadyConnected(message),
            "AlreadyExists" => Error::AlreadyExists(message),
            "DoesNotExist" => Error::DoesNotExist(message),
            "InProgress" => Error::InProgress(message),
            "InvalidArguments" => Error::InvalidArguments(message),
            "AuthenticationFailed" => Error::AuthenticationFailed(message),
            "AuthenticationCanceled" => Error::AuthenticationCanceled(message),
            "AuthenticationRejected" => Error::AuthenticationRejected(message),
            "AuthenticationTimeout" => Error::AuthenticationTimeout(message),
            "ConnectionAttemptFailed" => Error::ConnectionAttemptFailed(message),
            _ => Error::Failed(message),
        }
    }
}

/// The name an error goes out under.
fn error_name(error: &Error) -> String {
    use zbus::DBusError;
    error.name().to_string()
}

// ---------------------------------------------------------------------------------------------
// The interfaces
// ---------------------------------------------------------------------------------------------

struct AgentManager {
    state: Arc<State>,
}

#[interface(name = "org.bluez.AgentManager1")]
impl AgentManager {
    fn register_agent(
        &self,
        agent: OwnedObjectPath,
        capability: String,
        #[zbus(header)] header: Header<'_>,
    ) -> Result<(), Error> {
        self.state.calls.push(format!("RegisterAgent {capability}"));
        let sender = header.sender().map(|sender| sender.to_string()).unwrap_or_default();
        let mut inner = self.state.lock();
        const KNOWN: [&str; 6] = [
            "",
            "DisplayOnly",
            "DisplayYesNo",
            "KeyboardOnly",
            "NoInputNoOutput",
            "KeyboardDisplay",
        ];
        if !KNOWN.contains(&capability.as_str()) || inner.refused_capabilities.contains(&capability) {
            return Err(Error::InvalidArguments("Invalid capability".into()));
        }
        if inner
            .agents
            .iter()
            .any(|registered| registered.sender == sender && registered.path == agent.as_str())
        {
            return Err(Error::AlreadyExists("Agent already exists".into()));
        }
        inner.agents.push(AgentRegistration {
            sender,
            path: agent.to_string(),
            capability,
            default: false,
        });
        Ok(())
    }

    fn unregister_agent(&self, agent: OwnedObjectPath, #[zbus(header)] header: Header<'_>) -> Result<(), Error> {
        self.state.calls.push("UnregisterAgent");
        let sender = header.sender().map(|sender| sender.to_string()).unwrap_or_default();
        let mut inner = self.state.lock();
        let before = inner.agents.len();
        inner
            .agents
            .retain(|registered| !(registered.sender == sender && registered.path == agent.as_str()));
        if inner.agents.len() == before {
            return Err(Error::DoesNotExist("Does Not Exist".into()));
        }
        Ok(())
    }

    fn request_default_agent(&self, agent: OwnedObjectPath, #[zbus(header)] header: Header<'_>) -> Result<(), Error> {
        self.state.calls.push("RequestDefaultAgent");
        let sender = header.sender().map(|sender| sender.to_string()).unwrap_or_default();
        let mut inner = self.state.lock();
        if !inner
            .agents
            .iter()
            .any(|registered| registered.sender == sender && registered.path == agent.as_str())
        {
            return Err(Error::DoesNotExist("Does Not Exist".into()));
        }
        for registered in &mut inner.agents {
            registered.default = registered.sender == sender && registered.path == agent.as_str();
        }
        Ok(())
    }
}

struct Adapter {
    state: Arc<State>,
    hci: String,
}

impl Adapter {
    fn read<T>(&self, get: impl FnOnce(&AdapterData) -> T) -> T {
        let inner = self.state.lock();
        get(inner.adapters.get(&self.hci).expect("an adapter that exists"))
    }
}

#[interface(name = "org.bluez.Adapter1")]
impl Adapter {
    #[zbus(property)]
    fn address(&self) -> String {
        self.read(|adapter| adapter.address.clone())
    }

    #[zbus(property)]
    fn address_type(&self) -> String {
        "public".to_owned()
    }

    #[zbus(property)]
    fn name(&self) -> String {
        self.read(|adapter| adapter.name.clone())
    }

    #[zbus(property)]
    fn alias(&self) -> String {
        self.read(|adapter| adapter.alias.clone().unwrap_or_else(|| adapter.name.clone()))
    }

    #[zbus(property)]
    fn set_alias(&mut self, alias: String) {
        let mut inner = self.state.lock();
        if let Some(adapter) = inner.adapters.get_mut(&self.hci) {
            adapter.alias = Some(alias);
        }
    }

    #[zbus(property)]
    fn powered(&self) -> bool {
        self.read(|adapter| adapter.powered)
    }

    #[zbus(property)]
    async fn set_powered(
        &mut self,
        powered: bool,
        #[zbus(connection)] connection: &Connection,
    ) -> zbus::fdo::Result<()> {
        self.state.calls.push(format!("SetPowered {} {powered}", self.hci));
        {
            let mut inner = self.state.lock();
            if powered && inner.rfkill.as_ref().is_some_and(|path| rfkill_blocked(path)) {
                return Err(zbus::fdo::Error::Failed("Blocked through rfkill".into()));
            }
            let hci = self.hci.clone();
            if let Some(adapter) = inner.adapters.get_mut(&hci) {
                adapter.powered = powered;
            }
            if !powered {
                inner.sessions.remove(&hci);
            }
        }
        refresh_discovering(connection, &self.state, &self.hci).await;
        Ok(())
    }

    #[zbus(property)]
    fn discoverable(&self) -> bool {
        self.read(|adapter| adapter.discoverable)
    }

    #[zbus(property)]
    fn set_discoverable(&mut self, discoverable: bool) {
        let mut inner = self.state.lock();
        if let Some(adapter) = inner.adapters.get_mut(&self.hci) {
            adapter.discoverable = discoverable;
        }
    }

    #[zbus(property)]
    fn pairable(&self) -> bool {
        self.read(|adapter| adapter.pairable)
    }

    #[zbus(property)]
    fn set_pairable(&mut self, pairable: bool) {
        let mut inner = self.state.lock();
        if let Some(adapter) = inner.adapters.get_mut(&self.hci) {
            adapter.pairable = pairable;
        }
    }

    #[zbus(property)]
    fn discovering(&self) -> bool {
        self.read(|adapter| adapter.discovering)
    }

    #[zbus(property, name = "UUIDs")]
    fn uuids(&self) -> Vec<String> {
        Vec::new()
    }

    async fn start_discovery(
        &self,
        #[zbus(header)] header: Header<'_>,
        #[zbus(connection)] connection: &Connection,
    ) -> Result<(), Error> {
        self.state.calls.push(format!("StartDiscovery {}", self.hci));
        let sender = header.sender().map(|sender| sender.to_string()).unwrap_or_default();
        {
            let mut inner = self.state.lock();
            if !self.read_locked(&inner, |adapter| adapter.powered) {
                return Err(Error::NotReady("Resource Not Ready".into()));
            }
            if !inner.sessions.entry(self.hci.clone()).or_default().insert(sender) {
                return Err(Error::InProgress("Operation already in progress".into()));
            }
        }
        refresh_discovering(connection, &self.state, &self.hci).await;
        Ok(())
    }

    async fn stop_discovery(
        &self,
        #[zbus(header)] header: Header<'_>,
        #[zbus(connection)] connection: &Connection,
    ) -> Result<(), Error> {
        self.state.calls.push(format!("StopDiscovery {}", self.hci));
        let sender = header.sender().map(|sender| sender.to_string()).unwrap_or_default();
        {
            let mut inner = self.state.lock();
            let removed = inner
                .sessions
                .get_mut(&self.hci)
                .is_some_and(|sessions| sessions.remove(&sender));
            if !removed {
                return Err(Error::Failed("No discovery started".into()));
            }
        }
        refresh_discovering(connection, &self.state, &self.hci).await;
        Ok(())
    }

    fn set_discovery_filter(&self, _filter: HashMap<String, zbus::zvariant::OwnedValue>) {
        self.state.calls.push(format!("SetDiscoveryFilter {}", self.hci));
    }

    async fn remove_device(
        &self,
        device: OwnedObjectPath,
        #[zbus(connection)] connection: &Connection,
    ) -> Result<(), Error> {
        self.state
            .calls
            .push(format!("RemoveDevice {}", short(device.as_str())));
        let removed = self.state.lock().devices.remove(device.as_str()).is_some();
        if !removed {
            return Err(Error::DoesNotExist("Does Not Exist".into()));
        }
        unregister_device(connection, device.as_str()).await;
        Ok(())
    }
}

impl Adapter {
    fn read_locked<T>(&self, inner: &Inner, get: impl FnOnce(&AdapterData) -> T) -> T {
        get(inner.adapters.get(&self.hci).expect("an adapter that exists"))
    }
}

struct Device {
    state: Arc<State>,
    path: String,
}

impl Device {
    fn read<T>(&self, get: impl FnOnce(&DeviceData) -> T) -> T {
        let inner = self.state.lock();
        get(inner.devices.get(&self.path).expect("a device that exists"))
    }

    fn write(&self, change: impl FnOnce(&mut DeviceData)) {
        if let Some(device) = self.state.lock().devices.get_mut(&self.path) {
            change(device);
        }
    }
}

#[interface(name = "org.bluez.Device1")]
impl Device {
    #[zbus(property)]
    fn address(&self) -> String {
        self.read(|device| device.spec.address.clone())
    }

    #[zbus(property)]
    fn address_type(&self) -> String {
        "public".to_owned()
    }

    #[zbus(property)]
    fn name(&self) -> zbus::fdo::Result<String> {
        self.read(|device| device.spec.name.clone())
            .ok_or_else(|| zbus::fdo::Error::Failed("no name".into()))
    }

    #[zbus(property)]
    fn alias(&self) -> String {
        self.read(DeviceData::alias)
    }

    #[zbus(property)]
    fn set_alias(&mut self, alias: String) {
        self.write(|device| device.spec.alias = Some(alias));
    }

    #[zbus(property)]
    fn icon(&self) -> zbus::fdo::Result<String> {
        self.read(|device| device.spec.icon.clone())
            .ok_or_else(|| zbus::fdo::Error::Failed("no icon".into()))
    }

    #[zbus(property)]
    fn class(&self) -> zbus::fdo::Result<u32> {
        self.read(|device| device.spec.class)
            .ok_or_else(|| zbus::fdo::Error::Failed("no class".into()))
    }

    #[zbus(property)]
    fn appearance(&self) -> zbus::fdo::Result<u16> {
        self.read(|device| device.spec.appearance)
            .ok_or_else(|| zbus::fdo::Error::Failed("no appearance".into()))
    }

    #[zbus(property, name = "UUIDs")]
    fn uuids(&self) -> Vec<String> {
        self.read(|device| device.spec.uuids.clone())
    }

    #[zbus(property)]
    fn paired(&self) -> bool {
        self.read(|device| device.spec.paired)
    }

    #[zbus(property)]
    fn bonded(&self) -> bool {
        self.read(|device| device.spec.paired)
    }

    #[zbus(property)]
    fn connected(&self) -> bool {
        self.read(|device| device.spec.connected)
    }

    #[zbus(property)]
    fn trusted(&self) -> bool {
        self.read(|device| device.spec.trusted)
    }

    #[zbus(property)]
    fn set_trusted(&mut self, trusted: bool) {
        self.state
            .calls
            .push(format!("SetTrusted {} {trusted}", short(&self.path)));
        self.write(|device| device.spec.trusted = trusted);
    }

    #[zbus(property)]
    fn blocked(&self) -> bool {
        self.read(|device| device.spec.blocked)
    }

    #[zbus(property)]
    fn set_blocked(&mut self, blocked: bool) {
        self.write(|device| device.spec.blocked = blocked);
    }

    #[zbus(property)]
    fn adapter(&self) -> OwnedObjectPath {
        let hci = self.read(|device| device.hci.clone());
        OwnedObjectPath::try_from(adapter_path(&hci)).expect("an object path")
    }

    // BlueZ's name is `RSSI`; zbus would serve `Rssi`.
    #[zbus(property, name = "RSSI")]
    fn rssi(&self) -> zbus::fdo::Result<i16> {
        self.read(|device| device.spec.rssi)
            .ok_or_else(|| zbus::fdo::Error::Failed("no rssi".into()))
    }

    async fn connect(&self, #[zbus(connection)] connection: &Connection) -> Result<(), Error> {
        self.state.calls.push(format!("Connect {}", short(&self.path)));
        let (failure, delay) = {
            let mut inner = self.state.lock();
            let delay = inner.connect_delay;
            let device = inner.devices.get_mut(&self.path).expect("a device that exists");
            (device.fail_connect.take(), delay)
        };
        if !delay.is_zero() {
            tokio::time::sleep(delay).await;
        }
        if let Some(name) = failure {
            return Err(Error::named(
                &name,
                if name.ends_with("Failed") { "Host is down" } else { "" },
            ));
        }
        if self.read(|device| device.spec.connected) {
            return Err(Error::AlreadyConnected("Already Connected".into()));
        }
        self.write(|device| device.spec.connected = true);
        notify_device(connection, &self.state, &self.path, &["Connected"]).await;
        Ok(())
    }

    async fn disconnect(&self, #[zbus(connection)] connection: &Connection) -> Result<(), Error> {
        self.state.calls.push(format!("Disconnect {}", short(&self.path)));
        if !self.read(|device| device.spec.connected) {
            return Err(Error::NotConnected("Not Connected".into()));
        }
        self.write(|device| device.spec.connected = false);
        notify_device(connection, &self.state, &self.path, &["Connected"]).await;
        Ok(())
    }

    async fn pair(&self, #[zbus(connection)] connection: &Connection) -> Result<(), Error> {
        self.state.calls.push(format!("Pair {}", short(&self.path)));
        let (script, failure, paired) = {
            let mut inner = self.state.lock();
            let device = inner.devices.get_mut(&self.path).expect("a device that exists");
            (
                device.spec.pair_script.clone(),
                device.fail_pair.take(),
                device.spec.paired,
            )
        };
        if paired {
            return Err(Error::AlreadyExists("Already Exists".into()));
        }
        if let Some(name) = failure {
            return Err(Error::named(&name, "Authentication Failed"));
        }
        run_session(connection, &self.state, &self.path, script).await?;
        self.write(|device| device.spec.paired = true);
        notify_device(connection, &self.state, &self.path, &["Paired", "Bonded"]).await;
        Ok(())
    }

    async fn cancel_pairing(&self) -> Result<(), Error> {
        self.state.calls.push(format!("CancelPairing {}", short(&self.path)));
        let cancel = self.state.lock().cancels.get(&self.path).cloned();
        match cancel {
            Some(cancel) => {
                cancel.notify_one();
                Ok(())
            }
            None => Err(Error::DoesNotExist("Does Not Exist".into())),
        }
    }
}

/// `Battery1`, on the device's own path.
struct Battery {
    state: Arc<State>,
    path: String,
}

impl Battery {
    fn new(state: Arc<State>, path: String) -> Battery {
        Battery { state, path }
    }
}

#[interface(name = "org.bluez.Battery1")]
impl Battery {
    #[zbus(property)]
    fn percentage(&self) -> u8 {
        self.state
            .lock()
            .devices
            .get(&self.path)
            .and_then(|device| device.spec.battery)
            .unwrap_or(0)
    }
}

/// `hci0/dev_AA_BB_CC_DD_EE_FF` from a device's object path: what the call records say.
fn short(path: &str) -> &str {
    path.strip_prefix("/org/bluez/").unwrap_or(path)
}

// ---------------------------------------------------------------------------------------------
// The agent's side
// ---------------------------------------------------------------------------------------------

/// What bluetoothd calls on an agent.
#[proxy(interface = "org.bluez.Agent1", gen_blocking = false)]
trait Agent1 {
    fn request_pin_code(&self, device: &ObjectPath<'_>) -> zbus::Result<String>;
    fn display_pin_code(&self, device: &ObjectPath<'_>, pincode: &str) -> zbus::Result<()>;
    fn request_passkey(&self, device: &ObjectPath<'_>) -> zbus::Result<u32>;
    fn display_passkey(&self, device: &ObjectPath<'_>, passkey: u32, entered: u16) -> zbus::Result<()>;
    fn request_confirmation(&self, device: &ObjectPath<'_>, passkey: u32) -> zbus::Result<()>;
    fn request_authorization(&self, device: &ObjectPath<'_>) -> zbus::Result<()>;
    fn authorize_service(&self, device: &ObjectPath<'_>, uuid: &str) -> zbus::Result<()>;
    fn cancel(&self) -> zbus::Result<()>;
}

async fn agent_proxy(connection: &Connection, state: &State) -> Option<Agent1Proxy<'static>> {
    let registration = {
        let inner = state.lock();
        inner
            .agents
            .iter()
            .find(|agent| agent.default)
            .or_else(|| inner.agents.first())
            .cloned()?
    };
    Agent1Proxy::builder(connection)
        .destination(registration.sender)
        .ok()?
        .path(registration.path)
        .ok()?
        .cache_properties(zbus::proxy::CacheProperties::No)
        .build()
        .await
        .ok()
}

/// Calls every registered agent's `Cancel()`.
async fn cancel_agents(connection: &Connection, state: &Arc<State>) {
    let registrations: Vec<AgentRegistration> = state.lock().agents.clone();
    for registration in registrations {
        state.calls.push("agent.Cancel");
        let Ok(builder) = Agent1Proxy::builder(connection).destination(registration.sender) else {
            continue;
        };
        let Ok(builder) = builder.path(registration.path) else {
            continue;
        };
        if let Ok(proxy) = builder.cache_properties(zbus::proxy::CacheProperties::No).build().await {
            let _ = proxy.cancel().await;
        }
    }
}

/// The error a failed agent call means for the pairing.
fn agent_error(error: &zbus::Error) -> Error {
    match error {
        zbus::Error::MethodError(name, ..) if name.as_str().ends_with(".Rejected") => {
            Error::AuthenticationRejected("Authentication Rejected".into())
        }
        zbus::Error::MethodError(name, ..) if name.as_str().ends_with(".Canceled") => {
            Error::AuthenticationCanceled("Authentication Canceled".into())
        }
        _ => Error::AuthenticationFailed("Authentication Failed".into()),
    }
}

/// Runs `script` against the registered agent, as one pairing: cancellable (`CancelPairing`,
/// [`FakeBluez::cancel_from_bluetoothd`]) and limited by the agent timeout.
async fn run_session(connection: &Connection, state: &Arc<State>, path: &str, script: PairScript) -> Result<(), Error> {
    let cancel = Arc::new(Notify::new());
    state.lock().cancels.insert(path.to_owned(), cancel.clone());
    let timeout = state.lock().agent_timeout;
    let outcome = tokio::select! {
        outcome = tokio::time::timeout(timeout, run_script(connection, state, path, &script)) => match outcome {
            Ok(result) => result,
            Err(_) => {
                cancel_agents(connection, state).await;
                Err(Error::AuthenticationTimeout("Authentication Timeout".into()))
            }
        },
        _ = cancel.notified() => {
            cancel_agents(connection, state).await;
            Err(Error::AuthenticationCanceled("Authentication Canceled".into()))
        }
    };
    state.lock().cancels.remove(path);
    outcome
}

async fn run_script(connection: &Connection, state: &Arc<State>, path: &str, script: &PairScript) -> Result<(), Error> {
    if *script == PairScript::JustWorks {
        return Ok(());
    }
    let Some(agent) = agent_proxy(connection, state).await else {
        return Err(Error::AuthenticationCanceled("No agent".into()));
    };
    let device = ObjectPath::try_from(path).expect("an object path");
    let record = |what: &str| state.calls.push(format!("agent.{what} {}", short(path)));
    match script {
        PairScript::JustWorks => Ok(()),
        PairScript::NumericComparison { passkey } => {
            record("RequestConfirmation");
            agent
                .request_confirmation(&device, *passkey)
                .await
                .map_err(|err| agent_error(&err))
        }
        PairScript::Passkey { expect } => {
            record("RequestPasskey");
            let typed = agent.request_passkey(&device).await.map_err(|err| agent_error(&err))?;
            if typed == *expect {
                Ok(())
            } else {
                state.calls.push("agent.RequestPasskey wrong");
                Err(Error::AuthenticationFailed("Authentication Failed".into()))
            }
        }
        PairScript::PinCode { expect } => {
            record("RequestPinCode");
            let typed = agent.request_pin_code(&device).await.map_err(|err| agent_error(&err))?;
            if typed == *expect {
                Ok(())
            } else {
                state.calls.push("agent.RequestPinCode wrong");
                Err(Error::AuthenticationFailed("Authentication Failed".into()))
            }
        }
        PairScript::DisplayPasskey { passkey, steps } => {
            record("DisplayPasskey");
            for entered in 0..=*steps {
                agent
                    .display_passkey(&device, *passkey, entered)
                    .await
                    .map_err(|err| agent_error(&err))?;
                let pause = state.lock().display_delay;
                if !pause.is_zero() {
                    tokio::time::sleep(pause).await;
                }
            }
            Ok(())
        }
        PairScript::DisplayPin { pin } => {
            record("DisplayPinCode");
            agent
                .display_pin_code(&device, pin)
                .await
                .map_err(|err| agent_error(&err))
        }
        PairScript::Authorization => {
            record("RequestAuthorization");
            agent
                .request_authorization(&device)
                .await
                .map_err(|err| agent_error(&err))
        }
        PairScript::ServiceAuthorization { uuid } => {
            record("AuthorizeService");
            agent
                .authorize_service(&device, uuid)
                .await
                .map_err(|err| agent_error(&err))
        }
    }
}

// ---------------------------------------------------------------------------------------------
// rfkill
// ---------------------------------------------------------------------------------------------

/// The Bluetooth switch as the rfkill file holds it: one `ADD` event, `soft` and `hard`. The
/// layout is the kernel's (`struct rfkill_event`): the index, the type (2: Bluetooth), the
/// operation (0: add), the two blocks.
fn write_rfkill(path: &std::path::Path, soft: bool, hard: bool) {
    let mut event = [0u8; 8];
    event[4] = 2;
    event[6] = u8::from(soft);
    event[7] = u8::from(hard);
    std::fs::write(path, event).expect("cannot write the rfkill file");
}

/// Whether the file's events leave the Bluetooth switch blocked: the helper appends a
/// `CHANGE_ALL` event (operation 3) to unblock.
fn rfkill_blocked(path: &std::path::Path) -> bool {
    let Ok(bytes) = std::fs::read(path) else {
        return false;
    };
    let (mut soft, mut hard) = (false, false);
    for event in bytes.chunks_exact(8) {
        let (kind, op) = (event[4], event[5]);
        match op {
            0 | 2 if kind == 2 => (soft, hard) = (event[6] != 0, event[7] != 0),
            3 if kind == 2 || kind == 0 => soft = event[6] != 0,
            _ => {}
        }
    }
    soft || hard
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_real_system_bus_is_refused() {
        assert!(guard("unix:path=/run/dbus/system_bus_socket").is_err());
        assert!(guard("unix:path=/var/run/dbus/system_bus_socket").is_err());
        assert!(guard("unix:path=/tmp/private-bus/socket").is_ok());
    }

    #[test]
    fn paths_and_the_dashed_alias_follow_bluez_scheme() {
        assert_eq!(
            device_path("hci0", "AA:BB:CC:DD:EE:FF"),
            "/org/bluez/hci0/dev_AA_BB_CC_DD_EE_FF"
        );
        assert_eq!(dashed("AA:BB:CC:DD:EE:FF"), "AA-BB-CC-DD-EE-FF");
        assert_eq!(short("/org/bluez/hci0/dev_AA"), "hci0/dev_AA");
    }

    #[test]
    fn rfkill_events_are_read_as_the_kernel_writes_them() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("rfkill");
        write_rfkill(&file, false, false);
        assert!(!rfkill_blocked(&file));
        write_rfkill(&file, true, false);
        assert!(rfkill_blocked(&file));
        // The helper's unblock is one more event, CHANGE_ALL for Bluetooth, soft off.
        let mut bytes = std::fs::read(&file).unwrap();
        bytes.extend_from_slice(&[0, 0, 0, 0, 2, 3, 0, 0]);
        std::fs::write(&file, bytes).unwrap();
        assert!(!rfkill_blocked(&file));
        write_rfkill(&file, false, true);
        assert!(rfkill_blocked(&file));
    }

    #[test]
    fn error_names_are_real() {
        use zbus::DBusError;
        let name = |name: &str| Error::named(name, "m").name().to_string();
        assert_eq!(name("org.bluez.Error.NotReady"), "org.bluez.Error.NotReady");
        assert_eq!(
            name("org.bluez.Error.AuthenticationRejected"),
            "org.bluez.Error.AuthenticationRejected"
        );
        assert_eq!(name("anything else"), "org.bluez.Error.Failed");
    }
}
