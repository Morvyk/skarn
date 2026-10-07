//! The details of an expanded row (05 §2.8.2, KDE's N13): IPv4 and gateway and DNS, the link rate,
//! the signal, the security, the band and channel, the access point and the interface's hardware
//! address. Right click copies a value. The lines are plain data: what the helper knows of the
//! row, in words; the popup draws them.

use skarn_panel_proto::panel::{ConnState, NetDevice, NetRow, RowKind};

use super::strings;

/// One line: a label and the value it copies.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Detail {
    pub label: &'static str,
    pub value: String,
}

fn line(label: &'static str, value: impl Into<String>) -> Detail {
    Detail {
        label,
        value: value.into(),
    }
}

/// The lines of `row`, in the order they are drawn. A connected row has all it knows; a row that
/// is not connected shows what is true of it now (the signal, the security, the interface).
pub fn lines(row: &NetRow, device: Option<&NetDevice>) -> Vec<Detail> {
    let mut lines = Vec::new();
    match (&row.active, row.conn) {
        (Some(info), ConnState::Activated) => {
            if let Some(address) = info.ipv4.first() {
                lines.push(line(strings::DETAIL_IPV4, address));
            }
            if let Some(gateway) = &info.gateway4 {
                lines.push(line(strings::DETAIL_GATEWAY, gateway));
            }
            if !info.dns.is_empty() {
                lines.push(line(strings::DETAIL_DNS, info.dns.join(", ")));
            }
            if let Some(address) = info.ipv6.first() {
                lines.push(line(strings::DETAIL_IPV6, address));
            }
            if let Some(mbps) = info.link_mbps {
                lines.push(line(strings::DETAIL_SPEED, strings::rate(mbps)));
            }
            if row.kind == RowKind::Wifi {
                lines.push(line(strings::DETAIL_SIGNAL, format!("{}%", row.signal)));
                lines.push(line(strings::DETAIL_SECURITY, strings::security(row.security)));
                if let Some(mhz) = info.frequency_mhz {
                    lines.push(line(strings::DETAIL_FREQUENCY, strings::frequency(mhz, info.channel)));
                }
                if let Some(bssid) = &info.bssid {
                    lines.push(line(strings::DETAIL_BSSID, bssid));
                }
            }
            if !info.hw_address.is_empty() {
                lines.push(line(strings::DETAIL_MAC, &info.hw_address));
            }
            if !info.iface.is_empty() {
                lines.push(line(strings::DETAIL_INTERFACE, &info.iface));
            }
        }
        _ => match row.kind {
            RowKind::Wifi => {
                if row.in_range {
                    lines.push(line(strings::DETAIL_SIGNAL, format!("{}%", row.signal)));
                }
                lines.push(line(strings::DETAIL_SECURITY, strings::security(row.security)));
                if let Some(device) = device {
                    lines.push(line(strings::DETAIL_INTERFACE, &device.iface));
                }
            }
            RowKind::Wired => {
                if let Some(device) = device {
                    if let Some(mbps) = device.speed_mbps {
                        lines.push(line(strings::DETAIL_SPEED, strings::rate(mbps)));
                    }
                    if !device.hw_address.is_empty() {
                        lines.push(line(strings::DETAIL_MAC, &device.hw_address));
                    }
                    lines.push(line(strings::DETAIL_INTERFACE, &device.iface));
                }
            }
        },
    }
    lines
}

#[cfg(test)]
mod tests {
    use skarn_panel_proto::panel::DeviceState;

    use super::*;
    use crate::panel::fixtures_net;

    fn labels(lines: &[Detail]) -> Vec<&'static str> {
        lines.iter().map(|detail| detail.label).collect()
    }

    #[test]
    fn a_connected_wifi_row_shows_everything_the_helper_knows() {
        let row = fixtures_net::connected_row();
        let device = &fixtures_net::devices()[0];
        let lines = lines(&row, Some(device));
        assert_eq!(
            labels(&lines),
            [
                "IPv4",
                "Gateway",
                "DNS",
                "Speed",
                "Signal",
                "Security",
                "Frequency",
                "BSSID",
                "MAC address",
                "Interface"
            ]
        );
        assert_eq!(lines[0].value, "192.168.1.23/24");
        assert_eq!(lines[3].value, "866 Mbit/s");
        assert_eq!(lines[4].value, "86%");
        assert_eq!(lines[6].value, "5 GHz, channel 36");
    }

    #[test]
    fn an_idle_row_shows_what_is_true_of_it() {
        let rows = fixtures_net::rows();
        let device = &fixtures_net::devices()[0];
        let neighbour = lines(&rows[2], Some(device));
        assert_eq!(labels(&neighbour), ["Signal", "Security", "Interface"]);
        assert_eq!(neighbour[1].value, "WPA2");
        let out_of_range = NetRow {
            in_range: false,
            signal: 0,
            ..rows[1].clone()
        };
        assert_eq!(labels(&lines(&out_of_range, Some(device))), ["Security", "Interface"]);

        let wired = NetRow {
            kind: RowKind::Wired,
            ..rows[2].clone()
        };
        let eno = NetDevice {
            state: DeviceState::Disconnected,
            speed_mbps: Some(1000),
            ..fixtures_net::devices()[1].clone()
        };
        let lines = lines(&wired, Some(&eno));
        assert_eq!(labels(&lines), ["Speed", "MAC address", "Interface"]);
        assert_eq!(lines[0].value, "1 Gbit/s");
    }
}
