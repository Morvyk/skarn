//! The fixture of the Network popup (05 §5.6): the objects the helper's `Network` domain would
//! hold for a made-up machine, always the same. NB.0 provides the machine (an Ethernet device
//! with a cable, a Wi-Fi device, four networks in the air) and the state of the radio; NET.2 adds
//! the rows each of its scenes needs and merges [`model`] into [`super::fixtures::model`] when a
//! scene wants the whole panel in one model (doing so makes the Network button show in every
//! scene's bar under `show_in_bar = "auto"`, which re-blesses their goldens: it is deliberately
//! not merged yet).

// NET.2's scenes and tests read what they need of it.
#![allow(dead_code)]

use skarn_panel_proto::{
    common::Unavailable,
    panel::{
        ActiveInfo, AgentState, ConnState, Connectivity, DeviceKind, DeviceState, Domain, KnownProfile, NetDevice,
        NetDeviceId, NetRow, NetRowId, NetStatus, Object, PrimaryLink, RowKind, ServiceState, WifiRadio, WifiSecurity,
    },
};

use super::core::model::{PanelModel, Staged};

/// The Wi-Fi device and the Ethernet one.
pub const WIFI: NetDeviceId = NetDeviceId(1);
pub const ETHERNET: NetDeviceId = NetDeviceId(2);

/// Wi-Fi on, connected to the first network, nothing wrong.
pub fn status() -> NetStatus {
    NetStatus {
        networking: true,
        wifi: WifiRadio::Present {
            enabled: true,
            hardware_enabled: true,
        },
        connectivity: Connectivity::Full,
        portal_url: None,
        primary: PrimaryLink::Wifi,
        scanning: false,
        agent: AgentState::Registered,
        rfkill: None,
        editor_available: true,
    }
}

/// `status()` with the Wi-Fi radio switched off in software.
pub fn status_wifi_off() -> NetStatus {
    NetStatus {
        wifi: WifiRadio::Present {
            enabled: false,
            hardware_enabled: true,
        },
        primary: PrimaryLink::None,
        ..status()
    }
}

/// `status()` with the radio switched off by a hardware switch.
pub fn status_wifi_hardware_off() -> NetStatus {
    NetStatus {
        wifi: WifiRadio::Present {
            enabled: true,
            hardware_enabled: false,
        },
        primary: PrimaryLink::None,
        ..status()
    }
}

pub fn devices() -> Vec<NetDevice> {
    vec![
        NetDevice {
            id: WIFI,
            kind: DeviceKind::Wifi,
            iface: "wlp10s0".into(),
            state: DeviceState::Activated,
            reason: 0,
            carrier: None,
            speed_mbps: Some(866),
            hw_address: "00:11:22:33:44:55".into(),
        },
        NetDevice {
            id: ETHERNET,
            kind: DeviceKind::Ethernet,
            iface: "eno1".into(),
            state: DeviceState::Unavailable,
            reason: 0,
            carrier: Some(false),
            speed_mbps: None,
            hw_address: "00:11:22:33:44:66".into(),
        },
    ]
}

/// A Wi-Fi row: `id`, its name, the signal and the security, in range, no profile, idle.
pub fn wifi_row(id: u64, name: &str, signal: u8, security: WifiSecurity) -> NetRow {
    NetRow {
        id: NetRowId(id),
        device: WIFI,
        kind: RowKind::Wifi,
        name: name.into(),
        ssid: name.as_bytes().to_vec(),
        signal,
        security,
        in_range: true,
        hidden: false,
        known: None,
        conn: ConnState::Idle,
        failure: None,
        active: None,
    }
}

/// The connected network: known, activated, with its details.
pub fn connected_row() -> NetRow {
    NetRow {
        known: Some(KnownProfile {
            uuid: "6f1f0c84-0a6b-4e53-8d57-000000000001".into(),
            id: "HomeNet".into(),
            autoconnect: true,
            last_used: Some(1_790_517_000),
            secrets_stored: true,
        }),
        conn: ConnState::Activated,
        active: Some(ActiveInfo {
            ipv4: vec!["192.168.1.23/24".into()],
            gateway4: Some("192.168.1.1".into()),
            dns: vec!["192.168.1.1".into()],
            link_mbps: Some(866),
            bssid: Some("00:11:22:33:44:77".into()),
            frequency_mhz: Some(5180),
            channel: Some(36),
            iface: "wlp10s0".into(),
            hw_address: "00:11:22:33:44:55".into(),
            ..ActiveInfo::default()
        }),
        ..wifi_row(1, "HomeNet", 86, WifiSecurity::Wpa2Psk)
    }
}

/// The rows of the machine: the connected network, a known one, two unknown (one open).
pub fn rows() -> Vec<NetRow> {
    let cafe = NetRow {
        known: Some(KnownProfile {
            uuid: "6f1f0c84-0a6b-4e53-8d57-000000000002".into(),
            id: "Cafe".into(),
            autoconnect: true,
            last_used: Some(1_790_000_000),
            secrets_stored: true,
        }),
        ..wifi_row(2, "Cafe", 62, WifiSecurity::Wpa2Psk)
    };
    vec![
        connected_row(),
        cafe,
        wifi_row(3, "Neighbour", 41, WifiSecurity::Wpa2Psk),
        wifi_row(4, "Guest", 25, WifiSecurity::None),
    ]
}

/// The Ethernet device with its cable in and a gigabit link.
pub fn ethernet_device() -> NetDevice {
    NetDevice {
        state: DeviceState::Activated,
        carrier: Some(true),
        speed_mbps: Some(1000),
        ..devices()[1].clone()
    }
}

/// The Ethernet row of a connected cable.
pub fn ethernet_row() -> NetRow {
    NetRow {
        id: NetRowId(5),
        device: ETHERNET,
        kind: RowKind::Wired,
        name: "Wired connection 1".into(),
        ssid: Vec::new(),
        signal: 0,
        security: WifiSecurity::None,
        in_range: true,
        hidden: false,
        known: Some(KnownProfile {
            uuid: "6f1f0c84-0a6b-4e53-8d57-000000000005".into(),
            id: "Wired connection 1".into(),
            autoconnect: true,
            last_used: Some(1_790_517_000),
            secrets_stored: false,
        }),
        conn: ConnState::Activated,
        failure: None,
        active: Some(ActiveInfo {
            ipv4: vec!["192.168.1.40/24".into()],
            gateway4: Some("192.168.1.1".into()),
            dns: vec!["192.168.1.1".into()],
            link_mbps: Some(1000),
            iface: "eno1".into(),
            hw_address: "00:11:22:33:44:66".into(),
            ..ActiveInfo::default()
        }),
    }
}

/// The Ethernet row of a cable that is out: no profile is available, so none is shown.
pub fn ethernet_row_unplugged() -> NetRow {
    NetRow {
        in_range: false,
        known: None,
        conn: ConnState::Idle,
        active: None,
        name: "eno1".into(),
        ..ethernet_row()
    }
}

/// A saved network that is out of range: only the Saved networks page lists it.
pub fn office_row() -> NetRow {
    NetRow {
        known: Some(KnownProfile {
            uuid: "6f1f0c84-0a6b-4e53-8d57-000000000006".into(),
            id: "Office".into(),
            autoconnect: false,
            last_used: Some(1_789_000_000),
            secrets_stored: true,
        }),
        in_range: false,
        signal: 0,
        ..wifi_row(6, "Office", 0, WifiSecurity::Wpa2Psk)
    }
}

/// The objects of a machine with a connected cable too: the status (primary link: wired), both
/// devices, the Wi-Fi rows, the Ethernet row and a saved network out of range.
pub fn objects_with_ethernet() -> Vec<Object> {
    let mut objects = vec![Object::NetStatus(NetStatus {
        primary: PrimaryLink::Wired,
        ..status()
    })];
    objects.push(Object::NetDevice(devices()[0].clone()));
    objects.push(Object::NetDevice(ethernet_device()));
    objects.extend(rows().into_iter().map(Object::NetRow));
    objects.push(Object::NetRow(ethernet_row()));
    objects.push(Object::NetRow(office_row()));
    objects
}

/// The whole domain as the helper publishes it: the status, the devices and the rows.
pub fn objects() -> Vec<Object> {
    let mut objects = vec![Object::NetStatus(status())];
    objects.extend(devices().into_iter().map(Object::NetDevice));
    objects.extend(rows().into_iter().map(Object::NetRow));
    objects
}

/// A model holding only the `Network` domain, as a `Done` applied it.
pub fn model() -> PanelModel {
    let mut model = PanelModel::default();
    model
        .stage(Staged::Snapshot(Domain::Network))
        .expect("the fixture stays within the bounds");
    for object in objects() {
        model
            .stage(Staged::Upsert(object))
            .expect("the fixture stays within the bounds");
    }
    model.apply_done().expect("the fixture applies");
    model
}

/// What the helper says of the service when NetworkManager is installed and not running.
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
            assert_eq!(object.domain(), Domain::Network);
            object.validate().unwrap();
        }
        let model = model();
        assert_eq!(model.net_rows().count(), 4);
        assert_eq!(model.net_devices().count(), 2);
        assert!(model.net_status().is_some());
        assert_eq!(model.bt_devices().count(), 0);
        assert!(model.net_row(&NetRowId(1)).unwrap().active.is_some());
    }
}
