//! The fixture of the Bluetooth popup (05 §5.6): the objects the helper's `Bluetooth` domain would
//! hold for a made-up machine, always the same. NB.0 provides the machine (one adapter, a
//! connected pair of headphones, a paired keyboard, two named devices and one unnamed one in
//! reach); BT.2 adds what each of its scenes needs and merges [`model`] into
//! [`super::fixtures::model`] when a scene wants the whole panel in one model (doing so makes the
//! Bluetooth button show in every scene's bar under `show_in_bar = "auto"`, which re-blesses
//! their goldens: it is deliberately not merged yet).

// BT.2's scenes and tests read what they need of it.
#![allow(dead_code)]

use skarn_panel_proto::{
    common::Unavailable,
    panel::{
        AgentState, BtAdapter, BtAdapterId, BtDevice, BtDeviceId, BtKind, BtOp, BtProfiles, BtRfkill, BtStatus, Domain,
        Object, ServiceState,
    },
};

use super::core::model::{PanelModel, Staged};

/// The adapter `hci0`.
pub const ADAPTER: BtAdapterId = BtAdapterId(1);

/// Hardware present, unblocked, the agent registered, scanning.
pub fn status() -> BtStatus {
    BtStatus {
        rfkill: BtRfkill::Unblocked,
        hardware: true,
        agent: AgentState::Registered,
        discovering: true,
        scan_capped: false,
        airplane: None,
    }
}

pub fn adapter() -> BtAdapter {
    BtAdapter {
        id: ADAPTER,
        name: "skarn".into(),
        address: "00:AA:BB:CC:DD:EE".into(),
        hci: "hci0".into(),
        powered: true,
        discovering: true,
        pairable: true,
        discoverable: false,
    }
}

/// A device of `kind`: `id`, its name (`None`: BlueZ knows it only by its address), paired or not,
/// connected or not, and the signal.
pub fn device(id: u64, name: Option<&str>, kind: BtKind, paired: bool, connected: bool, rssi: Option<i16>) -> BtDevice {
    let address = format!("AA:BB:CC:DD:EE:{id:02X}");
    BtDevice {
        id: BtDeviceId(id),
        adapter: ADAPTER,
        name: name.map_or_else(|| address.replace(':', "-"), str::to_owned),
        address,
        named: name.is_some(),
        kind,
        paired,
        trusted: paired,
        blocked: false,
        connected,
        rssi,
        battery: None,
        profiles: BtProfiles::empty(),
        op: BtOp::Idle,
        failure: None,
    }
}

/// The devices of the machine.
pub fn devices() -> Vec<BtDevice> {
    let headphones = BtDevice {
        battery: Some(80),
        profiles: BtProfiles::AUDIO,
        ..device(1, Some("WH-1000XM5"), BtKind::Headphones, true, true, None)
    };
    let keyboard = BtDevice {
        battery: Some(100),
        profiles: BtProfiles::HID,
        ..device(2, Some("MX Keys"), BtKind::Keyboard, true, false, None)
    };
    vec![
        headphones,
        keyboard,
        device(3, Some("JBL Flip 6"), BtKind::AudioVideo, false, false, Some(-62)),
        device(4, Some("Pixel 8"), BtKind::Phone, false, false, Some(-71)),
        device(5, None, BtKind::Unknown, false, false, Some(-80)),
    ]
}

/// Every kind of device with a name for it, for the scene that shows every glyph.
pub const KINDS: [(BtKind, &str); 19] = [
    (BtKind::Headphones, "Headphones"),
    (BtKind::Headset, "Headset"),
    (BtKind::AudioVideo, "Speaker"),
    (BtKind::Keyboard, "Keyboard"),
    (BtKind::Mouse, "Mouse"),
    (BtKind::Joypad, "Controller"),
    (BtKind::Tablet, "Tablet"),
    (BtKind::Phone, "Phone"),
    (BtKind::Computer, "Laptop"),
    (BtKind::Camera, "Camera"),
    (BtKind::Printer, "Printer"),
    (BtKind::Imaging, "Scanner"),
    (BtKind::Wearable, "Watch"),
    (BtKind::Health, "Scale"),
    (BtKind::Toy, "Robot"),
    (BtKind::Peripheral, "Dongle"),
    (BtKind::Modem, "Modem"),
    (BtKind::Network, "Router"),
    (BtKind::Unknown, "Mystery"),
];

/// The domain with `kinds` (a range of [`KINDS`]) as nearby devices, the strongest signal first
/// in the order of [`KINDS`]: the glyph sheets.
pub fn kinds_objects(kinds: std::ops::Range<usize>) -> Vec<Object> {
    let mut objects = vec![
        Object::BtStatus(BtStatus {
            discovering: false,
            ..status()
        }),
        Object::BtAdapter(adapter()),
    ];
    for index in kinds {
        let (kind, name) = KINDS[index];
        objects.push(Object::BtDevice(device(
            100 + index as u64,
            Some(name),
            kind,
            false,
            false,
            Some(-40 - index as i16),
        )));
    }
    objects
}

/// The prompt of device 3 (the nearby speaker): `kind`, started by us (`local`) or by it.
pub fn prompt(kind: skarn_panel_proto::panel::BtPromptKind, local: bool) -> skarn_panel_proto::panel::BtPrompt {
    skarn_panel_proto::panel::BtPrompt {
        id: skarn_panel_proto::panel::PromptId(7),
        device: BtDeviceId(3),
        name: "JBL Flip 6".into(),
        kind,
        local,
        expires_in_s: 55,
    }
}

/// The whole domain as the helper publishes it.
pub fn objects() -> Vec<Object> {
    let mut objects = vec![Object::BtStatus(status()), Object::BtAdapter(adapter())];
    objects.extend(devices().into_iter().map(Object::BtDevice));
    objects
}

/// A model holding only the `Bluetooth` domain, as a `Done` applied it.
pub fn model() -> PanelModel {
    model_of(objects())
}

/// A model holding `objects` as the `Bluetooth` domain.
pub fn model_of(objects: Vec<Object>) -> PanelModel {
    let mut model = PanelModel::default();
    model
        .stage(Staged::Snapshot(Domain::Bluetooth))
        .expect("the fixture stays within the bounds");
    for object in objects {
        model
            .stage(Staged::Upsert(object))
            .expect("the fixture stays within the bounds");
    }
    model.apply_done().expect("the fixture applies");
    model
}

/// What the helper says of the service when BlueZ is installed and not running.
pub fn not_running() -> ServiceState {
    ServiceState::Unavailable {
        reason: Unavailable::NotRunning,
        detail: String::new(),
    }
}

#[cfg(test)]
mod tests {
    use skarn_panel_proto::Validate;

    use super::*;

    #[test]
    fn the_fixture_is_valid_and_one_domain() {
        for object in objects() {
            assert_eq!(object.domain(), Domain::Bluetooth);
            object.validate().unwrap();
        }
        let model = model();
        assert_eq!(model.bt_devices().count(), 5);
        assert_eq!(model.bt_adapters().count(), 1);
        assert!(model.bt_status().is_some());
        assert_eq!(model.net_rows().count(), 0);
        // One unnamed device, shown by its address with dashes (BlueZ's fallback alias).
        let unnamed: Vec<_> = model.bt_devices().filter(|device| !device.named).collect();
        assert_eq!(unnamed.len(), 1);
        assert_eq!(unnamed[0].name, "AA-BB-CC-DD-EE-05");
    }
}
