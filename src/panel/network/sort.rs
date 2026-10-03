//! Which rows the popup lists and in what order (05 §2.6.1, KDE's N3 and N4). Pure: the helper
//! publishes the rows unsorted, Skarn orders what it draws, so the order is presentation and
//! lives next to the popup.
//!
//! The comparator, each step deciding only when the two rows differ:
//!
//! 1. the connection's state: activated, then activating, then deactivating, then idle;
//! 2. rows with a saved profile above rows without ("known before unknown");
//! 3. wired above Wi-Fi;
//! 4. most recently used first;
//! 5. stronger signal first;
//! 6. name, case-insensitive (KDE's locale-aware compare has no equivalent here; 05 §6, risk 6),
//!    then the name as written;
//! 7. the id, so that two rows equal in everything else never swap places between redraws.

use std::cmp::Ordering;

use skarn_panel_proto::panel::{ConnState, DeviceState, NetDevice, NetRow, RowKind};

/// The popup's two sections (KDE's: a saved network out of range is on the Saved page instead).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Section {
    /// Connected, connecting or disconnecting.
    Connected,
    /// Everything else that is listed.
    Available,
}

/// The section of `row`.
pub fn section(row: &NetRow) -> Section {
    match row.conn {
        ConnState::Idle => Section::Available,
        ConnState::Activating | ConnState::Activated | ConnState::Deactivating => Section::Connected,
    }
}

/// Whether the popup's list shows `row`. `device` is the row's device as the replica has it.
///
/// A wired row always shows (an Ethernet device with its cable out says "Cable unplugged"), unless
/// NetworkManager does not manage the device. A Wi-Fi row shows when the network is in range, when
/// something is going on with it, and for a saved hidden network (which never is in range); a
/// saved network that is out of range is on the Saved networks page.
pub fn visible(row: &NetRow, device: Option<&NetDevice>) -> bool {
    match row.kind {
        RowKind::Wired => device.is_some_and(|device| device.state != DeviceState::Unmanaged),
        RowKind::Wifi => row.in_range || row.conn != ConnState::Idle || (row.known.is_some() && row.hidden),
    }
}

fn state_rank(conn: ConnState) -> u8 {
    match conn {
        ConnState::Activated => 0,
        ConnState::Activating => 1,
        ConnState::Deactivating => 2,
        ConnState::Idle => 3,
    }
}

fn type_rank(kind: RowKind) -> u8 {
    match kind {
        RowKind::Wired => 0,
        RowKind::Wifi => 1,
    }
}

/// Which of `a` and `b` is listed first (`Less`: `a` is above).
pub fn compare(a: &NetRow, b: &NetRow) -> Ordering {
    state_rank(a.conn)
        .cmp(&state_rank(b.conn))
        // `Some` sorts above `None` when reversed.
        .then_with(|| b.known.is_some().cmp(&a.known.is_some()))
        .then_with(|| type_rank(a.kind).cmp(&type_rank(b.kind)))
        .then_with(|| {
            let used = |row: &NetRow| row.known.as_ref().and_then(|known| known.last_used);
            // Most recent first, `None` last.
            used(b).cmp(&used(a))
        })
        .then_with(|| b.signal.cmp(&a.signal))
        .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
        .then_with(|| a.name.cmp(&b.name))
        .then_with(|| a.id.cmp(&b.id))
}

/// The rows to list, in order: the visible ones, sorted.
pub fn listed(rows: &[NetRow], devices: &[NetDevice]) -> Vec<NetRow> {
    let mut listed: Vec<NetRow> = rows
        .iter()
        .filter(|row| visible(row, devices.iter().find(|device| device.id == row.device)))
        .cloned()
        .collect();
    listed.sort_by(compare);
    listed
}

/// The title of `row` among `listed`: its name, with the interface in brackets when the same name
/// is listed on another device too (KDE's rule for a profile available twice).
pub fn display_name(row: &NetRow, listed: &[NetRow], devices: &[NetDevice]) -> String {
    let twice = listed
        .iter()
        .any(|other| other.id != row.id && other.name == row.name && other.device != row.device);
    match devices.iter().find(|device| device.id == row.device) {
        Some(device) if twice => format!("{} ({})", row.name, device.iface),
        _ => row.name.clone(),
    }
}

#[cfg(test)]
mod tests {
    use skarn_panel_proto::panel::{KnownProfile, NetDeviceId, NetRowId, WifiSecurity};

    use super::*;

    fn row(id: u64, name: &str) -> NetRow {
        NetRow {
            id: NetRowId(id),
            device: NetDeviceId(1),
            kind: RowKind::Wifi,
            name: name.into(),
            ssid: name.as_bytes().to_vec(),
            signal: 50,
            security: WifiSecurity::Wpa2Psk,
            in_range: true,
            hidden: false,
            known: None,
            conn: ConnState::Idle,
            failure: None,
            active: None,
        }
    }

    fn known(mut row: NetRow, last_used: Option<u64>) -> NetRow {
        row.known = Some(KnownProfile {
            uuid: format!("uuid-{}", row.id.0),
            id: row.name.clone(),
            autoconnect: true,
            last_used,
            secrets_stored: true,
        });
        row
    }

    fn with(mut row: NetRow, change: impl FnOnce(&mut NetRow)) -> NetRow {
        change(&mut row);
        row
    }

    fn order(mut rows: Vec<NetRow>) -> Vec<String> {
        rows.sort_by(compare);
        rows.into_iter().map(|row| row.name).collect()
    }

    fn device(id: u64, iface: &str, state: DeviceState) -> NetDevice {
        NetDevice {
            id: NetDeviceId(id),
            kind: skarn_panel_proto::panel::DeviceKind::Wifi,
            iface: iface.into(),
            state,
            reason: 0,
            carrier: None,
            speed_mbps: None,
            hw_address: String::new(),
        }
    }

    #[test]
    fn connected_rows_come_first() {
        let a = known(with(row(1, "A"), |r| r.signal = 90), Some(1));
        let b = with(row(2, "B"), |r| {
            r.conn = ConnState::Activated;
            r.signal = 10;
        });
        assert_eq!(order(vec![a, b]), ["B", "A"]);
    }

    #[test]
    fn connecting_sits_under_connected_and_above_idle() {
        let a = known(with(row(1, "A"), |r| r.signal = 90), Some(1));
        let b = with(row(2, "B"), |r| r.conn = ConnState::Activating);
        let c = with(row(3, "C"), |r| r.conn = ConnState::Activated);
        assert_eq!(order(vec![a, b, c]), ["C", "B", "A"]);
    }

    #[test]
    fn activating_is_above_deactivating() {
        let a = with(row(1, "A"), |r| r.conn = ConnState::Deactivating);
        let b = with(row(2, "B"), |r| r.conn = ConnState::Activating);
        assert_eq!(order(vec![a, b]), ["B", "A"]);
    }

    #[test]
    fn known_networks_are_above_unknown_ones_even_when_weaker() {
        let a = with(row(1, "A"), |r| r.signal = 90);
        let b = known(with(row(2, "B"), |r| r.signal = 20), None);
        assert_eq!(order(vec![a, b]), ["B", "A"]);
    }

    #[test]
    fn wired_is_above_wifi_when_everything_else_is_equal() {
        let a = known(row(1, "A"), Some(5));
        let b = with(known(row(2, "B"), Some(5)), |r| r.kind = RowKind::Wired);
        assert_eq!(order(vec![a, b]), ["B", "A"]);
    }

    #[test]
    fn the_most_recently_used_is_first_and_never_used_last() {
        let a = known(row(1, "A"), Some(100));
        let b = known(row(2, "B"), Some(200));
        let c = known(row(3, "C"), None);
        assert_eq!(order(vec![a, b, c]), ["B", "A", "C"]);
    }

    #[test]
    fn unknown_networks_go_by_signal() {
        let a = with(row(1, "A"), |r| r.signal = 30);
        let b = with(row(2, "B"), |r| r.signal = 80);
        let c = with(row(3, "C"), |r| r.signal = 55);
        assert_eq!(order(vec![a, b, c]), ["B", "C", "A"]);
    }

    #[test]
    fn names_break_ties_without_regard_to_case() {
        assert_eq!(order(vec![row(1, "beta"), row(2, "Alpha")]), ["Alpha", "beta"]);
        assert_eq!(order(vec![row(1, "b"), row(2, "A"), row(3, "c")]), ["A", "b", "c"]);
        // The same name in two cases: the one as written, upper case first.
        assert_eq!(order(vec![row(2, "net"), row(1, "Net")]), ["Net", "net"]);
    }

    #[test]
    fn the_order_is_total_and_does_not_depend_on_the_input() {
        let rows = vec![
            row(3, "same"),
            row(1, "same"),
            row(2, "same"),
            known(row(4, "k"), Some(9)),
            with(row(5, "w"), |r| r.kind = RowKind::Wired),
        ];
        let expected: Vec<u64> = {
            let mut sorted = rows.clone();
            sorted.sort_by(compare);
            sorted.iter().map(|row| row.id.0).collect()
        };
        assert_eq!(expected[expected.len() - 3..], [1, 2, 3], "equal rows go by id");
        // Every permutation of five rows sorts the same.
        let mut indexes = [0usize, 1, 2, 3, 4];
        let mut seen = 0;
        permute(&mut indexes, 0, &mut |order| {
            let mut shuffled: Vec<NetRow> = order.iter().map(|i| rows[*i].clone()).collect();
            shuffled.sort_by(compare);
            assert_eq!(shuffled.iter().map(|row| row.id.0).collect::<Vec<_>>(), expected);
            seen += 1;
        });
        assert_eq!(seen, 120);
    }

    fn permute(items: &mut [usize], from: usize, each: &mut impl FnMut(&[usize])) {
        if from == items.len() {
            each(items);
            return;
        }
        for i in from..items.len() {
            items.swap(from, i);
            permute(items, from + 1, each);
            items.swap(from, i);
        }
    }

    #[test]
    fn what_is_listed() {
        let devices = [device(1, "wlan0", DeviceState::Disconnected)];
        let out_of_range = known(with(row(1, "far"), |r| r.in_range = false), Some(1));
        let hidden = known(
            with(row(2, "secret"), |r| {
                r.in_range = false;
                r.hidden = true;
            }),
            Some(1),
        );
        let unknown_far = with(row(3, "ghost"), |r| r.in_range = false);
        let near = row(4, "near");
        let connecting_far = with(row(5, "going"), |r| {
            r.in_range = false;
            r.conn = ConnState::Activating;
        });
        let names: Vec<String> = listed(&[out_of_range, hidden, unknown_far, near, connecting_far], &devices)
            .into_iter()
            .map(|row| row.name)
            .collect();
        assert_eq!(names, ["going", "secret", "near"]);
    }

    #[test]
    fn an_ethernet_row_lists_with_its_cable_out_but_not_when_unmanaged() {
        let wired = with(row(1, "eno1"), |r| {
            r.kind = RowKind::Wired;
            r.in_range = false;
        });
        let managed = [device(1, "eno1", DeviceState::Unavailable)];
        assert_eq!(listed(std::slice::from_ref(&wired), &managed).len(), 1);
        let unmanaged = [device(1, "eno1", DeviceState::Unmanaged)];
        assert!(listed(std::slice::from_ref(&wired), &unmanaged).is_empty());
        assert!(listed(&[wired], &[]).is_empty(), "no device, no row");
    }

    #[test]
    fn sections_follow_the_connection() {
        assert_eq!(section(&row(1, "a")), Section::Available);
        for conn in [ConnState::Activating, ConnState::Activated, ConnState::Deactivating] {
            assert_eq!(section(&with(row(1, "a"), |r| r.conn = conn)), Section::Connected);
        }
    }

    #[test]
    fn a_name_on_two_devices_gets_its_interface() {
        let devices = [
            device(1, "wlan0", DeviceState::Disconnected),
            device(2, "wlan1", DeviceState::Disconnected),
        ];
        let a = row(1, "Home");
        let b = with(row(2, "Home"), |r| r.device = NetDeviceId(2));
        let c = row(3, "Other");
        let rows = [a.clone(), b.clone(), c.clone()];
        assert_eq!(display_name(&a, &rows, &devices), "Home (wlan0)");
        assert_eq!(display_name(&b, &rows, &devices), "Home (wlan1)");
        assert_eq!(display_name(&c, &rows, &devices), "Other");
        // The same name twice on one device is two profiles of one device: no suffix.
        let d = row(4, "Home");
        assert_eq!(display_name(&a, &[a.clone(), d], &devices), "Home");
    }
}
