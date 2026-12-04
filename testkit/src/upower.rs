//! `FakeUPower`: `org.freedesktop.UPower` on a private system bus.
//!
//! The manager enumerates the devices the test added and announces each one that comes or goes
//! (`DeviceAdded`, `DeviceRemoved`); a device serves the properties of
//! `org.freedesktop.UPower.Device` the helper reads and announces a change of them
//! (`PropertiesChanged`), as upowerd does when a percentage moves. Like the other fakes of the
//! system bus it refuses to start on the real one.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use zbus::interface;
use zbus::object_server::SignalEmitter;
use zbus::zvariant::OwnedObjectPath;

use crate::Calls;
use crate::bus::{RealSystemBus, refuse_real_system_bus};
use crate::service::Service;

/// The bus name.
pub const NAME: &str = "org.freedesktop.UPower";
/// The manager's object.
pub const ROOT: &str = "/org/freedesktop/UPower";
/// Where the devices are.
pub const DEVICES: &str = "/org/freedesktop/UPower/devices";

/// UPower's `Type` values the tests use.
pub const TYPE_LINE_POWER: u32 = 1;
pub const TYPE_BATTERY: u32 = 2;
pub const TYPE_MOUSE: u32 = 5;
pub const TYPE_KEYBOARD: u32 = 6;
pub const TYPE_HEADSET: u32 = 17;
/// UPower's `State` values the tests use.
pub const STATE_CHARGING: u32 = 1;
pub const STATE_DISCHARGING: u32 = 2;

/// A device as UPower describes it.
#[derive(Clone, Debug, PartialEq)]
pub struct UPowerDevice {
    /// `Type`.
    pub kind: u32,
    pub model: String,
    pub percentage: f64,
    pub state: u32,
    pub present: bool,
    pub power_supply: bool,
}

impl UPowerDevice {
    /// A peripheral of `kind` that is there and discharging.
    pub fn new(kind: u32, model: &str, percentage: f64) -> UPowerDevice {
        UPowerDevice {
            kind,
            model: model.to_owned(),
            percentage,
            state: STATE_DISCHARGING,
            present: true,
            power_supply: false,
        }
    }
}

#[derive(Default)]
struct State {
    calls: Calls,
    devices: Mutex<BTreeMap<String, UPowerDevice>>,
}

/// A fake UPower. Stopped, with its name, when dropped.
pub struct FakeUPower {
    service: Service,
    state: Arc<State>,
}

fn path_of(name: &str) -> String {
    format!("{DEVICES}/{name}")
}

impl FakeUPower {
    /// Serves UPower on the private system bus at `address`. Panics on the real system bus.
    pub fn start(address: &str) -> FakeUPower {
        FakeUPower::try_start(address).unwrap_or_else(|err| panic!("{err}"))
    }

    /// Serves UPower on the private system bus at `address`, or refuses when the address leads to
    /// the real system bus (checked before anything connects).
    pub fn try_start(address: &str) -> Result<FakeUPower, RealSystemBus> {
        refuse_real_system_bus(Some(address))?;
        let state = Arc::new(State::default());
        let manager = Manager { state: state.clone() };
        let mut service = Service::start(address, "the fake UPower", move |builder| {
            builder.name(NAME)?.serve_at(ROOT, manager)
        });
        service.owns(NAME);
        Ok(FakeUPower { service, state })
    }

    /// The calls so far: `EnumerateDevices`.
    pub fn calls(&self) -> Vec<String> {
        self.state.calls.all()
    }

    /// Adds the device `name` (the last element of its object path) and announces it.
    pub fn add(&self, name: &str, device: UPowerDevice) {
        let path = path_of(name);
        self.state.devices.lock().unwrap().insert(name.to_owned(), device);
        let object = Device {
            name: name.to_owned(),
            state: self.state.clone(),
        };
        let connection = self.service.connection().clone();
        self.service
            .run(async move {
                connection.object_server().at(path.as_str(), object).await?;
                let emitter = SignalEmitter::new(&connection, ROOT)?;
                Manager::device_added(&emitter, OwnedObjectPath::try_from(path)?).await
            })
            .expect("cannot add the device");
    }

    /// Removes the device `name` and announces that it went.
    pub fn remove(&self, name: &str) {
        let path = path_of(name);
        let connection = self.service.connection().clone();
        // The object first: a property read never finds a device the table has lost.
        self.service
            .run(async move {
                connection.object_server().remove::<Device, _>(path.as_str()).await?;
                Ok::<_, zbus::Error>((connection, path))
            })
            .map(|(connection, path)| {
                self.state.devices.lock().unwrap().remove(name);
                self.service.run(async move {
                    let emitter = SignalEmitter::new(&connection, ROOT)?;
                    Manager::device_removed(&emitter, OwnedObjectPath::try_from(path)?).await
                })
            })
            .and_then(|announced| announced)
            .expect("cannot remove the device");
    }

    /// Changes the device `name` and announces its percentage and state as changed.
    pub fn change(&self, name: &str, change: impl FnOnce(&mut UPowerDevice)) {
        {
            let mut devices = self.state.devices.lock().unwrap();
            change(devices.get_mut(name).unwrap_or_else(|| panic!("no device {name}")));
        }
        let path = path_of(name);
        let connection = self.service.connection().clone();
        self.service
            .run(async move {
                let device = connection.object_server().interface::<_, Device>(path.as_str()).await?;
                let object = device.get().await;
                object.percentage_changed(device.signal_emitter()).await?;
                object.state_changed(device.signal_emitter()).await?;
                object.is_present_changed(device.signal_emitter()).await
            })
            .expect("cannot announce the change");
    }
}

struct Manager {
    state: Arc<State>,
}

#[interface(name = "org.freedesktop.UPower")]
impl Manager {
    fn enumerate_devices(&self) -> Vec<OwnedObjectPath> {
        self.state.calls.push("EnumerateDevices");
        let devices = self.state.devices.lock().unwrap();
        devices
            .keys()
            .filter_map(|name| OwnedObjectPath::try_from(path_of(name)).ok())
            .collect()
    }

    #[zbus(signal)]
    async fn device_added(emitter: &SignalEmitter<'_>, device: OwnedObjectPath) -> zbus::Result<()>;

    #[zbus(signal)]
    async fn device_removed(emitter: &SignalEmitter<'_>, device: OwnedObjectPath) -> zbus::Result<()>;
}

struct Device {
    name: String,
    state: Arc<State>,
}

impl Device {
    fn read<T>(&self, of: impl FnOnce(&UPowerDevice) -> T) -> T {
        let devices = self.state.devices.lock().unwrap();
        of(devices.get(&self.name).expect("a served device is in the table"))
    }
}

#[interface(name = "org.freedesktop.UPower.Device")]
impl Device {
    #[zbus(property, name = "Type")]
    fn kind(&self) -> u32 {
        self.read(|device| device.kind)
    }

    #[zbus(property)]
    fn model(&self) -> String {
        self.read(|device| device.model.clone())
    }

    #[zbus(property)]
    fn native_path(&self) -> String {
        self.name.clone()
    }

    #[zbus(property)]
    fn percentage(&self) -> f64 {
        self.read(|device| device.percentage)
    }

    #[zbus(property)]
    fn state(&self) -> u32 {
        self.read(|device| device.state)
    }

    #[zbus(property)]
    fn is_present(&self) -> bool {
        self.read(|device| device.present)
    }

    #[zbus(property)]
    fn power_supply(&self) -> bool {
        self.read(|device| device.power_supply)
    }
}
