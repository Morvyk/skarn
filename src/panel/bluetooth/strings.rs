//! The Bluetooth button's and popup's words (05 §2.8). Our own wording: nothing here is KDE's.

use skarn_panel_proto::{
    common::Unavailable,
    panel::{AgentState, AgentWhy, BtFailure, BtKind, BtOp, BtProfiles, ServiceState},
};

/// The tooltip's first line.
pub const TOOLTIP: &str = "Bluetooth";
/// What the tooltip says when nothing is known.
pub const TOOLTIP_UNAVAILABLE: &str = "Bluetooth unavailable";
/// The tooltip's state lines.
pub const TOOLTIP_OFF: &str = "Off";
pub const TOOLTIP_NO_ADAPTER: &str = "No adapter";
pub const TOOLTIP_NONE_CONNECTED: &str = "No connected devices";
/// The last tooltip line while the adapter can be switched with the middle button.
pub const TOOLTIP_HINT: &str = "Middle-click: turn Bluetooth off/on";

/// The command the "not installed" and "not running" cards offer to copy.
pub const ENABLE_COMMAND: &str = "systemctl enable --now bluetooth";
/// The button that copies it.
pub const COPY_COMMAND: &str = "Copy command";

/// "1 device connected", "3 devices connected".
pub fn connected(count: usize) -> String {
    match count {
        1 => "1 device connected".to_owned(),
        n => format!("{n} devices connected"),
    }
}

/// One connected device in the tooltip: a bullet, its name and, when BlueZ reports one, its battery.
pub fn connected_line(name: &str, battery: Option<u8>) -> String {
    match battery {
        Some(percent) => format!("\u{2022} {name} ({percent}%)"),
        None => format!("\u{2022} {name}"),
    }
}

/// What a placeholder card says: the headline, the paragraph and whether it offers the command.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Message {
    pub headline: String,
    pub line: String,
    /// The card offers [`ENABLE_COMMAND`] as a button.
    pub copy: bool,
    /// The card offers [`TURN_ON`] as a button.
    pub turn_on: bool,
}

fn message(headline: &str, line: &str, copy: bool) -> Message {
    Message {
        headline: headline.to_owned(),
        line: line.to_owned(),
        copy,
        turn_on: false,
    }
}

/// The message for a service that is not ready, `None` for one that is (05 §2.8.3's table).
/// `state` is what the helper last reported for the Bluetooth service, `None` before it reported.
pub fn unavailable(state: Option<&ServiceState>) -> Option<Message> {
    Some(match state {
        None | Some(ServiceState::Starting) => message(
            "Looking for the Bluetooth service",
            "The panel helper has not reported yet.",
            false,
        ),
        Some(ServiceState::Ready) => return None,
        Some(ServiceState::Disabled) => message(
            "The Bluetooth panel is switched off",
            "Set enable = true in [panel.bluetooth] to use it.",
            false,
        ),
        Some(ServiceState::Taken { .. }) => message(
            "Bluetooth is handled by another program",
            "Another program owns what the panel needs.",
            false,
        ),
        Some(ServiceState::Unavailable { reason, detail }) => match reason {
            Unavailable::NotInstalled => message(
                "Bluetooth is not installed",
                &format!("Install BlueZ (the bluez and bluez-utils packages), then run {ENABLE_COMMAND}."),
                true,
            ),
            Unavailable::NotRunning => message(
                "The Bluetooth service is not running",
                &format!("Start it with {ENABLE_COMMAND}."),
                true,
            ),
            Unavailable::NoSystemBus => message("No system D-Bus", "The panel cannot reach the system bus.", false),
            _ => message(
                "Bluetooth is unavailable",
                if detail.is_empty() {
                    "The Bluetooth service did not start."
                } else {
                    detail
                },
                false,
            ),
        },
    })
}

/// No adapter in BlueZ or in the sysfs.
pub fn no_adapter() -> Message {
    message(
        "No Bluetooth adapter found",
        "Check that the adapter is plugged in and its driver loaded.",
        false,
    )
}

/// A hardware switch has Bluetooth off.
pub fn hardware_blocked() -> Message {
    message(
        "Bluetooth is turned off by a hardware switch",
        "Turn the switch on, then Bluetooth can be used again.",
        false,
    )
}

/// Powered off, or soft-blocked by rfkill: one button turns it on (unblocking first).
pub fn off() -> Message {
    Message {
        turn_on: true,
        ..message(
            "Bluetooth is off",
            "Turn it on to see your devices and find new ones.",
            false,
        )
    }
}

/// The switch's label.
pub const SWITCH: &str = "Bluetooth";
/// The airplane button's name (its anchor's label).
pub const AIRPLANE: &str = "Airplane mode";
/// The settings button's name.
pub const SETTINGS: &str = "Bluetooth settings";
/// The card's button that powers the adapters on.
pub const TURN_ON: &str = "Turn on";

// ---- the lists ----
pub const HEADING_CONNECTED: &str = "Connected";
pub const HEADING_PAIRED: &str = "Paired devices";
pub const HEADING_NEARBY: &str = "Nearby devices";
pub const SEARCHING: &str = "Searching for devices\u{2026}";
pub const SCAN_AGAIN: &str = "Scan again";
pub const NO_PAIRED: &str = "No devices paired";
pub const NO_NEARBY_SCANNING: &str = "No devices found yet";
pub const NO_NEARBY: &str = "No nearby devices";

/// The divider before the nearby devices BlueZ knows only by address.
pub fn unnamed_heading(count: usize) -> String {
    format!("Unnamed devices ({count})")
}

// ---- the pairing card ----
pub const CANCEL: &str = "Cancel";
pub const REJECT: &str = "Reject";
pub const ACCEPT: &str = "Accept";
pub const ACCEPT_TRUST: &str = "Accept and trust";
pub const ENTER_HINT: &str = "Press Enter when done.";
pub const PASSKEY_PLACEHOLDER: &str = "Code";
pub const PIN_PLACEHOLDER: &str = "PIN";

/// The title of a pairing the user started.
pub fn pair_title(name: &str) -> String {
    format!("Pair with {name}")
}

/// The title of a pairing a nearby device started.
pub fn remote_title(name: &str) -> String {
    format!("{name} wants to pair with this computer")
}

pub fn connect_title(name: &str) -> String {
    format!("{name} wants to connect")
}

pub fn service_hint(name: &str, service: &str) -> String {
    format!("Allow {name} to use {service}?")
}

pub fn confirm_hint(name: &str) -> String {
    format!("Make sure this code is shown on {name}.")
}

pub fn type_passkey_hint(name: &str) -> String {
    format!("Type the code shown on {name}.")
}

pub fn type_pin_hint(name: &str) -> String {
    format!("Type the PIN for {name}.")
}

pub fn display_hint(name: &str) -> String {
    format!("Type this code on {name}, then press Enter.")
}

pub fn authorize_hint(name: &str) -> String {
    format!("Allow {name} to use this computer\u{2019}s Bluetooth?")
}

/// The first line of the bar button's tooltip while a prompt waits.
pub fn tooltip_prompt(name: &str) -> String {
    format!("{name} is waiting for you")
}

// ---- the buttons ----
pub const CONNECT: &str = "Connect";
pub const DISCONNECT: &str = "Disconnect";
pub const PAIR: &str = "Pair";
pub const FORGET: &str = "Forget";
pub const KEEP: &str = "Keep";
pub const FORGET_ASK: &str = "Forget this device?";
pub const TRUST: &str = "Trust this device";

// ---- the details ----
pub const ADDRESS: &str = "Address";
pub const ADAPTER: &str = "Adapter";
pub const SERVICES: &str = "Services";

/// The line under the header while the pairing agent is not ours.
pub fn agent_line(state: AgentState) -> Option<&'static str> {
    match state {
        AgentState::Registered => None,
        AgentState::NotRegistered(AgentWhy::Disabled) => Some("Pairing requests from other devices are off"),
        AgentState::NotRegistered(_) => Some("Pairing requests are handled by another program"),
    }
}

/// What a device is: its kind, or, when BlueZ cannot say, what it does.
pub fn kind_label(kind: BtKind, profiles: BtProfiles) -> String {
    match kind {
        BtKind::Computer => "Computer",
        BtKind::Phone => "Phone",
        BtKind::Modem => "Modem",
        BtKind::Network => "Network device",
        BtKind::Headset => "Headset",
        BtKind::Headphones => "Headphones",
        BtKind::AudioVideo => "Audio device",
        BtKind::Keyboard => "Keyboard",
        BtKind::Mouse => "Mouse",
        BtKind::Joypad => "Game controller",
        BtKind::Tablet => "Drawing tablet",
        BtKind::Peripheral => "Input device",
        BtKind::Camera => "Camera",
        BtKind::Printer => "Printer",
        BtKind::Imaging => "Imaging device",
        BtKind::Wearable => "Wearable",
        BtKind::Toy => "Toy",
        BtKind::Health => "Health device",
        BtKind::Unknown => {
            let words = profile_words(profiles);
            return if words.is_empty() {
                "Other device".to_owned()
            } else {
                words.join(", ")
            };
        }
    }
    .to_owned()
}

/// The profiles of a device, in words.
pub fn profile_words(profiles: BtProfiles) -> Vec<&'static str> {
    [
        (BtProfiles::FILE_TRANSFER, "File transfer"),
        (BtProfiles::SEND_FILE, "Send file"),
        (BtProfiles::HID, "Input"),
        (BtProfiles::AUDIO, "Audio"),
        (BtProfiles::NETWORK, "Network"),
    ]
    .into_iter()
    .filter(|(flag, _)| profiles.contains(*flag))
    .map(|(_, word)| word)
    .collect()
}

/// "80% battery".
pub fn battery(percent: u8) -> String {
    format!("{percent}% battery")
}

/// "-62 dBm".
pub fn signal(rssi: i16) -> String {
    format!("{rssi} dBm")
}

/// What a device is doing, while it does it.
pub fn busy(op: BtOp) -> Option<&'static str> {
    match op {
        BtOp::Idle => None,
        BtOp::Connecting => Some("Connecting\u{2026}"),
        BtOp::Disconnecting => Some("Disconnecting\u{2026}"),
        BtOp::Pairing => Some("Pairing\u{2026}"),
        BtOp::Forgetting => Some("Removing\u{2026}"),
    }
}

/// Why an attempt failed, in our words.
pub fn failure(failure: &BtFailure) -> String {
    match failure {
        BtFailure::HostDown => "The device is not reachable".to_owned(),
        BtFailure::NotReady => "Bluetooth is not ready".to_owned(),
        BtFailure::AuthFailed => "Pairing failed".to_owned(),
        BtFailure::AuthRejected => "Pairing was rejected".to_owned(),
        BtFailure::AuthTimeout => "Pairing timed out".to_owned(),
        BtFailure::AuthCanceled => "Pairing was cancelled".to_owned(),
        BtFailure::ConnectionFailed => "Connection failed".to_owned(),
        BtFailure::InProgress => "Another operation is in progress".to_owned(),
        BtFailure::ProfileUnavailable => "The device offers nothing this computer can use".to_owned(),
        BtFailure::Other(text) => format!("Failed: {text}"),
    }
}

/// The title of the notification for a failed attempt on `name`.
pub fn failure_title(op: BtOp, name: &str) -> String {
    match op {
        BtOp::Pairing => format!("Could not pair with {name}"),
        BtOp::Disconnecting => format!("Could not disconnect {name}"),
        BtOp::Forgetting => format!("Could not remove {name}"),
        BtOp::Connecting | BtOp::Idle => format!("Could not connect to {name}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_state_of_the_table_has_its_words() {
        assert_eq!(unavailable(Some(&ServiceState::Ready)), None);
        let reason = |reason| {
            unavailable(Some(&ServiceState::Unavailable {
                reason,
                detail: "boom".into(),
            }))
            .unwrap()
        };
        let installed = reason(Unavailable::NotInstalled);
        assert_eq!(installed.headline, "Bluetooth is not installed");
        assert!(installed.copy && installed.line.contains(ENABLE_COMMAND));
        let running = reason(Unavailable::NotRunning);
        assert_eq!(running.headline, "The Bluetooth service is not running");
        assert!(running.copy);
        assert!(!reason(Unavailable::NoSystemBus).copy);
        assert_eq!(reason(Unavailable::Failed).line, "boom");
        assert!(unavailable(None).unwrap().headline.contains("Looking"));
        assert!(unavailable(Some(&ServiceState::Disabled))
            .unwrap()
            .line
            .contains("[panel.bluetooth]"));
        assert!(off().turn_on && !off().copy);
        assert!(!no_adapter().turn_on && !hardware_blocked().turn_on);
    }

    #[test]
    fn the_connected_count_is_plural_but_for_one() {
        assert_eq!(connected(1), "1 device connected");
        assert_eq!(connected(3), "3 devices connected");
        assert_eq!(connected_line("Buds", Some(80)), "\u{2022} Buds (80%)");
        assert_eq!(connected_line("Buds", None), "\u{2022} Buds");
    }

    #[test]
    fn a_device_is_named_by_its_kind_or_by_what_it_does() {
        assert_eq!(kind_label(BtKind::Keyboard, BtProfiles::empty()), "Keyboard");
        assert_eq!(kind_label(BtKind::Unknown, BtProfiles::empty()), "Other device");
        assert_eq!(
            kind_label(BtKind::Unknown, BtProfiles::HID | BtProfiles::AUDIO),
            "Input, Audio"
        );
    }

    #[test]
    fn every_failure_has_words_and_the_agent_line_says_who_has_pairing() {
        for failure_kind in [
            BtFailure::HostDown,
            BtFailure::NotReady,
            BtFailure::AuthFailed,
            BtFailure::AuthRejected,
            BtFailure::AuthTimeout,
            BtFailure::AuthCanceled,
            BtFailure::ConnectionFailed,
            BtFailure::InProgress,
            BtFailure::ProfileUnavailable,
            BtFailure::Other("x".into()),
        ] {
            assert!(!failure(&failure_kind).is_empty());
        }
        assert_eq!(agent_line(AgentState::Registered), None);
        assert!(agent_line(AgentState::NotRegistered(AgentWhy::Refused))
            .unwrap()
            .contains("another program"));
        assert!(agent_line(AgentState::NotRegistered(AgentWhy::Disabled))
            .unwrap()
            .contains("off"));
        assert_eq!(failure_title(BtOp::Pairing, "Buds"), "Could not pair with Buds");
        assert_eq!(busy(BtOp::Idle), None);
    }
}
