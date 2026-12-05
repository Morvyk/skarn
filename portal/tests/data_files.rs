//! The installed data files agree with the portal: `skarn.portal` names the portal's bus name
//! and lists every interface `skarn-portals.conf` routes to Skarn, in the form xdg-desktop-portal
//! accepts.

use std::collections::HashMap;

use xdg_desktop_portal_skarn::dbus::BUS_NAME;

/// The interfaces Skarn serves, and the routing file sends to it. Each interface package adds
/// its own when it is implemented (routing one earlier breaks it rather than falling back).
/// GlobalShortcuts is served whatever Skarn can do: without Skarn's shortcuts capability its
/// BindShortcuts answers 2, as the frontend expects of a backend that cannot bind. So is
/// FileChooser: without Skarn's dialog clients the chooser is unparented. And so is Screenshot:
/// without Skarn's screenshot manager only a screenshot nobody is asked for is taken. And so is
/// RemoteDesktop: without Skarn's remote desktop manager it offers no device, and the frontend
/// refuses to select one.
const INTERFACES: [&str; 5] = [
    "org.freedesktop.impl.portal.ScreenCast",
    "org.freedesktop.impl.portal.GlobalShortcuts",
    "org.freedesktop.impl.portal.FileChooser",
    "org.freedesktop.impl.portal.Screenshot",
    "org.freedesktop.impl.portal.RemoteDesktop",
];

/// The keys of `group` in a key file, without comments.
fn group(path: &str, group: &str) -> HashMap<String, String> {
    let path = format!("{}/../data/{path}", env!("CARGO_MANIFEST_DIR"));
    let text = std::fs::read_to_string(&path).unwrap();
    let mut current = None;
    let mut keys = HashMap::new();
    for line in text.lines().map(str::trim) {
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if let Some(name) = line.strip_prefix('[').and_then(|line| line.strip_suffix(']')) {
            current = Some(name.to_owned());
            continue;
        }
        let (key, value) = line.split_once('=').unwrap_or_else(|| panic!("{path}: {line:?}"));
        assert!(current.is_some(), "{path}: {line:?} outside a group");
        if current.as_deref() == Some(group) {
            assert!(
                keys.insert(key.to_owned(), value.to_owned()).is_none(),
                "{path}: {key} twice"
            );
        }
    }
    keys
}

#[test]
fn the_portal_file_names_the_portal() {
    let portal = group("skarn.portal", "portal");
    assert_eq!(portal["DBusName"], BUS_NAME);
    // A ;-list with the final ; (a key file string list); UseIn is deprecated.
    let interfaces = portal["Interfaces"].strip_suffix(';').unwrap();
    assert_eq!(interfaces.split(';').collect::<Vec<_>>(), INTERFACES);
    assert!(!portal.contains_key("UseIn"));
}

#[test]
fn the_routing_file_sends_skarns_interfaces_to_skarn() {
    let preferred = group("skarn-portals.conf", "preferred");
    assert_eq!(preferred["default"], "gtk");
    let mut routed: Vec<_> = preferred
        .iter()
        .filter(|(_, backend)| *backend == "skarn")
        .map(|(interface, _)| interface.as_str())
        .collect();
    routed.sort();
    let mut interfaces = INTERFACES.to_vec();
    interfaces.sort();
    assert_eq!(routed, interfaces);
}

#[test]
fn the_session_file_names_the_desktop() {
    let entry = group("skarn.desktop", "Desktop Entry");
    // Display managers export XDG_CURRENT_DESKTOP from DesktopNames, which picks
    // skarn-portals.conf.
    assert_eq!(entry["DesktopNames"], "skarn");
    assert_eq!(entry["Exec"], "skarn");
    assert_eq!(entry["Type"], "Application");
}
