//! The Network button's and popup's words (05 §2.8). Our own wording: nothing here is KDE's.
//! The placeholder states come from NB.0, the rows' words from NET.2, the password flow's from
//! NET.3.

use skarn_panel_proto::{
    common::Unavailable,
    panel::{
        AgentState, AgentWhy, ConnState, DeviceState, NetDevice, NetFailure, NetRow, RowKind, ServiceState,
        WifiSecurity,
    },
};

/// The tooltip's first line.
pub const TOOLTIP: &str = "Network";
/// The last tooltip line while the radio can be switched with the middle button.
pub const TOOLTIP_HINT: &str = "Middle-click: turn Wi-Fi off/on";
/// What the tooltip says when nothing is known.
pub const TOOLTIP_UNAVAILABLE: &str = "Network unavailable";
pub const TOOLTIP_NO_CONNECTION: &str = "No connection";
pub const TOOLTIP_AIRPLANE: &str = "Airplane mode";
pub const TOOLTIP_WIFI_OFF: &str = "Wi-Fi is off";

/// The command the "not installed" and "not running" cards offer to copy.
pub const ENABLE_COMMAND: &str = "systemctl enable --now NetworkManager";
/// The button that copies it.
pub const COPY_COMMAND: &str = "Copy command";

// ---- the popup's chrome ---------------------------------------------------------------------

pub const WIFI_SWITCH: &str = "Wi-Fi";
pub const WIFI_HARDWARE_OFF: &str = "Turned off by a hardware switch";
pub const RESCAN: &str = "Rescan";
pub const SETTINGS: &str = "Network settings";
pub const SECTION_CONNECTED: &str = "Connected";
pub const SECTION_AVAILABLE: &str = "Available";
pub const SAVED_NETWORKS: &str = "Saved networks";
pub const SAVED_TITLE: &str = "Saved networks";
pub const BACK: &str = "Back";
pub const CONNECT: &str = "Connect";
pub const DISCONNECT: &str = "Disconnect";
pub const CANCEL: &str = "Cancel";
pub const FORGET: &str = "Forget";
pub const KEEP: &str = "Keep";
pub const AUTOCONNECT: &str = "Connect automatically";
pub const TURN_ON: &str = "Turn on";
pub const TURN_OFF: &str = "Turn off";
pub const LOG_IN: &str = "Log in";
pub const PORTAL: &str = "You need to log in to this network";
pub const SAVED_MARK: &str = "Saved";

/// The line under the header while the secret agent is not ours (05 §2.8.2's table); `None` while
/// it is registered.
pub fn agent_line(agent: AgentState) -> Option<&'static str> {
    match agent {
        AgentState::Registered => None,
        AgentState::NotRegistered(AgentWhy::Refused) => Some("Password prompts are handled by another program"),
        AgentState::NotRegistered(AgentWhy::Disabled) => Some("Password prompts are off"),
        AgentState::NotRegistered(AgentWhy::NoSession) => Some("Password prompts need a login session"),
    }
}

// ---- rows -------------------------------------------------------------------------------------

/// A link rate in words: `866 Mbit/s`, `1 Gbit/s`, `2.5 Gbit/s`.
pub fn rate(mbps: u32) -> String {
    if mbps >= 1000 {
        let gbps = f64::from(mbps) / 1000.0;
        if mbps % 1000 == 0 {
            format!("{} Gbit/s", mbps / 1000)
        } else {
            format!("{gbps:.1} Gbit/s")
        }
    } else {
        format!("{mbps} Mbit/s")
    }
}

/// What a security is called in a row's subtitle.
pub fn security(security: WifiSecurity) -> &'static str {
    match security {
        WifiSecurity::None => "Open",
        WifiSecurity::Owe => "Open (encrypted)",
        WifiSecurity::Wep => "WEP (insecure)",
        WifiSecurity::WpaPsk => "WPA",
        WifiSecurity::Wpa2Psk => "WPA2",
        WifiSecurity::Sae => "WPA3",
        WifiSecurity::WpaEap | WifiSecurity::Wpa2Eap | WifiSecurity::Wpa3Eap => "Enterprise",
        WifiSecurity::Unsupported => "Not supported",
    }
}

/// Whether a network of this security shows a lock.
pub fn locked(security: WifiSecurity) -> bool {
    !matches!(security, WifiSecurity::None | WifiSecurity::Owe)
}

/// The failure in words, for a row's subtitle.
pub fn failure(failure: &NetFailure) -> &'static str {
    match failure {
        NetFailure::WrongPassword => "Wrong password",
        NetFailure::NoSecrets => "No password was given",
        NetFailure::SsidNotFound => "Network not found",
        NetFailure::Dhcp => "No address from the router",
        NetFailure::Config => "Network configuration failed",
        NetFailure::Timeout => "Timed out",
        NetFailure::CableUnplugged => "Cable unplugged",
        NetFailure::Denied => "Not allowed",
        NetFailure::Unsupported => "Set up in Network settings",
        NetFailure::Other(_) | NetFailure::Rejected(_) => "Could not connect",
    }
}

/// What the device's state says while a connection is being made.
pub fn progress(state: DeviceState) -> &'static str {
    match state {
        DeviceState::NeedAuth => "Authenticating",
        DeviceState::IpConfig | DeviceState::IpCheck | DeviceState::Secondaries => "Getting an address",
        _ => "Connecting",
    }
}

/// `then` (Unix seconds) as a person says it of `now`: minutes, hours, yesterday, then a date.
/// `offset_s` is the local time's distance from UTC.
pub fn last_used(now: i64, then: i64, offset_s: i32) -> String {
    let age = (now - then).max(0);
    let plural = |n: i64, unit: &str| format!("{n} {unit}{} ago", if n == 1 { "" } else { "s" });
    match age {
        0..=59 => "just now".to_owned(),
        60..=3599 => plural(age / 60, "minute"),
        3600..=86_399 => plural(age / 3600, "hour"),
        _ => {
            let day = |t: i64| (t + i64::from(offset_s)).div_euclid(86_400);
            if day(now) - day(then) == 1 {
                "yesterday".to_owned()
            } else {
                date(day(then))
            }
        }
    }
}

/// `day` (days since 1970-01-01) as `5 Sep 2026`.
fn date(day: i64) -> String {
    // The civil-from-days algorithm of H. Hinnant (public domain).
    let z = day + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let year = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day_of_month = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if month <= 2 { year + 1 } else { year };
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    format!("{day_of_month} {} {year}", MONTHS[(month - 1) as usize])
}

/// The subtitle of a row (05 §2.8.2): the failure in words; the progress of a connection being
/// made; the link of a connected one; "Last used" of a known one; the security of an unknown one.
pub fn subtitle(row: &NetRow, device: Option<&NetDevice>, now: i64, offset_s: i32) -> String {
    if row.conn == ConnState::Idle {
        if let Some(failed) = &row.failure {
            return failure(failed).to_owned();
        }
    }
    match row.conn {
        ConnState::Activating => {
            return progress(device.map_or(DeviceState::Preparing, |device| device.state)).to_owned();
        }
        ConnState::Deactivating => return "Disconnecting".to_owned(),
        ConnState::Activated => {
            let link = row.active.as_ref().and_then(|info| info.link_mbps);
            return match link {
                Some(mbps) => format!("Connected · {}", rate(mbps)),
                None => "Connected".to_owned(),
            };
        }
        ConnState::Idle => {}
    }
    match row.kind {
        RowKind::Wired => {
            if device.is_some_and(|device| device.carrier == Some(false)) {
                "Cable unplugged".to_owned()
            } else {
                "Not connected".to_owned()
            }
        }
        RowKind::Wifi => match &row.known {
            Some(known) => match known.last_used {
                Some(then) => format!("{SAVED_MARK} · Last used {}", last_used(now, then as i64, offset_s)),
                None => format!("{SAVED_MARK} · Never used"),
            },
            None => security(row.security).to_owned(),
        },
    }
}

/// The detail lines' labels.
pub const DETAIL_IPV4: &str = "IPv4";
pub const DETAIL_IPV6: &str = "IPv6";
pub const DETAIL_GATEWAY: &str = "Gateway";
pub const DETAIL_DNS: &str = "DNS";
pub const DETAIL_SPEED: &str = "Speed";
pub const DETAIL_SIGNAL: &str = "Signal";
pub const DETAIL_SECURITY: &str = "Security";
pub const DETAIL_FREQUENCY: &str = "Frequency";
pub const DETAIL_BSSID: &str = "BSSID";
pub const DETAIL_MAC: &str = "MAC address";
pub const DETAIL_INTERFACE: &str = "Interface";

/// A frequency in words: `5 GHz, channel 36`.
pub fn frequency(mhz: u32, channel: Option<u32>) -> String {
    let band = match mhz {
        0..=2999 => "2.4 GHz",
        3000..=5899 => "5 GHz",
        _ => "6 GHz",
    };
    match channel {
        Some(channel) => format!("{band}, channel {channel}"),
        None => band.to_owned(),
    }
}

/// The glyph kind of a device in the tooltip.
pub fn tooltip_line(row: &NetRow, device: Option<&NetDevice>) -> String {
    match row.kind {
        RowKind::Wired => {
            let iface = device.map_or("", |device| device.iface.as_str());
            match row.active.as_ref().and_then(|info| info.link_mbps) {
                Some(mbps) => format!("Ethernet: {iface}, {}", rate(mbps)),
                None => format!("Ethernet: {iface}"),
            }
        }
        RowKind::Wifi => format!("Wi-Fi: {}, {}%", row.name, row.signal),
    }
}

// ---- the placeholder states -------------------------------------------------------------------

/// What a placeholder card says: the headline, the paragraph and the button it offers, if any.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Message {
    pub headline: String,
    pub line: String,
    /// The card offers [`ENABLE_COMMAND`] as a button.
    pub copy: bool,
}

fn message(headline: &str, line: &str, copy: bool) -> Message {
    Message {
        headline: headline.to_owned(),
        line: line.to_owned(),
        copy,
    }
}

/// The message for a service that is not ready, `None` for one that is (05 §2.8.2's table).
/// `state` is what the helper last reported for the Network service, `None` before it reported.
pub fn unavailable(state: Option<&ServiceState>) -> Option<Message> {
    Some(match state {
        None | Some(ServiceState::Starting) => message(
            "Looking for the network service",
            "The panel helper has not reported yet.",
            false,
        ),
        Some(ServiceState::Ready) => return None,
        Some(ServiceState::Disabled) => message(
            "The network panel is switched off",
            "Set enable = true in [panel.network] to use it.",
            false,
        ),
        Some(ServiceState::Taken { .. }) => message(
            "Network is handled by another program",
            "Another program owns what the panel needs.",
            false,
        ),
        Some(ServiceState::Unavailable { reason, detail }) => match reason {
            Unavailable::NotInstalled => message(
                "NetworkManager is not installed",
                &format!("Install NetworkManager and enable it: {ENABLE_COMMAND}"),
                true,
            ),
            Unavailable::NotRunning => message(
                "NetworkManager is not running",
                &format!("Start it with {ENABLE_COMMAND}."),
                true,
            ),
            Unavailable::NoSystemBus => message("No system D-Bus", "The panel cannot reach the system bus.", false),
            _ => message(
                "Network is unavailable",
                if detail.is_empty() {
                    "The network service did not start."
                } else {
                    detail
                },
                false,
            ),
        },
    })
}

/// The card of a service that is ready but has not replicated its objects yet.
pub fn nothing_yet() -> Message {
    message("Looking for networks", "", false)
}

/// The states of the list area (05 §2.8.2's table) that are not a service state.
pub fn wifi_off(hardware: bool) -> Message {
    if hardware {
        message("Wi-Fi is off", WIFI_HARDWARE_OFF, false)
    } else {
        message("Wi-Fi is off", "Turn Wi-Fi on to see the networks around you.", false)
    }
}

pub fn airplane_on() -> Message {
    message("Airplane mode is on", "Turn it off to use Wi-Fi and Bluetooth.", false)
}

pub fn scanning() -> Message {
    message("Looking for Wi-Fi networks…", "", false)
}

pub fn nothing_found() -> Message {
    message("No networks found", "Move closer to a router, or look again.", false)
}

pub fn no_devices() -> Message {
    message(
        "No network devices",
        "NetworkManager manages no Wi-Fi or Ethernet device.",
        false,
    )
}

// ---- the password card and the hidden-network form ------------------------------------------------

pub const PASSWORD_LABEL: &str = "Password";
pub const PASSWORD_ASK: &str = "Type the password, then press Enter";
pub const PASSWORD_PLACEHOLDER: &str = "Password";
pub const WRONG_PASSWORD_RETRY: &str = "Wrong password, try again";
pub const HINT_WPA: &str = "Use 8 to 63 characters, or 64 hex digits";
pub const HINT_WEP: &str = "Use 5 or 13 characters, or 10 or 26 hex digits";
pub const HIDDEN_BUTTON: &str = "Connect to hidden network";
pub const HIDDEN_TITLE: &str = "Hidden network";
pub const HIDDEN_NAME: &str = "Network name";
pub const HIDDEN_NAME_PLACEHOLDER: &str = "SSID";
pub const HIDDEN_SECURITY: &str = "Security";
pub const SECURITY_OPEN: &str = "Open";
pub const SECURITY_WPA: &str = "WPA/WPA2";
pub const SECURITY_SAE: &str = "WPA3";

/// The card's title.
pub fn password_for(name: &str) -> String {
    format!("Password for {name}")
}

pub const NO_SAVED: &str = "No saved Wi-Fi networks";

#[cfg(test)]
mod tests {
    use skarn_panel_proto::panel::{ActiveInfo, DeviceKind, KnownProfile, NetDeviceId, NetRowId};

    use super::*;

    fn row() -> NetRow {
        NetRow {
            id: NetRowId(1),
            device: NetDeviceId(1),
            kind: RowKind::Wifi,
            name: "HomeNet".into(),
            ssid: b"HomeNet".to_vec(),
            signal: 86,
            security: WifiSecurity::Wpa2Psk,
            in_range: true,
            hidden: false,
            known: None,
            conn: ConnState::Idle,
            failure: None,
            active: None,
        }
    }

    fn device(state: DeviceState, carrier: Option<bool>) -> NetDevice {
        NetDevice {
            id: NetDeviceId(1),
            kind: DeviceKind::Wifi,
            iface: "wlan0".into(),
            state,
            reason: 0,
            carrier,
            speed_mbps: None,
            hw_address: String::new(),
        }
    }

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
        assert_eq!(installed.headline, "NetworkManager is not installed");
        assert!(installed.copy && installed.line.contains(ENABLE_COMMAND));
        let running = reason(Unavailable::NotRunning);
        assert_eq!(running.headline, "NetworkManager is not running");
        assert!(running.copy);
        assert!(!reason(Unavailable::NoSystemBus).copy);
        let failed = reason(Unavailable::Failed);
        assert_eq!(failed.line, "boom", "the helper's own words when it has some");
        assert!(unavailable(None).unwrap().headline.contains("Looking"));
        assert!(
            unavailable(Some(&ServiceState::Disabled))
                .unwrap()
                .line
                .contains("[panel.network]")
        );
        assert_eq!(wifi_off(true).line, WIFI_HARDWARE_OFF);
        assert_eq!(airplane_on().headline, "Airplane mode is on");
    }

    #[test]
    fn rates_are_in_the_right_unit() {
        assert_eq!(rate(54), "54 Mbit/s");
        assert_eq!(rate(866), "866 Mbit/s");
        assert_eq!(rate(1000), "1 Gbit/s");
        assert_eq!(rate(2500), "2.5 Gbit/s");
    }

    #[test]
    fn securities_have_names_and_locks() {
        assert_eq!(security(WifiSecurity::None), "Open");
        assert_eq!(security(WifiSecurity::Sae), "WPA3");
        assert_eq!(security(WifiSecurity::Wep), "WEP (insecure)");
        assert_eq!(security(WifiSecurity::Wpa3Eap), "Enterprise");
        assert!(!locked(WifiSecurity::None) && !locked(WifiSecurity::Owe));
        assert!(locked(WifiSecurity::Wpa2Psk) && locked(WifiSecurity::WpaEap) && locked(WifiSecurity::Wep));
    }

    #[test]
    fn last_used_reads_like_a_person() {
        let now = 1_790_000_000;
        assert_eq!(last_used(now, now - 10, 0), "just now");
        assert_eq!(last_used(now, now - 60, 0), "1 minute ago");
        assert_eq!(last_used(now, now - 5 * 60, 0), "5 minutes ago");
        assert_eq!(last_used(now, now - 3600, 0), "1 hour ago");
        assert_eq!(last_used(now, now - 7 * 3600, 0), "7 hours ago");
        // 2026-09-21 20:53:20 UTC: a day and a half back is yesterday, five days back a date.
        assert_eq!(last_used(now, now - 26 * 3600, 0), "yesterday");
        assert_eq!(last_used(now, now - 5 * 86_400, 0), "16 Sep 2026");
        // A clock in the future (a wrong clock) is "just now", never negative.
        assert_eq!(last_used(now, now + 500, 0), "just now");
        // The local day decides yesterday: 23:30 UTC and 00:30 UTC are one day apart in UTC, but the
        // same day for a clock five hours behind.
        let midnight = 1_790_035_200; // 2026-09-22 00:00:00 UTC
        assert_eq!(last_used(midnight + 1800, midnight - 1800, 0), "1 hour ago");
        let (then, now) = (midnight - 1800, midnight + 86_400 + 1800);
        assert_eq!(last_used(now, then, 0), "21 Sep 2026", "two UTC days apart");
        assert_eq!(last_used(now, then, -5 * 3600), "yesterday", "one local day apart");
    }

    #[test]
    fn dates_are_right_around_leap_days_and_year_ends() {
        assert_eq!(date(0), "1 Jan 1970");
        assert_eq!(date(19_782), "29 Feb 2024");
        assert_eq!(date(19_783), "1 Mar 2024");
        assert_eq!(date(20_453), "31 Dec 2025");
    }

    #[test]
    fn subtitles_follow_the_state() {
        let now = 1_790_000_000;
        let wifi = device(DeviceState::Disconnected, None);
        let sub = |row: &NetRow, device: &NetDevice| subtitle(row, Some(device), now, 0);
        // Unknown: the security. Known: saved, with its last use.
        assert_eq!(sub(&row(), &wifi), "WPA2");
        let known = |last_used| NetRow {
            known: Some(KnownProfile {
                uuid: "u".into(),
                id: "HomeNet".into(),
                autoconnect: true,
                last_used,
                secrets_stored: true,
            }),
            ..row()
        };
        assert_eq!(
            sub(&known(Some(now as u64 - 3 * 3600)), &wifi),
            "Saved · Last used 3 hours ago"
        );
        assert_eq!(sub(&known(None), &wifi), "Saved · Never used");
        // Connecting: the device's state in words.
        let connecting = |state| {
            let row = NetRow {
                conn: ConnState::Activating,
                ..row()
            };
            subtitle(&row, Some(&device(state, None)), now, 0)
        };
        assert_eq!(connecting(DeviceState::Configuring), "Connecting");
        assert_eq!(connecting(DeviceState::NeedAuth), "Authenticating");
        assert_eq!(connecting(DeviceState::IpConfig), "Getting an address");
        // Connected: the link.
        let connected = NetRow {
            conn: ConnState::Activated,
            active: Some(ActiveInfo {
                link_mbps: Some(866),
                ..ActiveInfo::default()
            }),
            ..row()
        };
        assert_eq!(sub(&connected, &wifi), "Connected · 866 Mbit/s");
        // A failure wins over everything on an idle row.
        let failed = NetRow {
            failure: Some(NetFailure::WrongPassword),
            ..known(Some(1))
        };
        assert_eq!(sub(&failed, &wifi), "Wrong password");
        // Ethernet.
        let wired = NetRow {
            kind: RowKind::Wired,
            ..row()
        };
        assert_eq!(
            sub(&wired, &device(DeviceState::Unavailable, Some(false))),
            "Cable unplugged"
        );
        assert_eq!(
            sub(&wired, &device(DeviceState::Disconnected, Some(true))),
            "Not connected"
        );
    }

    #[test]
    fn frequencies_and_tooltip_lines() {
        assert_eq!(frequency(2412, Some(1)), "2.4 GHz, channel 1");
        assert_eq!(frequency(5180, Some(36)), "5 GHz, channel 36");
        assert_eq!(frequency(5955, None), "6 GHz");
        assert_eq!(tooltip_line(&row(), None), "Wi-Fi: HomeNet, 86%");
        let wired = NetRow {
            kind: RowKind::Wired,
            active: Some(ActiveInfo {
                link_mbps: Some(1000),
                ..ActiveInfo::default()
            }),
            ..row()
        };
        assert_eq!(
            tooltip_line(
                &wired,
                Some(&NetDevice {
                    iface: "eno1".into(),
                    ..device(DeviceState::Activated, Some(true))
                })
            ),
            "Ethernet: eno1, 1 Gbit/s"
        );
    }

    #[test]
    fn the_agent_line_says_who_asks_for_passwords() {
        assert_eq!(agent_line(AgentState::Registered), None);
        assert!(
            agent_line(AgentState::NotRegistered(AgentWhy::Refused))
                .unwrap()
                .contains("another program")
        );
        assert!(
            agent_line(AgentState::NotRegistered(AgentWhy::Disabled))
                .unwrap()
                .contains("off")
        );
    }
}
