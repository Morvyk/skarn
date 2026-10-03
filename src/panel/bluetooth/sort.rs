//! The Bluetooth popup's two lists and their order (05 §2.6.2): pure functions of the replicated
//! devices, so the rules (and the unit-test table of §5.1) are checked without a panel.
//!
//! * **Paired list**: a device that is paired or connected and not blocked. Connected devices come
//!   first, then the rest, each by name; the name compares case-insensitively (a Unicode
//!   lower-cased key, then the original, then the address). KDE's locale-aware collation has no
//!   equivalent in the panel's text stack (05 §6, risk 6).
//! * **Nearby list**: a device that is not paired, connected or blocked, on a powered adapter, and,
//!   with `hide_unnamed`, a named one. **Named devices come first**, then the ones BlueZ knows only
//!   by their address; each group by RSSI (strongest first, no RSSI last), then name, then address.
//! * A device that two adapters both see gets " - hciN" after its title.

use std::cmp::Ordering;
use std::collections::HashMap;

use skarn_panel_proto::panel::{BtAdapter, BtAdapterId, BtDevice};

/// A device and the title it is shown under.
#[derive(Clone, Debug, PartialEq)]
pub struct Row {
    pub device: BtDevice,
    pub title: String,
}

/// The lists the popup draws, in order.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Lists {
    /// Paired or connected, and connected.
    pub connected: Vec<Row>,
    /// Paired and not connected.
    pub paired: Vec<Row>,
    /// Nearby, with a name.
    pub nearby_named: Vec<Row>,
    /// Nearby, known only by address (listed under the "Unnamed devices" divider).
    pub nearby_unnamed: Vec<Row>,
}

impl Lists {
    /// Whether nothing at all is listed.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn is_empty(&self) -> bool {
        self.connected.is_empty()
            && self.paired.is_empty()
            && self.nearby_named.is_empty()
            && self.nearby_unnamed.is_empty()
    }

    /// Every row in the order they are drawn: the connected, the paired, the nearby named, the
    /// nearby unnamed.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn rows(&self) -> impl Iterator<Item = &Row> {
        self.connected
            .iter()
            .chain(&self.paired)
            .chain(&self.nearby_named)
            .chain(&self.nearby_unnamed)
    }
}

/// Whether the paired list shows `device`.
pub fn paired_visible(device: &BtDevice) -> bool {
    (device.paired || device.connected) && !device.blocked
}

/// Whether the nearby list shows `device`; `powered`: its adapter is on.
pub fn nearby_visible(device: &BtDevice, powered: bool, hide_unnamed: bool) -> bool {
    !device.paired && !device.connected && !device.blocked && powered && (!hide_unnamed || device.named)
}

/// The key names compare on.
pub fn collation_key(name: &str) -> String {
    name.to_lowercase()
}

fn by_name(a: &BtDevice, b: &BtDevice) -> Ordering {
    collation_key(&a.name)
        .cmp(&collation_key(&b.name))
        .then_with(|| a.name.cmp(&b.name))
        .then_with(|| a.address.cmp(&b.address))
}

/// The paired list's order: connected first, then by name, then by address.
pub fn paired_compare(a: &BtDevice, b: &BtDevice) -> Ordering {
    b.connected.cmp(&a.connected).then_with(|| by_name(a, b))
}

/// The nearby list's order: named first, then the strongest signal (no signal last), then by name,
/// then by address.
pub fn nearby_compare(a: &BtDevice, b: &BtDevice) -> Ordering {
    b.named
        .cmp(&a.named)
        .then_with(|| match (a.rssi, b.rssi) {
            (Some(x), Some(y)) => y.cmp(&x),
            (Some(_), None) => Ordering::Less,
            (None, Some(_)) => Ordering::Greater,
            (None, None) => Ordering::Equal,
        })
        .then_with(|| by_name(a, b))
}

/// The lists for `devices` on `adapters`.
pub fn lists(devices: &[BtDevice], adapters: &[BtAdapter], hide_unnamed: bool) -> Lists {
    let adapter = |id: BtAdapterId| adapters.iter().find(|adapter| adapter.id == id);
    let powered = |device: &BtDevice| adapter(device.adapter).is_some_and(|adapter| adapter.powered);

    let mut paired: Vec<&BtDevice> = devices.iter().filter(|device| paired_visible(device)).collect();
    paired.sort_by(|a, b| paired_compare(a, b));
    let mut nearby: Vec<&BtDevice> = devices
        .iter()
        .filter(|device| nearby_visible(device, powered(device), hide_unnamed))
        .collect();
    nearby.sort_by(|a, b| nearby_compare(a, b));

    // The same address through two adapters: say which.
    let mut seen: HashMap<&str, usize> = HashMap::new();
    for device in paired.iter().chain(&nearby) {
        *seen.entry(device.address.as_str()).or_default() += 1;
    }
    let row = |device: &BtDevice| {
        let title = match adapter(device.adapter) {
            Some(adapter) if seen.get(device.address.as_str()).copied().unwrap_or(0) > 1 => {
                format!("{} - {}", device.name, adapter.hci)
            }
            _ => device.name.clone(),
        };
        Row {
            device: device.clone(),
            title,
        }
    };

    let (connected, paired): (Vec<_>, Vec<_>) = paired.into_iter().partition(|device| device.connected);
    let (named, unnamed): (Vec<_>, Vec<_>) = nearby.into_iter().partition(|device| device.named);
    Lists {
        connected: connected.into_iter().map(row).collect(),
        paired: paired.into_iter().map(row).collect(),
        nearby_named: named.into_iter().map(row).collect(),
        nearby_unnamed: unnamed.into_iter().map(row).collect(),
    }
}

#[cfg(test)]
mod tests {
    use skarn_panel_proto::panel::BtDeviceId;

    use super::*;
    use crate::panel::core::model::tests_support::bt_device;

    fn adapter(id: u64, hci: &str, powered: bool) -> BtAdapter {
        BtAdapter {
            id: BtAdapterId(id),
            name: format!("host-{hci}"),
            address: format!("00:00:00:00:00:{id:02X}"),
            hci: hci.into(),
            powered,
            discovering: false,
            pairable: true,
            discoverable: false,
        }
    }

    fn nearby(id: u64, name: &str, named: bool, rssi: Option<i16>) -> BtDevice {
        BtDevice {
            named,
            rssi,
            ..bt_device(id, name)
        }
    }

    fn paired(id: u64, name: &str) -> BtDevice {
        BtDevice {
            paired: true,
            ..bt_device(id, name)
        }
    }

    fn names(rows: &[Row]) -> Vec<&str> {
        rows.iter().map(|row| row.title.as_str()).collect()
    }

    fn one(devices: &[BtDevice]) -> Lists {
        lists(devices, &[adapter(1, "hci0", true)], false)
    }

    #[test]
    fn named_devices_come_above_unnamed_whatever_the_signal() {
        let lists = one(&[
            nearby(1, "AA-BB-CC-DD-EE-01", false, Some(-40)),
            nearby(2, "Speaker", true, Some(-90)),
        ]);
        assert_eq!(names(&lists.nearby_named), ["Speaker"]);
        assert_eq!(names(&lists.nearby_unnamed), ["AA-BB-CC-DD-EE-01"]);
        let order: Vec<&str> = lists.rows().map(|row| row.title.as_str()).collect();
        assert_eq!(order, ["Speaker", "AA-BB-CC-DD-EE-01"]);
    }

    #[test]
    fn the_strongest_signal_comes_first_and_no_signal_last() {
        let lists = one(&[
            nearby(1, "C", true, None),
            nearby(2, "A", true, Some(-80)),
            nearby(3, "B", true, Some(-50)),
        ]);
        assert_eq!(names(&lists.nearby_named), ["B", "A", "C"]);
    }

    #[test]
    fn equal_signals_fall_back_to_the_name_then_the_address() {
        let mut a = nearby(1, "b", true, Some(-60));
        let mut b = nearby(2, "A", true, Some(-60));
        a.address = "00:00:00:00:00:02".into();
        b.address = "00:00:00:00:00:01".into();
        let mut c = nearby(3, "A", true, Some(-60));
        c.address = "00:00:00:00:00:00".into();
        let lists = one(&[a, b, c]);
        // "A" before "b" (case-insensitive), the two "A"s by address.
        let addresses: Vec<&str> = lists
            .nearby_named
            .iter()
            .map(|row| row.device.address.as_str())
            .collect();
        assert_eq!(
            addresses,
            ["00:00:00:00:00:00", "00:00:00:00:00:01", "00:00:00:00:00:02"]
        );
    }

    #[test]
    fn the_paired_list_puts_the_connected_first_then_goes_by_name() {
        let mut connected = paired(1, "Zed");
        connected.connected = true;
        let lists = one(&[paired(2, "beta"), connected, paired(3, "Alpha"), paired(4, "ÅÅ")]);
        assert_eq!(names(&lists.connected), ["Zed"]);
        assert_eq!(names(&lists.paired), ["Alpha", "beta", "ÅÅ"]);
        // A device that is connected but was never paired is listed there too.
        let mut loose = bt_device(5, "Loose");
        loose.connected = true;
        assert_eq!(names(&one(&[loose]).connected), ["Loose"]);
    }

    #[test]
    fn a_blocked_device_is_listed_nowhere() {
        let mut blocked_paired = paired(1, "Old");
        blocked_paired.blocked = true;
        let mut blocked_nearby = nearby(2, "Spam", true, Some(-40));
        blocked_nearby.blocked = true;
        assert!(one(&[blocked_paired, blocked_nearby]).is_empty());
    }

    #[test]
    fn the_nearby_list_leaves_out_paired_and_connected_devices_and_unpowered_adapters() {
        let mut connected = nearby(2, "Live", true, Some(-40));
        connected.connected = true;
        let lists = one(&[paired(1, "Mine"), connected, nearby(3, "Stranger", true, Some(-50))]);
        assert_eq!(names(&lists.nearby_named), ["Stranger"]);
        let off = lists_for_off();
        assert!(off.nearby_named.is_empty() && off.nearby_unnamed.is_empty());
        assert_eq!(names(&off.paired), ["Mine"], "the paired list stays");
    }

    fn lists_for_off() -> Lists {
        lists(
            &[paired(1, "Mine"), nearby(3, "Stranger", true, Some(-50))],
            &[adapter(1, "hci0", false)],
            false,
        )
    }

    #[test]
    fn hide_unnamed_is_kdes_behaviour_and_only_with_the_key() {
        let devices = [
            nearby(1, "AA-BB-CC-DD-EE-01", false, Some(-40)),
            nearby(2, "Speaker", true, Some(-90)),
        ];
        let adapters = [adapter(1, "hci0", true)];
        assert_eq!(lists(&devices, &adapters, false).nearby_unnamed.len(), 1);
        let hidden = lists(&devices, &adapters, true);
        assert!(hidden.nearby_unnamed.is_empty());
        assert_eq!(names(&hidden.nearby_named), ["Speaker"]);
    }

    #[test]
    fn a_device_seen_by_two_adapters_names_them() {
        let mut a = paired(1, "Buds");
        let mut b = paired(2, "Buds");
        a.address = "AA:AA:AA:AA:AA:AA".into();
        b.address = a.address.clone();
        b.adapter = BtAdapterId(2);
        let lists = super::lists(
            &[a, b, paired(3, "Solo")],
            &[adapter(1, "hci0", true), adapter(2, "hci1", true)],
            false,
        );
        assert_eq!(names(&lists.paired), ["Buds - hci0", "Buds - hci1", "Solo"]);
    }

    #[test]
    fn any_permutation_sorts_the_same() {
        let devices = [
            nearby(1, "x", true, Some(-60)),
            nearby(2, "x", true, Some(-60)),
            nearby(3, "AA-BB-CC-DD-EE-03", false, None),
            nearby(4, "AA-BB-CC-DD-EE-04", false, None),
            nearby(5, "y", true, None),
        ];
        let expected = one(&devices);
        let mut shuffled = devices.to_vec();
        for rotation in 0..shuffled.len() {
            shuffled.rotate_left(1);
            assert_eq!(one(&shuffled), expected, "rotation {rotation}");
        }
        shuffled.reverse();
        assert_eq!(one(&shuffled), expected);
        let ids: Vec<BtDeviceId> = expected.rows().map(|row| row.device.id).collect();
        assert_eq!(ids.len(), 5);
    }
}
