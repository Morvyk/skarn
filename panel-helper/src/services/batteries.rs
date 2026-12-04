//! Batteries: every device with one, for the control centre's list.
//!
//! UPower (`org.freedesktop.UPower` on the system bus) knows them all in one place: the machine's
//! own battery, a UPS, wireless mice and keyboards (the kernel's `power_supply` devices of HID,
//! Logitech's HID++ included), game controllers, and Bluetooth devices that report a battery to
//! BlueZ. [`Service::Batteries`] publishes them as one [`Batteries`] object, the machine's own
//! first and the others by name.
//!
//! * **Nothing is polled.** UPower says when a device comes or goes (`DeviceAdded`,
//!   `DeviceRemoved`) and when a property of one changes (`PropertiesChanged`, which is how a
//!   percentage moves). A burst of signals (a device appearing sets a dozen properties) is read
//!   once, [`SETTLE`] after its last one, and the list is published only when it differs.
//! * **UPower is never started.** Like NetworkManager and bluetoothd it is used when it is on the
//!   bus: while it is not the service is `Unavailable` (`NotRunning` or `NotInstalled`), the list
//!   is empty, and the service waits for the name to appear. On a desktop something has usually
//!   started it already (a browser asks it whether the machine is on battery).
//! * **What is listed.** A device that is present and is not line power or a monitor
//!   ([`battery`]). UPower's `DisplayDevice`, its summary of the machine's batteries, is not among
//!   the devices it enumerates and so never doubles one.
//! * It only ever talks to the system bus the helper was given ([`crate::BusAddresses`]): the
//!   tests give a private one with `skarn_testkit::FakeUPower` on it.

use std::collections::HashMap;
use std::future::Future;
use std::time::Duration;

use futures_util::StreamExt;
use futures_util::stream::{BoxStream, select};
use skarn_panel_proto::common::{Unavailable, bounds};
use skarn_panel_proto::panel::{Batteries, Battery, BatteryKind, Domain, Object, Service, ServiceState};
use zbus::message::Type as MessageType;
use zbus::names::InterfaceName;
use zbus::zvariant::{OwnedObjectPath, OwnedValue};
use zbus::{Connection, MatchRule, MessageStream};

use super::dbus_objects::{Presence, owner_changes, presence};
use super::{ServiceCx, ServiceSpec};

/// UPower's bus name, its manager object and where its devices are.
pub const NAME: &str = "org.freedesktop.UPower";
pub const ROOT: &str = "/org/freedesktop/UPower";
pub const DEVICES: &str = "/org/freedesktop/UPower/devices";
/// The interface of a device.
pub const DEVICE_INTERFACE: &str = "org.freedesktop.UPower.Device";

/// How long one call to UPower may take.
pub const UPOWER_PATIENCE: Duration = Duration::from_secs(5);

/// How long after the last signal of a burst the devices are read, and the longest a burst that
/// never pauses holds a read back.
pub const SETTLE: Duration = Duration::from_millis(150);
pub const SETTLE_AT_MOST: Duration = Duration::from_secs(1);

/// The batteries service.
pub fn spec() -> ServiceSpec {
    ServiceSpec::new(Service::Batteries, Some(Domain::Batteries), run)
}

#[zbus::proxy(
    interface = "org.freedesktop.UPower",
    default_service = "org.freedesktop.UPower",
    default_path = "/org/freedesktop/UPower"
)]
trait UPower {
    fn enumerate_devices(&self) -> zbus::Result<Vec<OwnedObjectPath>>;
}

// ---------------------------------------------------------------------------------------------
// What UPower says, and what is made of it
// ---------------------------------------------------------------------------------------------

/// UPower's `Type` values (`UpDeviceKind`) this service tells apart; the others are
/// [`BatteryKind::Other`].
mod kind {
    pub const LINE_POWER: u32 = 1;
    pub const BATTERY: u32 = 2;
    pub const UPS: u32 = 3;
    pub const MONITOR: u32 = 4;
    pub const MOUSE: u32 = 5;
    pub const KEYBOARD: u32 = 6;
    pub const PDA: u32 = 7;
    pub const PHONE: u32 = 8;
    pub const TABLET: u32 = 10;
    pub const COMPUTER: u32 = 11;
    pub const GAMING_INPUT: u32 = 12;
    pub const PEN: u32 = 13;
    pub const TOUCHPAD: u32 = 14;
    pub const HEADSET: u32 = 17;
    pub const SPEAKERS: u32 = 18;
    pub const HEADPHONES: u32 = 19;
    pub const OTHER_AUDIO: u32 = 21;
}

/// UPower's `State` value for a battery that is being charged (`UP_DEVICE_STATE_CHARGING`).
const STATE_CHARGING: u32 = 1;

/// The properties of one device, as UPower gives them. Missing or mistyped ones read as empty,
/// zero or false.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Reading {
    /// `Type`.
    pub kind: u32,
    pub model: String,
    /// `NativePath`: what orders two devices of one name.
    pub native_path: String,
    /// `Percentage`, 0 to 100.
    pub percentage: f64,
    pub state: u32,
    /// `IsPresent`.
    pub present: bool,
    /// `PowerSupply`: the device powers the machine (its own battery, a UPS).
    pub power_supply: bool,
}

fn prop<T: TryFrom<OwnedValue>>(map: &HashMap<String, OwnedValue>, name: &str) -> Option<T> {
    T::try_from(map.get(name)?.try_clone().ok()?).ok()
}

impl Reading {
    /// The properties of a `GetAll` reply.
    pub fn parse(map: &HashMap<String, OwnedValue>) -> Reading {
        Reading {
            kind: prop(map, "Type").unwrap_or_default(),
            model: prop(map, "Model").unwrap_or_default(),
            native_path: prop(map, "NativePath").unwrap_or_default(),
            percentage: prop(map, "Percentage").unwrap_or_default(),
            state: prop(map, "State").unwrap_or_default(),
            present: prop(map, "IsPresent").unwrap_or_default(),
            power_supply: prop(map, "PowerSupply").unwrap_or_default(),
        }
    }
}

/// What kind of battery a device of UPower's `kind` is; `None` for what has none to show (line
/// power, a monitor).
fn battery_kind(kind: u32, power_supply: bool) -> Option<BatteryKind> {
    Some(match kind {
        kind::LINE_POWER | kind::MONITOR => return None,
        // A "battery" that does not power the machine is a peripheral UPower could not name.
        kind::BATTERY if power_supply => BatteryKind::System,
        kind::UPS => BatteryKind::Ups,
        kind::MOUSE => BatteryKind::Mouse,
        kind::KEYBOARD => BatteryKind::Keyboard,
        kind::TOUCHPAD => BatteryKind::Touchpad,
        kind::PEN => BatteryKind::Pen,
        kind::GAMING_INPUT => BatteryKind::Controller,
        kind::HEADSET | kind::HEADPHONES => BatteryKind::Headset,
        kind::SPEAKERS | kind::OTHER_AUDIO => BatteryKind::Speaker,
        kind::PHONE | kind::PDA => BatteryKind::Phone,
        kind::TABLET => BatteryKind::Tablet,
        kind::COMPUTER => BatteryKind::Computer,
        _ => BatteryKind::Other,
    })
}

/// The name a device shows: its model without control characters and outer blanks, cut to the
/// protocol's bound at a character boundary. The machine's own battery has none: its model is
/// the cell's part number, and Skarn names it by what it is.
fn name(model: &str, kind: BatteryKind) -> String {
    if kind == BatteryKind::System {
        return String::new();
    }
    let clean: String = model.chars().filter(|c| !c.is_control()).collect();
    let mut name = clean.trim().to_owned();
    if name.len() > bounds::STRING {
        let mut end = bounds::STRING;
        while !name.is_char_boundary(end) {
            end -= 1;
        }
        name.truncate(end);
    }
    name
}

/// The battery `reading` describes; `None` for a device that is not there or has no battery to
/// show ([`battery_kind`]).
pub fn battery(reading: &Reading) -> Option<Battery> {
    if !reading.present {
        return None;
    }
    let kind = battery_kind(reading.kind, reading.power_supply)?;
    // NaN (`as` makes it 0) and anything out of range end up within 0 ..= 100.
    let percent = reading.percentage.round().clamp(0.0, 100.0) as u8;
    Some(Battery {
        name: name(&reading.model, kind),
        kind,
        percent,
        charging: reading.state == STATE_CHARGING,
    })
}

/// The list of `readings`: the machine's own batteries first, then a UPS, then the others by
/// name (whatever the case) with the unnamed last, and devices that tie in the order of their
/// native paths, so the order never depends on the order UPower enumerates in. At most
/// [`bounds::BATTERIES`].
pub fn listed(readings: &[Reading]) -> Batteries {
    let mut found: Vec<(&Reading, Battery)> = readings
        .iter()
        .filter_map(|reading| Some((reading, battery(reading)?)))
        .collect();
    let rank = |battery: &Battery| match battery.kind {
        BatteryKind::System => 0,
        BatteryKind::Ups => 1,
        _ => 2,
    };
    found.sort_by(|(a_reading, a), (b_reading, b)| {
        rank(a)
            .cmp(&rank(b))
            .then_with(|| a.name.is_empty().cmp(&b.name.is_empty()))
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
            .then_with(|| a_reading.native_path.cmp(&b_reading.native_path))
    });
    found.truncate(bounds::BATTERIES);
    Batteries {
        devices: found.into_iter().map(|(_, battery)| battery).collect(),
    }
}

// ---------------------------------------------------------------------------------------------
// The service
// ---------------------------------------------------------------------------------------------

async fn patiently<T>(call: impl Future<Output = zbus::Result<T>>) -> Result<T, String> {
    match tokio::time::timeout(UPOWER_PATIENCE, call).await {
        Ok(Ok(value)) => Ok(value),
        Ok(Err(err)) => Err(err.to_string()),
        Err(_) => Err(format!("UPower did not answer within {UPOWER_PATIENCE:?}")),
    }
}

/// Every device UPower enumerates, read. A device that went between the list and its read is
/// left out; an `Err` is UPower not answering the list itself.
async fn read(bus: &Connection, upower: &UPowerProxy<'static>) -> Result<Vec<Reading>, String> {
    let paths = patiently(upower.enumerate_devices()).await?;
    let mut readings = Vec::with_capacity(paths.len());
    for path in paths {
        let properties = async {
            let proxy = zbus::fdo::PropertiesProxy::builder(bus)
                .destination(NAME)?
                .path(path.clone())?
                .build()
                .await?;
            Ok(proxy
                .get_all(InterfaceName::from_static_str_unchecked(DEVICE_INTERFACE))
                .await?)
        };
        match patiently(properties).await {
            Ok(properties) => readings.push(Reading::parse(&properties)),
            Err(err) => tracing::debug!("batteries: {} cannot be read: {err}", path.as_str()),
        }
    }
    Ok(readings)
}

/// The signals that say the list may have changed: a device came or went, or a property of one
/// changed.
async fn changes(bus: &Connection) -> zbus::Result<BoxStream<'static, ()>> {
    let devices = MatchRule::builder()
        .msg_type(MessageType::Signal)
        .sender(NAME)?
        .interface(NAME)?
        .path(ROOT)?
        .build();
    let properties = MatchRule::builder()
        .msg_type(MessageType::Signal)
        .sender(NAME)?
        .interface("org.freedesktop.DBus.Properties")?
        .member("PropertiesChanged")?
        .path_namespace(DEVICES)?
        .build();
    let devices = MessageStream::for_match_rule(devices, bus, None).await?;
    let properties = MessageStream::for_match_rule(properties, bus, None).await?;
    Ok(select(devices, properties).map(|_| ()).boxed())
}

/// Why [`follow`] returned.
enum Ended {
    /// The bus connection closed: there is nothing left to wait for.
    Bus,
    /// UPower left the bus.
    Daemon,
    /// UPower is there and does not answer.
    Failed(String),
}

/// What the service last published, so that only a change is sent.
#[derive(Default, PartialEq)]
enum Published {
    /// Nothing yet: whatever comes first is sent.
    #[default]
    Never,
    /// The empty snapshot, while UPower is away.
    Nothing,
    List(Batteries),
}

impl Published {
    fn list(&mut self, cx: &ServiceCx, batteries: Batteries) {
        if *self != Published::List(batteries.clone()) {
            tracing::debug!("batteries: {} listed", batteries.devices.len());
            cx.publish
                .snapshot(Domain::Batteries, [Object::Batteries(batteries.clone())]);
            *self = Published::List(batteries);
        }
    }

    fn nothing(&mut self, cx: &ServiceCx) {
        if *self != Published::Nothing {
            cx.publish.snapshot(Domain::Batteries, []);
            *self = Published::Nothing;
        }
    }
}

/// Publishes UPower's devices and keeps the list current until UPower or the bus goes.
async fn follow(
    cx: &ServiceCx,
    bus: &Connection,
    owners: &mut BoxStream<'static, bool>,
    published: &mut Published,
) -> Ended {
    // Subscribed before the first read, so nothing that changes during it is missed.
    let mut changed = match changes(bus).await {
        Ok(changed) => changed,
        Err(err) => return Ended::Failed(err.to_string()),
    };
    let upower = match UPowerProxy::new(bus).await {
        Ok(upower) => upower,
        Err(err) => return Ended::Failed(err.to_string()),
    };
    let mut ready = false;
    loop {
        match read(bus, &upower).await {
            Ok(readings) => published.list(cx, listed(&readings)),
            Err(err) => return Ended::Failed(err),
        }
        if !std::mem::replace(&mut ready, true) {
            cx.status(ServiceState::Ready);
        }
        // The next change, then the rest of its burst.
        tokio::select! {
            signal = changed.next() => if signal.is_none() {
                return Ended::Bus;
            },
            owner = owners.next() => match owner {
                Some(true) => {}
                Some(false) => return Ended::Daemon,
                None => return Ended::Bus,
            },
        }
        let at_most = tokio::time::Instant::now() + SETTLE_AT_MOST;
        loop {
            let quiet = (tokio::time::Instant::now() + SETTLE).min(at_most);
            tokio::select! {
                () = tokio::time::sleep_until(quiet) => break,
                signal = changed.next() => if signal.is_none() {
                    return Ended::Bus;
                },
                owner = owners.next() => match owner {
                    Some(true) => {}
                    Some(false) => return Ended::Daemon,
                    None => return Ended::Bus,
                },
            }
        }
    }
}

/// The batteries service's task.
async fn run(cx: ServiceCx) {
    let mut published = Published::default();
    let unavailable = |reason, detail: String| ServiceState::Unavailable { reason, detail };
    let Some(bus) = cx.buses.system.clone() else {
        published.nothing(&cx);
        cx.status(unavailable(Unavailable::NoSystemBus, String::new()));
        return;
    };
    let mut owners = match owner_changes(&bus, NAME).await {
        Ok(owners) => owners,
        Err(err) => {
            tracing::warn!("batteries: cannot watch for UPower: {err}");
            published.nothing(&cx);
            cx.status(unavailable(Unavailable::Failed, err.to_string()));
            return;
        }
    };
    loop {
        // Until UPower is on the bus.
        let away = match presence(&bus, NAME).await {
            Ok(Presence::Running) => None,
            Ok(other) => Some((other.unavailable().unwrap_or(Unavailable::NotRunning), String::new())),
            Err(err) => Some((Unavailable::Failed, err.to_string())),
        };
        let away = match away {
            None => match follow(&cx, &bus, &mut owners, &mut published).await {
                Ended::Bus => return,
                // Asked again at once: it may be back already (a restart).
                Ended::Daemon => {
                    published.nothing(&cx);
                    continue;
                }
                Ended::Failed(detail) => {
                    tracing::warn!("batteries: UPower does not answer: {detail}");
                    (Unavailable::Failed, detail)
                }
            },
            Some(away) => away,
        };
        published.nothing(&cx);
        cx.status(unavailable(away.0, away.1));
        // Until it comes (back): a name gaining an owner.
        loop {
            match owners.next().await {
                Some(true) => break,
                Some(false) => {}
                None => return,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reading(kind: u32, model: &str, percentage: f64) -> Reading {
        Reading {
            kind,
            model: model.to_owned(),
            native_path: model.to_lowercase(),
            percentage,
            state: 2,
            present: true,
            power_supply: false,
        }
    }

    fn names(batteries: &Batteries) -> Vec<&str> {
        batteries.devices.iter().map(|battery| battery.name.as_str()).collect()
    }

    #[test]
    fn a_reading_becomes_a_battery_with_a_whole_percentage() {
        let mouse = battery(&reading(kind::MOUSE, "Logitech G309", 24.6)).unwrap();
        assert_eq!(
            mouse,
            Battery {
                name: "Logitech G309".into(),
                kind: BatteryKind::Mouse,
                percent: 25,
                charging: false,
            }
        );
        // Charging is UPower's state 1 and no other (not "fully charged", not "pending").
        for (state, charging) in [(0, false), (1, true), (2, false), (3, false), (4, false), (5, false), (6, false)] {
            let reading = Reading {
                state,
                ..reading(kind::KEYBOARD, "K", 50.0)
            };
            assert_eq!(battery(&reading).unwrap().charging, charging, "state {state}");
        }
        // Whatever UPower says the percentage is, it is within 0 to 100.
        for (said, shown) in [(-3.0, 0), (0.0, 0), (0.4, 0), (99.5, 100), (250.0, 100), (f64::NAN, 0), (f64::INFINITY, 100)] {
            assert_eq!(battery(&reading(kind::MOUSE, "M", said)).unwrap().percent, shown, "{said}");
        }
    }

    #[test]
    fn what_has_no_battery_to_show_is_left_out() {
        // Line power and monitors; a device that is not there (a mouse switched off).
        assert_eq!(battery(&reading(kind::LINE_POWER, "AC", 0.0)), None);
        assert_eq!(battery(&reading(kind::MONITOR, "Screen", 80.0)), None);
        let absent = Reading {
            present: false,
            ..reading(kind::MOUSE, "Logitech G309", 25.0)
        };
        assert_eq!(battery(&absent), None);
        // Everything else is, a kind this build does not know included.
        assert_eq!(battery(&reading(0, "Thing", 40.0)).unwrap().kind, BatteryKind::Other);
        assert_eq!(battery(&reading(999, "Later", 40.0)).unwrap().kind, BatteryKind::Other);
    }

    #[test]
    fn kinds_follow_upower_s_types() {
        let kind_of = |kind, power_supply| {
            let reading = Reading {
                power_supply,
                ..reading(kind, "X", 50.0)
            };
            battery(&reading).map(|battery| battery.kind)
        };
        // The machine's own battery powers it; a "battery" that does not is some peripheral.
        assert_eq!(kind_of(kind::BATTERY, true), Some(BatteryKind::System));
        assert_eq!(kind_of(kind::BATTERY, false), Some(BatteryKind::Other));
        for (kind, expected) in [
            (kind::UPS, BatteryKind::Ups),
            (kind::MOUSE, BatteryKind::Mouse),
            (kind::KEYBOARD, BatteryKind::Keyboard),
            (kind::TOUCHPAD, BatteryKind::Touchpad),
            (kind::PEN, BatteryKind::Pen),
            (kind::GAMING_INPUT, BatteryKind::Controller),
            (kind::HEADSET, BatteryKind::Headset),
            (kind::HEADPHONES, BatteryKind::Headset),
            (kind::SPEAKERS, BatteryKind::Speaker),
            (kind::OTHER_AUDIO, BatteryKind::Speaker),
            (kind::PHONE, BatteryKind::Phone),
            (kind::PDA, BatteryKind::Phone),
            (kind::TABLET, BatteryKind::Tablet),
            (kind::COMPUTER, BatteryKind::Computer),
            // Media player, Bluetooth generic.
            (9, BatteryKind::Other),
            (28, BatteryKind::Other),
        ] {
            assert_eq!(kind_of(kind, false), Some(expected), "type {kind}");
        }
    }

    #[test]
    fn names_are_the_model_cleaned_and_the_machine_s_own_battery_has_none() {
        let name_of = |kind, power_supply, model: &str| {
            let reading = Reading {
                power_supply,
                ..reading(kind, model, 50.0)
            };
            battery(&reading).unwrap().name
        };
        assert_eq!(name_of(kind::MOUSE, false, "  MX Master 3\n"), "MX Master 3");
        assert_eq!(name_of(kind::MOUSE, false, "A\u{1b}[31mB\0C"), "A[31mBC");
        assert_eq!(name_of(kind::KEYBOARD, false, ""), "");
        // A part number is no name.
        assert_eq!(name_of(kind::BATTERY, true, "DELL 0GRNYJ"), "");
        // Never longer than the protocol allows, and cut between characters.
        let long = "é".repeat(bounds::STRING);
        let cut = name_of(kind::MOUSE, false, &long);
        assert!(cut.len() <= bounds::STRING && cut.len() >= bounds::STRING - 1);
        assert!(cut.chars().all(|c| c == 'é'));
        use skarn_panel_proto::common::Validate;
        let listed = listed(&[reading(kind::MOUSE, &long, 50.0)]);
        assert_eq!(Object::Batteries(listed).validate(), Ok(()));
    }

    #[test]
    fn the_list_is_the_machine_s_own_first_then_by_name() {
        let own = Reading {
            power_supply: true,
            ..reading(kind::BATTERY, "BAT0", 87.0)
        };
        let ups = reading(kind::UPS, "Back-UPS", 100.0);
        let readings = [
            reading(kind::MOUSE, "logitech G309", 25.0),
            reading(kind::KEYBOARD, "", 60.0),
            ups.clone(),
            reading(kind::HEADSET, "WH-1000XM5", 70.0),
            reading(kind::LINE_POWER, "AC", 0.0),
            own.clone(),
            reading(kind::KEYBOARD, "Keychron K2", 90.0),
        ];
        let list = listed(&readings);
        assert_eq!(names(&list), ["", "Back-UPS", "Keychron K2", "logitech G309", "WH-1000XM5", ""]);
        assert_eq!(list.devices[0].kind, BatteryKind::System);
        assert_eq!(list.devices[5].kind, BatteryKind::Keyboard);
        // The order UPower enumerates in does not matter.
        let mut reversed = readings.to_vec();
        reversed.reverse();
        assert_eq!(listed(&reversed), list);
        // Two of one name: by where they are plugged.
        let twins = [
            Reading { native_path: "b".into(), ..reading(kind::MOUSE, "Twin", 10.0) },
            Reading { native_path: "a".into(), ..reading(kind::MOUSE, "Twin", 20.0) },
        ];
        let percents: Vec<u8> = listed(&twins).devices.iter().map(|battery| battery.percent).collect();
        assert_eq!(percents, [20, 10]);
        // Never more than the protocol's bound.
        let many: Vec<Reading> = (0..100).map(|n| reading(kind::MOUSE, &format!("M{n:03}"), 50.0)).collect();
        assert_eq!(listed(&many).devices.len(), bounds::BATTERIES);
        assert_eq!(listed(&[]), Batteries::default());
    }
}

/// The service against a UPower on a private system bus (`skarn_testkit::FakeUPower`).
#[cfg(test)]
mod bus_tests {
    use std::path::Path;
    use std::thread::JoinHandle;

    use skarn_panel_proto::BUILD_ID;
    use skarn_panel_proto::panel::{ImageSizes, PanelHelperConfig, SkarnHello, ToHelper, ToSkarn, WatchSet};
    use skarn_panel_proto::testing::{Peer, PeerError};
    use skarn_testkit::upower::{STATE_CHARGING, TYPE_BATTERY, TYPE_HEADSET, TYPE_KEYBOARD, TYPE_LINE_POWER, TYPE_MOUSE};
    use skarn_testkit::{FakeUPower, PrivateBus, UPowerDevice};

    use super::*;
    use crate::{BusAddresses, Dirs, Environment, Exit, Seams, serve};

    /// How long the tests wait for the helper.
    const WAIT: Duration = Duration::from_secs(10);

    fn config(dir: &Path) -> PanelHelperConfig {
        PanelHelperConfig {
            favourites_file: dir.join("favourites.json"),
            calculator: Default::default(),
            currency_rates: false,
            weather: None,
            notifications: None,
            clipboard: None,
            wallpaper_folder: dir.join("wallpapers"),
            tray: false,
            gpu: Default::default(),
            sandbox: false,
            icon_theme: "breeze".into(),
            lock_on_sleep: false,
            lock_on_logind_request: false,
            network: None,
            bluetooth: None,
        }
    }

    /// The helper's core with the batteries service alone, on a thread of its own, on a private
    /// system bus (or on none).
    struct Helper {
        peer: Peer,
        thread: Option<JoinHandle<Exit>>,
        _dir: tempfile::TempDir,
        /// The service's latest state, and the list as last replaced (`None`: no snapshot yet).
        state: Option<ServiceState>,
        list: Option<Vec<Battery>>,
        /// Whether a snapshot is open (the objects after it are the whole domain).
        _bus: Option<PrivateBus>,
    }

    impl Helper {
        fn spawn(system: Option<String>, bus: Option<PrivateBus>) -> Helper {
            let dir = tempfile::tempdir().unwrap();
            let (mut peer, theirs) = Peer::pair().unwrap();
            peer.set_timeout(WAIT);
            let root = dir.path().to_owned();
            let env = Environment {
                seams: Seams::default().into(),
                dirs: Dirs {
                    state_root: root.join("state/skarn"),
                    state: root.join("state/skarn/panel"),
                    cache_root: root.join("cache/skarn"),
                    cache: root.join("cache/skarn/panel"),
                    thumbnails: root.join("cache/thumbnails"),
                    qalculate: root.join("data/qalculate"),
                }
                .into(),
                // No session bus: nothing here may reach the user's.
                buses: BusAddresses { session: None, system },
            };
            let hello = SkarnHello {
                build: BUILD_ID,
                skarn_pid: std::process::id(),
                config: config(dir.path()),
                sizes: ImageSizes::default(),
                held_images: Vec::new(),
                locked: false,
                watch: WatchSet::empty(),
            };
            let thread = std::thread::spawn(move || {
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .unwrap();
                runtime.block_on(serve(theirs, hello, env, vec![spec()], std::future::pending()))
            });
            let mut helper = Helper {
                peer,
                thread: Some(thread),
                _dir: dir,
                state: None,
                list: None,
                _bus: bus,
            };
            let ToSkarn::Hello(answer) = helper.peer.recv::<ToSkarn>().expect("the Hello").0 else {
                panic!("the Hello comes first");
            };
            assert!(answer.services.contains(&Service::Batteries));
            helper
        }

        /// Reads one message and notes what it says of the service and its domain.
        fn read(&mut self, what: &str) {
            match self.peer.recv::<ToSkarn>() {
                Ok((ToSkarn::Status { service: Service::Batteries, state }, _)) => self.state = Some(state),
                Ok((ToSkarn::Snapshot { domain: Domain::Batteries }, _)) => self.list = Some(Vec::new()),
                Ok((ToSkarn::Upsert(Object::Batteries(batteries)), _)) => self.list = Some(batteries.devices),
                Ok(_) => {}
                Err(err) => panic!("waiting for {what} (state {:?}, list {:?}): {err}", self.state, self.list),
            }
        }

        /// Reads until the list is `(name, percent, charging)` for each device, in order.
        fn listed(&mut self, expected: &[(&str, u8, bool)]) {
            let matches = |list: &Option<Vec<Battery>>| {
                list.as_ref().is_some_and(|list| {
                    list.len() == expected.len()
                        && list
                            .iter()
                            .zip(expected)
                            .all(|(battery, (name, percent, charging))| {
                                battery.name == *name && battery.percent == *percent && battery.charging == *charging
                            })
                })
            };
            while !matches(&self.list) {
                self.read(&format!("the list {expected:?}"));
            }
        }

        /// Reads until the service's state is `state`.
        fn status(&mut self, state: ServiceState) {
            while self.state.as_ref() != Some(&state) {
                self.read(&format!("{state:?}"));
            }
        }

        fn finish(mut self) {
            self.peer.send(&ToHelper::Shutdown, Vec::new()).unwrap();
            assert_eq!(self.thread.take().unwrap().join().unwrap(), Exit::Normal);
            match self.peer.wait_closed() {
                Ok(()) | Err(PeerError::Closed) => {}
                Err(err) => panic!("{err}"),
            }
        }
    }

    fn unavailable(reason: Unavailable) -> ServiceState {
        ServiceState::Unavailable {
            reason,
            detail: String::new(),
        }
    }

    /// The devices UPower has at the start are listed; one that comes, changes or goes is
    /// followed from its signals, and what is not a battery never shows.
    #[test]
    fn the_list_follows_upower() {
        let Ok(bus) = PrivateBus::system() else {
            return;
        };
        let upower = FakeUPower::start(bus.address());
        upower.add("mouse_hidpp_battery_0", UPowerDevice::new(TYPE_MOUSE, "Logitech G309", 25.0));
        upower.add("line_power_AC", UPowerDevice::new(TYPE_LINE_POWER, "", 0.0));
        let mut helper = Helper::spawn(Some(bus.address().to_owned()), Some(bus));
        helper.listed(&[("Logitech G309", 25, false)]);
        helper.status(ServiceState::Ready);
        assert!(upower.calls().contains(&"EnumerateDevices".to_owned()));

        // The machine's own battery comes first and has no name; a keyboard sorts before the mouse.
        upower.add(
            "battery_BAT0",
            UPowerDevice {
                power_supply: true,
                state: STATE_CHARGING,
                ..UPowerDevice::new(TYPE_BATTERY, "DELL 0GRNYJ", 86.6)
            },
        );
        helper.listed(&[("", 87, true), ("Logitech G309", 25, false)]);
        upower.add("keyboard_hid_1", UPowerDevice::new(TYPE_KEYBOARD, "Keychron K2", 90.0));
        helper.listed(&[("", 87, true), ("Keychron K2", 90, false), ("Logitech G309", 25, false)]);

        // A percentage moves, a device starts charging.
        upower.change("mouse_hidpp_battery_0", |device| device.percentage = 24.0);
        helper.listed(&[("", 87, true), ("Keychron K2", 90, false), ("Logitech G309", 24, false)]);
        upower.change("keyboard_hid_1", |device| device.state = STATE_CHARGING);
        helper.listed(&[("", 87, true), ("Keychron K2", 90, true), ("Logitech G309", 24, false)]);

        // A mouse that is switched off is still UPower's, and is not there.
        upower.change("mouse_hidpp_battery_0", |device| device.present = false);
        helper.listed(&[("", 87, true), ("Keychron K2", 90, true)]);
        upower.change("mouse_hidpp_battery_0", |device| device.present = true);
        helper.listed(&[("", 87, true), ("Keychron K2", 90, true), ("Logitech G309", 24, false)]);

        // Devices go.
        upower.remove("keyboard_hid_1");
        helper.listed(&[("", 87, true), ("Logitech G309", 24, false)]);
        upower.remove("battery_BAT0");
        upower.remove("mouse_hidpp_battery_0");
        helper.listed(&[]);
        assert_eq!(helper.state, Some(ServiceState::Ready), "an empty list is still UPower's answer");
        helper.finish();
    }

    /// UPower is used when it is on the bus and never started: without it the service is
    /// unavailable with an empty list, picks the devices up when it appears, and empties the list
    /// again when it goes.
    #[test]
    fn upower_coming_and_going_is_followed() {
        let Ok(bus) = PrivateBus::system() else {
            return;
        };
        let address = bus.address().to_owned();
        let mut helper = Helper::spawn(Some(address.clone()), Some(bus));
        helper.status(unavailable(Unavailable::NotInstalled));
        helper.listed(&[]);

        let upower = FakeUPower::start(&address);
        upower.add("headset_dev_1", UPowerDevice::new(TYPE_HEADSET, "WH-1000XM5", 70.0));
        helper.status(ServiceState::Ready);
        helper.listed(&[("WH-1000XM5", 70, false)]);

        drop(upower);
        helper.status(unavailable(Unavailable::NotInstalled));
        helper.listed(&[]);

        // And back, with what it has then.
        let upower = FakeUPower::start(&address);
        upower.add("mouse_1", UPowerDevice::new(TYPE_MOUSE, "MX Master 3", 55.0));
        helper.status(ServiceState::Ready);
        helper.listed(&[("MX Master 3", 55, false)]);
        drop(upower);
        helper.status(unavailable(Unavailable::NotInstalled));
        helper.finish();
    }

    /// Without a system bus there is nothing to ask: unavailable, and an empty list.
    #[test]
    fn no_system_bus_is_no_batteries() {
        let mut helper = Helper::spawn(None, None);
        helper.status(unavailable(Unavailable::NoSystemBus));
        helper.listed(&[]);
        helper.finish();
    }
}
