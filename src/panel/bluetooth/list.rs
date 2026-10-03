//! What the Bluetooth popup lists, as plain data (05 §2.8.3): the sections, the rows, their words,
//! glyphs and default actions, and the heights the popup lays them out with. Drawing is the
//! popup's; everything here is a pure function of the lists ([`super::sort::Lists`]) and is
//! tested without a panel.

use skarn_panel_proto::panel::{BtDevice, BtDeviceId, BtKind, BtOp};

use super::{
    sort::{Lists, Row},
    strings,
};

/// A device row's height.
pub const ROW: i32 = 52;
/// The gap between rows.
pub const GAP: i32 = 2;
/// A section heading's height.
pub const HEADING: i32 = 28;
/// A line of text standing in for an empty section.
pub const EMPTY: i32 = 36;
/// A line of the details block, and the controls under it.
pub const DETAIL_LINE: i32 = 18;
pub const CONTROLS: i32 = 36;
/// The details block's padding above and below.
pub const DETAIL_PAD: i32 = 8;

/// One thing in the scrolling body, top to bottom.
#[derive(Clone, Debug, PartialEq)]
pub enum Item {
    /// A section heading ("Connected", "Paired devices", "Nearby devices").
    Heading(String),
    /// The divider before the nearby devices known only by their address.
    Divider(String),
    /// A device.
    Row(Row),
    /// The details of the expanded device, under its row.
    Details(Row),
    /// A line where a section would be empty.
    Empty(String),
}

impl Item {
    /// Its height; `detail_lines` is how many info lines the details block has.
    pub fn height(&self) -> i32 {
        match self {
            Item::Heading(_) | Item::Divider(_) => HEADING,
            Item::Row(_) => ROW + GAP,
            Item::Details(row) => details_height(detail_count(&row.device)),
            Item::Empty(_) => EMPTY,
        }
    }
}

/// The height of a details block of `lines` info lines and the controls row.
pub fn details_height(lines: i32) -> i32 {
    DETAIL_PAD + lines * DETAIL_LINE + DETAIL_PAD + CONTROLS + DETAIL_PAD
}

/// How many info lines a device's details have: its address, its adapter and, when it offers
/// any, its services.
pub fn detail_count(device: &BtDevice) -> i32 {
    2 + i32::from(!device.profiles.is_empty())
}

/// The body for `lists`: the connected devices, the paired ones, then the nearby ones, each with
/// its heading, the expanded device's details under its row, and a line where a section is empty.
/// `scanning`: the helper holds a discovery session; `nearby_shown`: the adapter is powered, so a
/// "nearby" section makes sense.
pub fn items(lists: &Lists, expanded: Option<BtDeviceId>, scanning: bool, nearby_shown: bool) -> Vec<Item> {
    let mut items = Vec::new();
    let push_rows = |items: &mut Vec<Item>, rows: &[Row]| {
        for row in rows {
            items.push(Item::Row(row.clone()));
            if expanded == Some(row.device.id) {
                items.push(Item::Details(row.clone()));
            }
        }
    };
    if !lists.connected.is_empty() {
        items.push(Item::Heading(strings::HEADING_CONNECTED.to_owned()));
        push_rows(&mut items, &lists.connected);
    }
    items.push(Item::Heading(strings::HEADING_PAIRED.to_owned()));
    if lists.paired.is_empty() && lists.connected.is_empty() {
        items.push(Item::Empty(strings::NO_PAIRED.to_owned()));
    } else {
        push_rows(&mut items, &lists.paired);
    }
    if nearby_shown {
        items.push(Item::Heading(strings::HEADING_NEARBY.to_owned()));
        if lists.nearby_named.is_empty() && lists.nearby_unnamed.is_empty() {
            let line = if scanning {
                strings::NO_NEARBY_SCANNING
            } else {
                strings::NO_NEARBY
            };
            items.push(Item::Empty(line.to_owned()));
        }
        push_rows(&mut items, &lists.nearby_named);
        if !lists.nearby_unnamed.is_empty() {
            items.push(Item::Divider(strings::unnamed_heading(lists.nearby_unnamed.len())));
            push_rows(&mut items, &lists.nearby_unnamed);
        }
    }
    items
}

/// The body's total height.
pub fn content_height(items: &[Item]) -> i32 {
    items.iter().map(Item::height).sum()
}

/// What a row's button does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    Connect,
    Disconnect,
    Pair,
    /// The device is busy: the row shows a spinner and no button.
    Busy,
}

impl Action {
    /// The button's label, `None` while busy.
    pub fn label(self) -> Option<&'static str> {
        match self {
            Action::Connect => Some(strings::CONNECT),
            Action::Disconnect => Some(strings::DISCONNECT),
            Action::Pair => Some(strings::PAIR),
            Action::Busy => None,
        }
    }
}

/// The default action of `device` (a click on its button, Enter on its row): disconnect when
/// connected, connect when paired, pair otherwise; none while an operation runs.
pub fn default_action(device: &BtDevice) -> Action {
    if device.op != BtOp::Idle {
        Action::Busy
    } else if device.connected {
        Action::Disconnect
    } else if device.paired {
        Action::Connect
    } else {
        Action::Pair
    }
}

/// The glyph of a device's kind (Nerd Font, Material Design set).
pub fn kind_glyph(kind: BtKind) -> &'static str {
    match kind {
        BtKind::Computer => "\u{f0322}",
        BtKind::Phone => "\u{f011c}",
        BtKind::Modem => "\u{f0b52}",
        BtKind::Network => "\u{f05a9}",
        BtKind::Headset => "\u{f02ce}",
        BtKind::Headphones => "\u{f02cb}",
        BtKind::AudioVideo => "\u{f04c3}",
        BtKind::Keyboard => "\u{f030c}",
        BtKind::Mouse => "\u{f037d}",
        BtKind::Joypad => "\u{f0297}",
        BtKind::Tablet => "\u{f04f7}",
        BtKind::Peripheral => "\u{f0fb0}",
        BtKind::Camera => "\u{f0100}",
        BtKind::Printer => "\u{f042a}",
        BtKind::Imaging => "\u{f06ab}",
        BtKind::Wearable => "\u{f04e8}",
        BtKind::Toy => "\u{f0f1f}",
        BtKind::Health => "\u{f02d1}",
        BtKind::Unknown => "\u{f00af}",
    }
}

/// The text under a device's name: what it is doing, or why it failed, or (joined with " · ") that
/// it is connected, what it is, its battery and, for a nearby device, its signal.
pub fn subtitle(device: &BtDevice, nearby: bool) -> String {
    if let Some(busy) = strings::busy(device.op) {
        return busy.to_owned();
    }
    if let Some(failure) = &device.failure {
        return strings::failure(failure);
    }
    let mut parts = Vec::new();
    if device.connected {
        parts.push(strings::CONNECTED_WORD.to_owned());
    }
    parts.push(strings::kind_label(device.kind, device.profiles));
    if let Some(percent) = device.battery {
        parts.push(strings::battery(percent));
    }
    if let Some(rssi) = device.rssi.filter(|_| nearby) {
        parts.push(strings::signal(rssi));
    }
    parts.join(" \u{b7} ")
}

/// The info lines of the details block: address, adapter (name and `hciN`) and services.
pub fn detail_lines(device: &BtDevice, adapter: Option<(&str, &str)>) -> Vec<(&'static str, String)> {
    let mut lines = vec![(strings::ADDRESS, device.address.clone())];
    lines.push((
        strings::ADAPTER,
        match adapter {
            Some((name, hci)) => format!("{name} ({hci})"),
            None => String::new(),
        },
    ));
    let services = strings::profile_words(device.profiles);
    if !services.is_empty() {
        lines.push((strings::SERVICES, services.join(", ")));
    }
    lines
}

#[cfg(test)]
mod tests {
    use skarn_panel_proto::panel::{BtFailure, BtProfiles};

    use super::*;
    use crate::panel::{bluetooth::sort, fixtures_bt};

    fn device(id: u64, name: &str, paired: bool, connected: bool, rssi: Option<i16>) -> BtDevice {
        fixtures_bt::device(id, Some(name), BtKind::Headphones, paired, connected, rssi)
    }

    #[test]
    fn the_default_action_follows_the_device() {
        assert_eq!(default_action(&device(1, "A", false, false, None)), Action::Pair);
        assert_eq!(default_action(&device(1, "A", true, false, None)), Action::Connect);
        assert_eq!(default_action(&device(1, "A", true, true, None)), Action::Disconnect);
        let mut busy = device(1, "A", true, false, None);
        busy.op = BtOp::Connecting;
        assert_eq!(default_action(&busy), Action::Busy);
        assert_eq!(Action::Busy.label(), None);
        assert_eq!(Action::Pair.label(), Some("Pair"));
    }

    #[test]
    fn the_subtitle_joins_what_is_known_and_never_guesses() {
        let mut headphones = device(1, "A", true, true, None);
        headphones.battery = Some(80);
        assert_eq!(
            subtitle(&headphones, false),
            "Connected \u{b7} Headphones \u{b7} 80% battery"
        );
        let nearby = device(2, "B", false, false, Some(-62));
        assert_eq!(subtitle(&nearby, true), "Headphones \u{b7} -62 dBm");
        assert_eq!(
            subtitle(&nearby, false),
            "Headphones",
            "a paired device shows no signal"
        );
        let mut unknown = device(3, "C", false, false, None);
        unknown.kind = BtKind::Unknown;
        unknown.profiles = BtProfiles::HID;
        assert_eq!(subtitle(&unknown, true), "Input", "no signal when BlueZ gives none");
        let mut busy = device(4, "D", true, false, None);
        busy.op = BtOp::Connecting;
        assert_eq!(subtitle(&busy, false), "Connecting\u{2026}");
        let mut failed = device(5, "E", true, false, None);
        failed.failure = Some(BtFailure::HostDown);
        assert_eq!(subtitle(&failed, false), "The device is not reachable");
    }

    #[test]
    fn every_kind_has_a_glyph_from_the_material_set() {
        let kinds = [
            BtKind::Computer,
            BtKind::Phone,
            BtKind::Modem,
            BtKind::Network,
            BtKind::Headset,
            BtKind::Headphones,
            BtKind::AudioVideo,
            BtKind::Keyboard,
            BtKind::Mouse,
            BtKind::Joypad,
            BtKind::Tablet,
            BtKind::Peripheral,
            BtKind::Camera,
            BtKind::Printer,
            BtKind::Imaging,
            BtKind::Wearable,
            BtKind::Toy,
            BtKind::Health,
            BtKind::Unknown,
        ];
        let mut seen = std::collections::HashSet::new();
        for kind in kinds {
            let glyph = kind_glyph(kind);
            assert_eq!(glyph.chars().count(), 1, "{kind:?}");
            assert!(
                ('\u{f0001}'..='\u{f1af0}').contains(&glyph.chars().next().unwrap()),
                "{kind:?}"
            );
            assert!(seen.insert(glyph), "{kind:?} shares its glyph");
        }
    }

    #[test]
    fn the_body_has_its_sections_headings_and_the_unnamed_divider() {
        let mut connected = device(1, "Buds", true, true, None);
        connected.battery = Some(50);
        let devices = [
            connected,
            device(2, "Kbd", true, false, None),
            device(3, "Speaker", false, false, Some(-60)),
            fixtures_bt::device(4, None, BtKind::Unknown, false, false, Some(-70)),
            fixtures_bt::device(5, None, BtKind::Unknown, false, false, Some(-80)),
        ];
        let lists = sort::lists(&devices, &[fixtures_bt::adapter()], false);
        let items = items(&lists, None, true, true);
        let words: Vec<String> = items
            .iter()
            .map(|item| match item {
                Item::Heading(text) | Item::Divider(text) | Item::Empty(text) => text.clone(),
                Item::Row(row) => format!("row {}", row.title),
                Item::Details(row) => format!("details {}", row.title),
            })
            .collect();
        assert_eq!(
            words,
            [
                "Connected",
                "row Buds",
                "Paired devices",
                "row Kbd",
                "Nearby devices",
                "row Speaker",
                "Unnamed devices (2)",
                "row AA-BB-CC-DD-EE-04",
                "row AA-BB-CC-DD-EE-05",
            ]
        );
        // The expanded device's details sit right under its row.
        let items = super::items(&lists, Some(BtDeviceId(2)), true, true);
        let at = items.iter().position(|item| matches!(item, Item::Details(_))).unwrap();
        assert!(matches!(&items[at - 1], Item::Row(row) if row.device.id == BtDeviceId(2)));
        assert_eq!(items[at].height(), details_height(2));
        assert_eq!(content_height(&items), items.iter().map(Item::height).sum::<i32>());
    }

    #[test]
    fn an_empty_section_says_so_and_a_powered_off_adapter_has_no_nearby_section() {
        let empty = Lists::default();
        let on = items(&empty, None, true, true);
        assert_eq!(
            on,
            [
                Item::Heading("Paired devices".into()),
                Item::Empty(strings::NO_PAIRED.into()),
                Item::Heading("Nearby devices".into()),
                Item::Empty(strings::NO_NEARBY_SCANNING.into()),
            ]
        );
        let stopped = items(&empty, None, false, true);
        assert_eq!(stopped[3], Item::Empty(strings::NO_NEARBY.into()));
        let off = items(&empty, None, false, false);
        assert_eq!(off.len(), 2);
    }

    #[test]
    fn the_details_name_the_adapter_and_the_services() {
        let mut device = device(1, "A", true, false, None);
        assert_eq!(detail_count(&device), 2);
        device.profiles = BtProfiles::AUDIO | BtProfiles::HID;
        assert_eq!(detail_count(&device), 3);
        let lines = detail_lines(&device, Some(("skarn", "hci0")));
        assert_eq!(lines[0], (strings::ADDRESS, device.address.clone()));
        assert_eq!(lines[1].1, "skarn (hci0)");
        assert_eq!(lines[2], (strings::SERVICES, "Input, Audio".to_owned()));
    }
}
