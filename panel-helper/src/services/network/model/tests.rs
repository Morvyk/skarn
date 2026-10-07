use std::collections::HashMap;

use skarn_panel_proto::panel::{
    ConnState, Connectivity, DeviceKind, DeviceState, NetFailure, NetRow, NetRowId, PrimaryLink, RowKind, WifiRadio,
    WifiSecurity,
};
use zbus::zvariant::{ObjectPath, OwnedObjectPath, OwnedValue, StructureBuilder, Value};

use super::*;
use crate::services::dbus_objects::Change;

const NOW: i64 = 100_000;

fn v<'a>(value: impl Into<Value<'a>>) -> OwnedValue {
    value.into().try_to_owned().unwrap()
}

fn paths(list: &[&str]) -> OwnedValue {
    let list: Vec<ObjectPath<'static>> = list
        .iter()
        .map(|path| ObjectPath::try_from(path.to_string()).unwrap())
        .collect();
    v(list)
}

fn path(text: &str) -> OwnedObjectPath {
    OwnedObjectPath::try_from(text.to_owned()).unwrap()
}

/// A cache the tests fill with literal objects.
#[derive(Default)]
struct Fixture {
    cache: ObjectCache,
}

impl Fixture {
    fn add(&mut self, object: &str, interface: &str, properties: Vec<(&str, OwnedValue)>) {
        self.cache.apply(Change::Added {
            path: path(object),
            interfaces: HashMap::from([(
                interface.to_owned(),
                properties
                    .into_iter()
                    .map(|(name, value)| (name.to_owned(), value))
                    .collect(),
            )]),
        });
    }

    fn manager(&mut self, extra: Vec<(&str, OwnedValue)>) {
        let mut properties = vec![
            ("NetworkingEnabled", v(true)),
            ("WirelessEnabled", v(true)),
            ("WirelessHardwareEnabled", v(true)),
            ("Connectivity", v(4u32)),
            ("ConnectivityCheckUri", v("")),
            ("PrimaryConnection", v(path("/"))),
        ];
        properties.extend(extra);
        self.add(MANAGER_PATH, MANAGER, properties);
    }

    fn wifi(&mut self, number: u32, state: u32, aps: &[&str], active_ap: &str, available: &[&str]) -> String {
        let device = format!("/org/freedesktop/NetworkManager/Devices/{number}");
        self.add(
            &device,
            DEVICE,
            vec![
                ("Interface", v(format!("wlan{number}"))),
                ("DeviceType", v(2u32)),
                ("State", v(state)),
                (
                    "StateReason",
                    v(Value::Structure(
                        StructureBuilder::new()
                            .add_field(state)
                            .add_field(1u32)
                            .build()
                            .unwrap(),
                    )),
                ),
                ("Managed", v(true)),
                ("AvailableConnections", paths(available)),
            ],
        );
        self.add(
            &device,
            WIRELESS,
            vec![
                ("HwAddress", v("02:00:00:00:00:01")),
                ("AccessPoints", paths(aps)),
                ("ActiveAccessPoint", v(path(active_ap))),
                ("WirelessCapabilities", v(0x20u32 | 0x8)),
                ("Bitrate", v(866_000u32)),
                ("LastScan", v(-1i64)),
            ],
        );
        device
    }

    fn ethernet(&mut self, number: u32, state: u32, carrier: bool, available: &[&str]) -> String {
        let device = format!("/org/freedesktop/NetworkManager/Devices/{number}");
        self.add(
            &device,
            DEVICE,
            vec![
                ("Interface", v("eno1")),
                ("DeviceType", v(1u32)),
                ("State", v(state)),
                ("Managed", v(true)),
                ("AvailableConnections", paths(available)),
            ],
        );
        self.add(
            &device,
            WIRED,
            vec![
                ("HwAddress", v("02:00:00:00:00:02")),
                ("Carrier", v(carrier)),
                ("Speed", v(1000u32)),
            ],
        );
        device
    }

    fn ap(&mut self, number: u32, ssid: &str, bssid: &str, strength: u8, rsn: u32, last_seen: i32) -> String {
        let ap = format!("/org/freedesktop/NetworkManager/AccessPoint/{number}");
        self.add(
            &ap,
            ACCESS_POINT,
            vec![
                ("Ssid", v(ssid.as_bytes().to_vec())),
                ("HwAddress", v(bssid)),
                ("Strength", v(strength)),
                ("Flags", v(if rsn != 0 { 1u32 } else { 0 })),
                ("WpaFlags", v(0u32)),
                ("RsnFlags", v(rsn)),
                ("Frequency", v(5180u32)),
                ("LastSeen", v(last_seen)),
            ],
        );
        ap
    }
}

fn profile(number: u32, id: &str, ssid: &str, timestamp: u64) -> Profile {
    Profile {
        path: format!("/org/freedesktop/NetworkManager/Settings/{number}"),
        uuid: format!("uuid-{number}"),
        id: id.to_owned(),
        kind: ProfileKind::Wifi,
        ssid: ssid.as_bytes().to_vec(),
        bssid: None,
        hidden: false,
        autoconnect: true,
        timestamp: Some(timestamp).filter(|stamp| *stamp > 0),
        key_mgmt: Some("wpa-psk".into()),
        psk_flags: 0,
        iface: None,
    }
}

fn profiles(list: Vec<Profile>) -> BTreeMap<String, Profile> {
    list.into_iter()
        .map(|profile| (profile.path.clone(), profile))
        .collect()
}

fn run(fixture: &Fixture, profiles: &BTreeMap<String, Profile>, ids: &mut Ids) -> Model {
    let failures = HashMap::new();
    build(
        &Input {
            cache: &fixture.cache,
            profiles,
            boottime_s: NOW,
            failures: &failures,
            scanning: false,
            agent: AgentState::Registered,
            rfkill: None,
            editor_available: false,
        },
        ids,
    )
}

fn row<'a>(model: &'a Model, name: &str) -> &'a NetRow {
    model.rows.iter().find(|row| row.name == name).unwrap_or_else(|| {
        panic!(
            "no row {name}: {:?}",
            model.rows.iter().map(|row| &row.name).collect::<Vec<_>>()
        )
    })
}

const PSK: u32 = 0x100 | 0x8;
const SAE: u32 = 0x400 | 0x8;

#[test]
fn security_is_classified_from_the_flags_and_the_card() {
    let privacy = 0x1;
    // flags, wpa, rsn, has_rsn
    let table = [
        (0, 0, 0, true, WifiSecurity::None),
        (privacy, 0, 0, true, WifiSecurity::Wep),
        (privacy, 0, PSK, true, WifiSecurity::Wpa2Psk),
        (privacy, 0x100 | 0x4, 0, true, WifiSecurity::WpaPsk),
        (privacy, 0x100 | 0x4, PSK, true, WifiSecurity::Wpa2Psk),
        (privacy, 0, SAE, true, WifiSecurity::Sae),
        (privacy, 0, 0x100 | 0x400 | 0x8, true, WifiSecurity::Sae),
        (privacy, 0, 0x100 | 0x400 | 0x8, false, WifiSecurity::Wpa2Psk),
        (privacy, 0, 0x800 | 0x8, true, WifiSecurity::Owe),
        (0, 0, 0x1000, true, WifiSecurity::None),
        (privacy, 0, 0x200 | 0x8, true, WifiSecurity::Wpa2Eap),
        (privacy, 0, 0x200 | 0x2000 | 0x8, true, WifiSecurity::Wpa3Eap),
        (privacy, 0x200 | 0x4, 0, true, WifiSecurity::WpaEap),
        (privacy, 0, 0x8, true, WifiSecurity::Unsupported),
    ];
    for (flags, wpa, rsn, has_rsn, expected) in table {
        assert_eq!(
            classify(has_rsn, flags, wpa, rsn),
            expected,
            "flags {flags:#x} wpa {wpa:#x} rsn {rsn:#x}"
        );
    }
}

#[test]
fn names_are_made_safe_to_draw() {
    assert_eq!(sanitize(b"HomeNet"), "HomeNet");
    assert_eq!(sanitize(b"a\x01b\x7fc\xc2\x85d"), "a\u{FFFD}b\u{FFFD}c\u{FFFD}d");
    assert_eq!(
        sanitize("a\u{202E}b\u{2066}c".as_bytes()),
        "a\u{FFFD}b\u{FFFD}c",
        "bidi override and isolate"
    );
    assert_eq!(sanitize(b"ok\xff"), "ok\u{FFFD}", "invalid UTF-8");
    assert_eq!(sanitize("x".repeat(100).as_bytes()).chars().count(), NAME_CHARS);
    assert_eq!(
        sanitize("é".repeat(100).as_bytes()).chars().count(),
        NAME_CHARS,
        "cut on a character"
    );
}

#[test]
fn every_state_reason_maps_to_a_failure() {
    for reason in 0..=63u32 {
        for supplied in [false, true] {
            let failure = failure_for_reason(reason, supplied);
            let expected = match reason {
                7..=11 if supplied => NetFailure::WrongPassword,
                7 => NetFailure::NoSecrets,
                11 => NetFailure::Timeout,
                53 => NetFailure::SsidNotFound,
                15..=17 => NetFailure::Dhcp,
                4..=6 => NetFailure::Config,
                40 => NetFailure::CableUnplugged,
                other => NetFailure::Other(other),
            };
            assert_eq!(failure, expected, "reason {reason} supplied {supplied}");
        }
    }
    assert!(is_denial("org.freedesktop.NetworkManager.PermissionDenied"));
    assert!(is_denial("org.freedesktop.NetworkManager.Settings.PermissionDenied"));
    assert!(is_denial("org.freedesktop.DBus.Error.AccessDenied"));
    assert!(!is_denial("org.freedesktop.NetworkManager.UnknownDevice"));
}

fn sample_row(signal: u8, conn: ConnState) -> NetRow {
    NetRow {
        id: NetRowId(1),
        device: skarn_panel_proto::panel::NetDeviceId(1),
        kind: RowKind::Wifi,
        name: "x".into(),
        ssid: b"x".to_vec(),
        signal,
        security: WifiSecurity::None,
        in_range: true,
        hidden: false,
        known: None,
        conn,
        failure: None,
        active: None,
    }
}

#[test]
fn a_jittering_strength_is_not_published_again() {
    let published = sample_row(61, ConnState::Idle);
    let steps = [(63, 61), (66, 66), (60, 60), (59, 59)];
    let mut current = published.clone();
    for (strength, shown) in steps {
        let mut next = sample_row(strength, ConnState::Idle);
        damp(&current, &mut next);
        assert_eq!(next.signal, shown, "strength {strength} against {}", current.signal);
        current = next;
    }
    // 59 -> 61 crosses the 60 boundary: published although the step is 2.
    let mut across = sample_row(61, ConnState::Idle);
    damp(&sample_row(59, ConnState::Idle), &mut across);
    assert_eq!(across.signal, 61);
    // An activated row always follows the strength.
    let mut active = sample_row(62, ConnState::Activated);
    damp(&sample_row(61, ConnState::Activated), &mut active);
    assert_eq!(active.signal, 62);
    // Appearing and vanishing are never damped.
    let mut gone = sample_row(0, ConnState::Idle);
    gone.in_range = false;
    damp(&sample_row(2, ConnState::Idle), &mut gone);
    assert_eq!(gone.signal, 0);
}

#[test]
fn buckets_and_channels() {
    assert_eq!(
        [0, 1, 19, 20, 39, 40, 59, 60, 79, 80, 100].map(bucket),
        [0, 1, 1, 2, 2, 3, 3, 4, 4, 5, 5]
    );
    assert_eq!(channel(2412), Some(1));
    assert_eq!(channel(2437), Some(6));
    assert_eq!(channel(2484), Some(14));
    assert_eq!(channel(5180), Some(36));
    assert_eq!(channel(5955), Some(1));
    assert_eq!(channel(1234), None);
}

#[test]
fn access_points_are_grouped_by_ssid_and_the_strongest_is_the_reference() {
    let mut f = Fixture::default();
    f.manager(vec![]);
    let a = f.ap(1, "HomeNet", "AA:00:00:00:00:01", 40, PSK, NOW as i32);
    let b = f.ap(2, "HomeNet", "AA:00:00:00:00:02", 71, PSK, NOW as i32);
    let c = f.ap(3, "Cafe", "BB:00:00:00:00:01", 55, 0, NOW as i32);
    let hidden = f.ap(4, "", "CC:00:00:00:00:01", 90, PSK, NOW as i32);
    let stale = f.ap(5, "Gone", "DD:00:00:00:00:01", 80, PSK, (NOW - 181) as i32);
    let fresh = f.ap(6, "Edge", "EE:00:00:00:00:01", 30, 0, (NOW - 180) as i32);
    f.wifi(1, 30, &[&a, &b, &c, &hidden, &stale, &fresh], "/", &[]);
    let model = run(&f, &BTreeMap::new(), &mut Ids::default());
    let names: Vec<_> = model.rows.iter().map(|row| row.name.as_str()).collect();
    assert_eq!(
        names,
        ["Cafe", "Edge", "HomeNet"],
        "hidden and stale access points are dropped"
    );
    let home = row(&model, "HomeNet");
    assert_eq!(home.signal, 71, "the strongest access point of the group");
    assert_eq!(home.security, WifiSecurity::Wpa2Psk);
    assert!(home.in_range && home.known.is_none() && home.conn == ConnState::Idle);
    assert_eq!(model.meta[&home.id].ap.as_deref(), Some(b.as_str()));
    assert_eq!(row(&model, "Cafe").security, WifiSecurity::None);
}

#[test]
fn the_active_access_point_is_the_reference_even_when_weaker() {
    let mut f = Fixture::default();
    f.manager(vec![]);
    let weak = f.ap(1, "HomeNet", "AA:00:00:00:00:01", 35, PSK, NOW as i32);
    let strong = f.ap(2, "HomeNet", "AA:00:00:00:00:02", 80, PSK, NOW as i32);
    f.wifi(1, 100, &[&weak, &strong], &weak, &[]);
    let model = run(&f, &BTreeMap::new(), &mut Ids::default());
    assert_eq!(row(&model, "HomeNet").signal, 35);
}

#[test]
fn a_stale_active_access_point_is_still_listed() {
    let mut f = Fixture::default();
    f.manager(vec![]);
    let ap = f.ap(1, "HomeNet", "AA:00:00:00:00:01", 35, PSK, (NOW - 1000) as i32);
    f.wifi(1, 100, &[&ap], &ap, &[]);
    assert_eq!(run(&f, &BTreeMap::new(), &mut Ids::default()).rows.len(), 1);
}

#[test]
fn a_profile_joins_the_group_with_its_ssid_and_a_profile_with_no_group_is_out_of_range() {
    let mut f = Fixture::default();
    f.manager(vec![]);
    let ap = f.ap(1, "HomeNet", "AA:00:00:00:00:01", 70, PSK, NOW as i32);
    let known = profile(1, "HomeNet", "HomeNet", 5000);
    let elsewhere = profile(2, "Office", "Office", 9000);
    f.wifi(1, 30, &[&ap], "/", &[&known.path]);
    let model = run(
        &f,
        &profiles(vec![known.clone(), elsewhere.clone()]),
        &mut Ids::default(),
    );

    let home = row(&model, "HomeNet");
    let profile_of_row = home.known.as_ref().expect("the row is known");
    assert_eq!(profile_of_row.uuid, "uuid-1");
    assert_eq!(profile_of_row.last_used, Some(5000));
    assert!(profile_of_row.autoconnect && profile_of_row.secrets_stored);
    assert!(home.in_range);
    assert_eq!(model.meta[&home.id].profile.as_deref(), Some(known.path.as_str()));

    let office = row(&model, "Office");
    assert!(!office.in_range && office.signal == 0, "a saved network out of range");
    assert_eq!(office.security, WifiSecurity::Wpa2Psk, "from the profile");
    assert!(office.known.is_some());
}

#[test]
fn a_profile_bound_to_another_bssid_or_interface_does_not_match() {
    let mut f = Fixture::default();
    f.manager(vec![]);
    let ap = f.ap(1, "HomeNet", "AA:00:00:00:00:01", 70, PSK, NOW as i32);
    f.wifi(1, 30, &[&ap], "/", &[]);
    let mut other_bssid = profile(1, "HomeNet", "HomeNet", 1);
    other_bssid.bssid = Some("ff:ff:ff:ff:ff:ff".into());
    let model = run(&f, &profiles(vec![other_bssid.clone()]), &mut Ids::default());
    let rows: Vec<_> = model
        .rows
        .iter()
        .map(|row| (row.name.as_str(), row.in_range, row.known.is_some()))
        .collect();
    assert_eq!(
        rows,
        [("HomeNet", true, false)],
        "the group stays unknown; the profile's own key is taken"
    );

    let mut same_bssid = profile(1, "HomeNet", "HomeNet", 1);
    same_bssid.bssid = Some("aa:00:00:00:00:01".into());
    let model = run(&f, &profiles(vec![same_bssid]), &mut Ids::default());
    assert!(
        row(&model, "HomeNet").known.is_some(),
        "BSSIDs compare case-insensitively"
    );

    let mut other_iface = profile(1, "HomeNet", "HomeNet", 1);
    other_iface.iface = Some("wlan9".into());
    let model = run(&f, &profiles(vec![other_iface]), &mut Ids::default());
    assert!(row(&model, "HomeNet").known.is_none());
}

#[test]
fn two_profiles_for_one_ssid_prefer_the_active_then_the_recent_one() {
    let mut f = Fixture::default();
    f.manager(vec![]);
    let ap = f.ap(1, "HomeNet", "AA:00:00:00:00:01", 70, PSK, NOW as i32);
    let old = profile(1, "HomeNet", "HomeNet", 100);
    let recent = profile(2, "HomeNet 2", "HomeNet", 900);
    f.wifi(1, 30, &[&ap], "/", &[]);
    let model = run(&f, &profiles(vec![old.clone(), recent.clone()]), &mut Ids::default());
    assert_eq!(row(&model, "HomeNet").known.as_ref().unwrap().uuid, "uuid-2");

    f.add(
        "/org/freedesktop/NetworkManager/ActiveConnection/1",
        ACTIVE,
        vec![
            ("Uuid", v("uuid-1")),
            ("Devices", paths(&["/org/freedesktop/NetworkManager/Devices/1"])),
            ("State", v(1u32)),
            ("Type", v("802-11-wireless")),
        ],
    );
    let model = run(&f, &profiles(vec![old, recent]), &mut Ids::default());
    let home = row(&model, "HomeNet");
    assert_eq!(home.known.as_ref().unwrap().uuid, "uuid-1", "the one being activated");
    assert_eq!(home.conn, ConnState::Activating);
}

#[test]
fn a_hidden_profile_is_listed_out_of_range_with_its_flag() {
    let mut f = Fixture::default();
    f.manager(vec![]);
    f.wifi(1, 30, &[], "/", &[]);
    let mut hidden = profile(1, "Secret", "Secret", 1);
    hidden.hidden = true;
    let model = run(&f, &profiles(vec![hidden]), &mut Ids::default());
    let secret = row(&model, "Secret");
    assert!(secret.hidden && !secret.in_range);
}

#[test]
fn an_activated_row_carries_its_addresses_and_link_details() {
    let mut f = Fixture::default();
    f.manager(vec![(
        "PrimaryConnection",
        v(path("/org/freedesktop/NetworkManager/ActiveConnection/1")),
    )]);
    let ap = f.ap(1, "HomeNet", "AA:BB:00:00:00:01", 86, PSK, NOW as i32);
    let known = profile(1, "HomeNet", "HomeNet", 1);
    f.wifi(1, 100, &[&ap], &ap, &[&known.path]);
    f.add(
        "/org/freedesktop/NetworkManager/ActiveConnection/1",
        ACTIVE,
        vec![
            ("Uuid", v("uuid-1")),
            ("Devices", paths(&["/org/freedesktop/NetworkManager/Devices/1"])),
            ("State", v(2u32)),
            ("Type", v("802-11-wireless")),
            ("Ip4Config", v(path("/org/freedesktop/NetworkManager/IP4Config/1"))),
            ("Ip6Config", v(path("/org/freedesktop/NetworkManager/IP6Config/1"))),
        ],
    );
    let address =
        |text: &str, prefix: u32| HashMap::from([("address".to_owned(), v(text)), ("prefix".to_owned(), v(prefix))]);
    let server = |text: &str| HashMap::from([("address".to_owned(), v(text))]);
    f.add(
        "/org/freedesktop/NetworkManager/IP4Config/1",
        IP4,
        vec![
            ("AddressData", v(vec![address("192.168.1.23", 24)])),
            ("Gateway", v("192.168.1.1")),
            ("NameserverData", v(vec![server("192.168.1.1"), server("9.9.9.9")])),
        ],
    );
    f.add(
        "/org/freedesktop/NetworkManager/IP6Config/1",
        IP6,
        vec![
            ("AddressData", v(vec![address("fd00::23", 64)])),
            ("Gateway", v("")),
            ("Nameservers", v(vec![std::net::Ipv6Addr::LOCALHOST.octets().to_vec()])),
        ],
    );
    let model = run(&f, &profiles(vec![known]), &mut Ids::default());
    let home = row(&model, "HomeNet");
    assert_eq!(home.conn, ConnState::Activated);
    let info = home.active.as_ref().expect("details while activated");
    assert_eq!(info.ipv4, ["192.168.1.23/24"]);
    assert_eq!(info.gateway4.as_deref(), Some("192.168.1.1"));
    assert_eq!(info.dns, ["192.168.1.1", "9.9.9.9", "::1"]);
    assert_eq!(info.ipv6, ["fd00::23/64"]);
    assert_eq!(info.gateway6, None);
    assert_eq!(info.bssid.as_deref(), Some("AA:BB:00:00:00:01"));
    assert_eq!((info.frequency_mhz, info.channel), (Some(5180), Some(36)));
    assert_eq!(info.link_mbps, Some(866));
    assert_eq!(
        (info.iface.as_str(), info.hw_address.as_str()),
        ("wlan1", "02:00:00:00:00:01")
    );
    assert_eq!(model.status.as_ref().unwrap().primary, PrimaryLink::Wifi);
    let device = &model.devices[0];
    assert_eq!(
        (device.kind, device.state, device.speed_mbps),
        (DeviceKind::Wifi, DeviceState::Activated, Some(866))
    );
}

#[test]
fn an_ethernet_device_always_has_a_row_with_its_cable_state() {
    let mut f = Fixture::default();
    f.manager(vec![]);
    f.ethernet(7, 20, false, &[]);
    let model = run(&f, &BTreeMap::new(), &mut Ids::default());
    let eno = row(&model, "eno1");
    assert_eq!(
        (eno.kind, eno.conn, eno.in_range),
        (RowKind::Wired, ConnState::Idle, false)
    );
    assert_eq!(model.devices[0].carrier, Some(false));
    assert!(eno.known.is_none());

    // With a profile available and the cable in, the row takes the profile's name.
    let mut wired = profile(3, "Wired connection 1", "", 0);
    wired.kind = ProfileKind::Wired;
    wired.key_mgmt = None;
    let mut f = Fixture::default();
    f.manager(vec![]);
    f.ethernet(7, 30, true, &[&wired.path]);
    let model = run(&f, &profiles(vec![wired]), &mut Ids::default());
    let row = row(&model, "Wired connection 1");
    assert!(row.in_range && row.known.is_some());
    assert_eq!(model.devices[0].speed_mbps, Some(1000));
}

#[test]
fn a_device_waits_for_its_own_interface_and_unmanaged_ones_are_skipped() {
    let mut f = Fixture::default();
    f.manager(vec![]);
    // Only the generic Device interface has arrived: no row, no device yet.
    f.add(
        "/org/freedesktop/NetworkManager/Devices/9",
        DEVICE,
        vec![
            ("Interface", v("wlan9")),
            ("DeviceType", v(2u32)),
            ("State", v(30u32)),
            ("Managed", v(true)),
        ],
    );
    // A loopback and an unmanaged ethernet.
    f.add(
        "/org/freedesktop/NetworkManager/Devices/1",
        DEVICE,
        vec![
            ("Interface", v("lo")),
            ("DeviceType", v(14u32)),
            ("State", v(100u32)),
            ("Managed", v(true)),
        ],
    );
    f.add(
        "/org/freedesktop/NetworkManager/Devices/2",
        DEVICE,
        vec![
            ("Interface", v("eno2")),
            ("DeviceType", v(1u32)),
            ("State", v(10u32)),
            ("Managed", v(false)),
        ],
    );
    let model = run(&f, &BTreeMap::new(), &mut Ids::default());
    assert!(model.devices.is_empty() && model.rows.is_empty());
    // No Wi-Fi device: the radio is absent.
    assert_eq!(model.status.unwrap().wifi, WifiRadio::Absent);
}

#[test]
fn the_status_reads_the_manager() {
    let mut f = Fixture::default();
    f.manager(vec![
        ("WirelessEnabled", v(false)),
        ("WirelessHardwareEnabled", v(false)),
        ("Connectivity", v(2u32)),
        ("ConnectivityCheckUri", v("http://portal.example/check")),
    ]);
    f.wifi(1, 20, &[], "/", &[]);
    let status = run(&f, &BTreeMap::new(), &mut Ids::default()).status.unwrap();
    assert_eq!(
        status.wifi,
        WifiRadio::Present {
            enabled: false,
            hardware_enabled: false
        }
    );
    assert_eq!(status.connectivity, Connectivity::Portal);
    assert_eq!(status.portal_url.as_deref(), Some("http://portal.example/check"));
    assert_eq!(status.primary, PrimaryLink::None);

    // Only http and https URLs, and only with a portal.
    for (uri, connectivity, shown) in [
        ("file:///etc/passwd", 2u32, false),
        ("javascript:alert(1)", 2, false),
        ("https://p.example/", 2, true),
        ("https://p.example/", 4, false),
    ] {
        let mut f = Fixture::default();
        f.manager(vec![
            ("Connectivity", v(connectivity)),
            ("ConnectivityCheckUri", v(uri)),
        ]);
        let status = run(&f, &BTreeMap::new(), &mut Ids::default()).status.unwrap();
        assert_eq!(status.portal_url.is_some(), shown, "{uri} {connectivity}");
    }
}

#[test]
fn ids_are_stable_and_never_reused() {
    let mut f = Fixture::default();
    f.manager(vec![]);
    let ap = f.ap(1, "HomeNet", "AA:00:00:00:00:01", 70, PSK, NOW as i32);
    f.wifi(1, 30, &[&ap], "/", &[]);
    let mut ids = Ids::default();
    let first = run(&f, &BTreeMap::new(), &mut ids);
    let (device, home) = (first.devices[0].id, row(&first, "HomeNet").id);

    // The same objects, a profile joins: same ids.
    let known = profile(1, "HomeNet", "HomeNet", 1);
    let second = run(&f, &profiles(vec![known]), &mut ids);
    assert_eq!((second.devices[0].id, row(&second, "HomeNet").id), (device, home));

    // The row vanishes and a new one appears: a new id, not the old one.
    let mut g = Fixture::default();
    g.manager(vec![]);
    let cafe = g.ap(2, "Cafe", "BB:00:00:00:00:01", 70, 0, NOW as i32);
    g.wifi(1, 30, &[&cafe], "/", &[]);
    let third = run(&g, &BTreeMap::new(), &mut ids);
    let cafe_id = row(&third, "Cafe").id;
    assert_ne!(cafe_id, home);
    assert_eq!(third.devices[0].id, device, "the device keeps its id");
}

#[test]
fn a_failure_is_carried_by_its_row_and_an_unparsable_profile_is_skipped() {
    let mut f = Fixture::default();
    f.manager(vec![]);
    let ap = f.ap(1, "HomeNet", "AA:00:00:00:00:01", 70, PSK, NOW as i32);
    f.wifi(1, 30, &[&ap], "/", &[]);
    let mut ids = Ids::default();
    let plain = run(&f, &BTreeMap::new(), &mut ids);
    let key = plain.meta[&row(&plain, "HomeNet").id].key.clone();
    let failures = HashMap::from([(key, NetFailure::WrongPassword)]);
    let model = build(
        &Input {
            cache: &f.cache,
            profiles: &BTreeMap::new(),
            boottime_s: NOW,
            failures: &failures,
            scanning: true,
            agent: AgentState::NotRegistered(skarn_panel_proto::panel::AgentWhy::Refused),
            rfkill: Some(Airplane { all_soft_blocked: true }),
            editor_available: true,
        },
        &mut ids,
    );
    assert_eq!(row(&model, "HomeNet").failure, Some(NetFailure::WrongPassword));
    let status = model.status.unwrap();
    assert!(status.scanning && status.editor_available);
    assert_eq!(status.rfkill, Some(Airplane { all_soft_blocked: true }));

    // `GetSettings` of a VPN, or of a profile with no uuid, is not a profile.
    let dict = |kind: &str, uuid: Option<&str>| {
        let mut connection = HashMap::from([("id".to_owned(), v("x")), ("type".to_owned(), v(kind))]);
        if let Some(uuid) = uuid {
            connection.insert("uuid".to_owned(), v(uuid));
        }
        Dict::from([("connection".to_owned(), connection)])
    };
    assert!(Profile::parse("/p", &dict("vpn", Some("u"))).is_none());
    assert!(Profile::parse("/p", &dict("802-3-ethernet", None)).is_none());
    let parsed = Profile::parse("/p", &dict("802-3-ethernet", Some("u"))).unwrap();
    assert_eq!(
        (parsed.kind, parsed.autoconnect, parsed.timestamp),
        (ProfileKind::Wired, true, None)
    );
}
