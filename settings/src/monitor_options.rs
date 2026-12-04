//! Selected monitor controls and the bounded confirmation countdown.
use crate::{
    app::{App, Message},
    controls::COMPACT,
    output_editor,
    style::{self, Choice},
};
use iced::{
    widget::{
        button, column, container, pick_list, row, slider, space, text, text_input, toggler,
        tooltip,
    },
    Alignment, Element, Fill,
};
use skarn_settings::{document::key_path, schema::Kind};

/// The readable name of an output setting's value.
fn choice_label(key: &str, value: &str) -> String {
    match (key, value) {
        (_, "auto") => "Automatic".into(),
        (_, "on") => "On".into(),
        (_, "off") => "Off".into(),
        ("transform", "normal") => "Normal".into(),
        ("transform", "flipped") => "Flipped".into(),
        ("transform", turn) => match turn.strip_prefix("flipped-") {
            Some(degrees) => format!("Flipped, {degrees}°"),
            None => format!("{turn}°"),
        },
        ("sdr_transfer", "gamma22") => "Gamma 2.2".into(),
        ("sdr_transfer", "srgb") => "sRGB".into(),
        (_, other) => other.into(),
    }
}

/// The selected monitor's settings: the everyday ones in one group, the rest behind its
/// "Advanced" disclosure, then what concerns every monitor.
pub fn view(app: &App) -> Element<'_, Message> {
    let selected = app.monitors.selected.clone().unwrap_or_else(|| "*".into());
    let live = app
        .live
        .as_ref()
        .and_then(|s| s.outputs.outputs.iter().find(|o| o.name == selected));
    let current = live.and_then(|o| o.current.as_ref());
    let mut body = column![].spacing(22);
    if app.connection_notice != "Connected to Skarn" {
        let mut notice = row![style::subtle(&app.connection_notice).width(Fill)].spacing(8);
        if !app.options.offline && app.connection.is_none() {
            notice = notice.push(
                button("Connect")
                    .style(button::secondary)
                    .on_press(Message::Reconnect),
            );
        }
        body = body.push(notice);
    }

    // The header: what the monitor is.
    let title = if selected == "*" {
        "Defaults for all monitors".to_owned()
    } else {
        current
            .map(|c| format!("{} {}", c.make, c.model).trim().to_owned())
            .filter(|name| !name.is_empty())
            .unwrap_or_else(|| selected.clone())
    };
    let subtitle = if selected == "*" {
        "Every monitor inherits these, one setting at a time; its own values take precedence."
            .to_owned()
    } else {
        let mut parts = vec![selected.clone()];
        match current {
            Some(c) => {
                if let Some(mode) = c.mode {
                    parts.push(format!(
                        "{} × {} at {} Hz",
                        mode.width,
                        mode.height,
                        refresh_label(mode.refresh_mhz)
                    ));
                }
                if c.hdr.active {
                    parts.push("HDR".into());
                }
                if c.vrr.active {
                    parts.push("VRR".into());
                }
            }
            None => match live.and_then(|o| o.mirroring.as_ref()) {
                Some(source) => parts.push(format!("mirrors {source}")),
                None if live.is_some() => parts.push("disabled".into()),
                None => parts.push("not connected".into()),
            },
        }
        parts.join(" · ")
    };
    body = body.push(column![text(title).size(20), style::subtle(subtitle)].spacing(2));

    let mut common = Vec::new();
    for key in [
        "enabled",
        "mode",
        "scale",
        "transform",
        "mirror",
        "hdr",
        "vrr",
        "tearing",
        "brightness",
    ] {
        common.extend(setting(app, &selected, live, key));
    }
    for device in app
        .hardware_devices
        .iter()
        .filter(|d| selected == "*" || d.connector.as_ref().is_none_or(|c| c == &selected))
    {
        common.push(backlight(app, device));
    }
    body = body.push(style::group(common));

    let disclosure = format!("monitor:{selected}");
    let open = app.pages.advanced_open.contains(&disclosure);
    body = body.push(style::disclosure(
        "Advanced".into(),
        open,
        Message::PageEdit(crate::pages::Edit::ToggleAdvanced(disclosure)),
    ));
    if open {
        let mut advanced = Vec::new();
        for key in [
            "position",
            "sdr_white",
            "sdr_saturation",
            "sdr_transfer",
            "icc_profile",
            "auto_hdr_timeout",
            "max_luminance",
            "min_luminance",
            "max_fall",
        ] {
            advanced.extend(setting(app, &selected, live, key));
        }
        if let Some(part) = style::section(Some("Colour and HDR tuning"), advanced) {
            body = body.push(part);
        }
        let mut all = vec![style::setting(
            text("Defaults for all monitors").into(),
            Some(style::subtle("Settings every monitor inherits unless it sets its own.").into()),
            button(if selected == "*" {
                "Editing"
            } else {
                "Edit defaults"
            })
            .style(button::secondary)
            .on_press_maybe((selected != "*").then(|| Message::OutputSelect("*".into())))
            .into(),
            None,
        )];
        all.push(style::setting(
            text("Monitor that is not connected").into(),
            Some(
                style::subtle("Prepare settings for a connector by name, such as HDMI-A-2.").into(),
            ),
            row![
                text_input("Connector", &app.output_name)
                    .on_input(Message::OutputName)
                    .width(150),
                button("Add")
                    .style(button::secondary)
                    .on_press(Message::OutputAdd)
            ]
            .spacing(8)
            .into(),
            None,
        ));
        let mut hardware = column![row![style::subtle(if app.hardware_notice.is_empty() {
            "Monitor and laptop backlights are found automatically."
        } else {
            app.hardware_notice.as_str()
        })
        .width(Fill),]]
        .spacing(4);
        for device in &app.hardware_devices {
            if let Some(error) = &device.error {
                hardware = hardware.push(style::subtle(format!("{}: {error}", device.label)));
            }
        }
        all.push(style::setting(
            text("Hardware brightness").into(),
            Some(hardware.into()),
            button("Look again")
                .style(button::secondary)
                .on_press(Message::HardwareRefresh)
                .into(),
            None,
        ));
        if let Some(part) = style::section(Some("All monitors"), all) {
            body = body.push(part);
        }
    }
    body.into()
}

/// A refresh rate in Hz, without a fraction when it has none.
/// Where the SDR white slider starts, cd/m² (the SDR standard's own white).
const SDR_WHITE_MIN: f64 = 80.0;
/// Where it ends when the monitor's peak luminance is not known, cd/m².
const SDR_WHITE_MAX_UNKNOWN: f64 = 500.0;

/// Where the SDR white slider ends, cd/m²: at the monitor's peak luminance, which is the
/// `max_luminance` set for it (what Skarn tells the display its peak is) and otherwise what its
/// EDID reports. [`SDR_WHITE_MAX_UNKNOWN`] when neither says anything usable (no such monitor
/// connected, an EDID without luminance, a peak at or below the slider's start).
pub fn sdr_white_max(configured: Option<f64>, edid: Option<f64>) -> f64 {
    let usable = |peak: &f64| peak.is_finite() && *peak > SDR_WHITE_MIN;
    configured
        .filter(usable)
        .or(edid.filter(usable))
        .map_or(SDR_WHITE_MAX_UNKNOWN, f64::round)
}

/// The `max_luminance` in effect for `selected` in the document as it is being edited: its own
/// or the one it inherits from the defaults for all monitors.
fn configured_peak(app: &App, selected: &str) -> Option<f64> {
    let (index, _) = output_editor::fields().find(|(_, f)| f.path[2] == "max_luminance")?;
    let field = output_editor::field(&app.model.document, index, selected);
    app.model.field_text(&field).trim().parse().ok()
}

/// The peak luminance the monitor reports. For the defaults of all monitors: the highest of
/// the connected ones, so that the default can be set for the brightest of them.
fn edid_peak(app: &App, selected: &str, live: Option<&skarn_ipc::request::OutputSettings>) -> Option<f64> {
    if selected != "*" {
        return live.and_then(|output| output.edid_max_luminance).map(f64::from);
    }
    let outputs = &app.live.as_ref()?.outputs.outputs;
    outputs
        .iter()
        .filter_map(|output| output.edid_max_luminance)
        .map(f64::from)
        .reduce(f64::max)
}

/// The words after "Up to N cd/m²" under the SDR white slider: where the limit comes from.
fn sdr_white_max_source(app: &App, selected: &str, live: Option<&skarn_ipc::request::OutputSettings>) -> &'static str {
    let usable = |peak: f64| peak.is_finite() && peak > SDR_WHITE_MIN;
    if configured_peak(app, selected).is_some_and(usable) {
        "the maximum luminance set below"
    } else if edid_peak(app, selected, live).is_some_and(usable) {
        if selected == "*" {
            "the peak of the brightest connected monitor"
        } else {
            "the monitor's peak"
        }
    } else {
        "the monitor's peak is not known"
    }
}

fn refresh_label(mhz: u32) -> String {
    if mhz.is_multiple_of(1000) {
        (mhz / 1000).to_string()
    } else {
        format!("{:.2}", f64::from(mhz) / 1000.0)
    }
}

/// The row of one backlight the hardware service found.
fn backlight<'a>(
    app: &'a App,
    device: &'a skarn_settings::hardware_protocol::Device,
) -> Element<'a, Message> {
    let Some(maximum) = device.maximum.filter(|m| *m > 0) else {
        return style::setting(
            text("Backlight").into(),
            Some(
                style::subtle(device.error.clone().unwrap_or_else(|| device.label.clone())).into(),
            ),
            space().into(),
            None,
        );
    };
    let actual = device.actual.or(device.current).unwrap_or(0);
    let value = app
        .hardware_drafts
        .get(&device.token)
        .copied()
        .unwrap_or(f64::from(actual) * 100.0 / f64::from(maximum));
    let token = device.token.clone();
    style::setting(
        text("Backlight").into(),
        Some(
            style::subtle(format!(
                "{} · changes the monitor itself, at once",
                device.label
            ))
            .into(),
        ),
        row![
            slider(0.0..=100.0, value.clamp(0.0, 100.0), move |value| {
                Message::HardwareSet(token.clone(), value)
            })
            .step(1.0)
            .width(COMPACT - 60.0),
            text(format!("{value:.0}%")).width(50)
        ]
        .spacing(10)
        .align_y(Alignment::Center)
        .into(),
        None,
    )
}

/// The row of the output setting `key` of `selected` (`None` when it has no field).
fn setting<'a>(
    app: &'a App,
    selected: &str,
    live: Option<&'a skarn_ipc::request::OutputSettings>,
    key: &str,
) -> Vec<Element<'a, Message>> {
    let Some((index, _)) = output_editor::fields().find(|(_, f)| f.path[2] == key) else {
        return Vec::new();
    };
    let field = output_editor::field(&app.model.document, index, selected);
    let value = app.model.field_text(&field);
    let local = app
        .model
        .document
        .value(&key_path(&["outputs", selected, key]))
        .is_some()
        || app.model.drafts.contains_key(&field.id());
    let reset =
        local.then(|| style::quiet("Reset", Message::OutputReset(selected.to_owned(), index)));
    let name = selected.to_owned();
    let edit = move |value| Message::OutputEdit(name.clone(), index, value);
    let mut note: Option<String> = None;
    let mut rows = Vec::new();
    let control: Element<'a, Message> = match key {
        "position" if selected != "*" => {
            let parts = position_parts(app, selected);
            let (x_name, y_name, commit) = (
                selected.to_owned(),
                selected.to_owned(),
                selected.to_owned(),
            );
            row![
                text("X"),
                text_input("X", &parts[0])
                    .on_input(move |v| Message::OutputPosition(x_name.clone(), 0, v))
                    .on_submit(Message::CommitPosition(commit.clone()))
                    .id("output-position-x")
                    .width(90),
                text("Y"),
                text_input("Y", &parts[1])
                    .on_input(move |v| Message::OutputPosition(y_name.clone(), 1, v))
                    .on_submit(Message::CommitPosition(commit))
                    .id("output-position-y")
                    .width(90)
            ]
            .spacing(8)
            .align_y(Alignment::Center)
            .into()
        }
        "position" => return Vec::new(),
        // Mirroring is one monitor's: there is no default for all of them.
        "mirror" if selected == "*" => return Vec::new(),
        "mirror" => {
            // Off (the key is removed), and the other monitors that are connected. One that is
            // named and is not among them stays in the list: it is what the file says.
            let others = app
                .live
                .iter()
                .flat_map(|s| s.outputs.outputs.iter())
                .filter(|o| o.name != selected);
            let mut choices = vec![Choice {
                value: String::new(),
                label: "Off".into(),
            }];
            choices.extend(others.map(|o| Choice {
                    value: o.name.clone(),
                    label: match o.current.as_ref() {
                        Some(c) if !format!("{}{}", c.make, c.model).trim().is_empty() => {
                            format!("{} ({} {})", o.name, c.make, c.model)
                        }
                        _ => o.name.clone(),
                    },
                }));
            if !value.is_empty() && !choices.iter().any(|c| c.value == value) {
                choices.push(Choice {
                    value: value.clone(),
                    label: format!("{value} (not connected)"),
                });
            }
            if !value.is_empty() {
                note = Some(match live.map(|o| o.mirroring.as_deref()) {
                    Some(Some(source)) if source == value => format!("Shows what {value} shows"),
                    Some(_) => format!("A screen of its own while {value} is off or mirrors"),
                    None => "Applies once this monitor is connected".into(),
                });
            }
            if choices.len() == 1 {
                // No other monitor is known (or Skarn is not running): by name.
                text_input("Off", &value)
                    .on_input(edit)
                    .id(format!("field-{}", field.id()))
                    .width(COMPACT)
                    .into()
            } else {
                let shown = choices.iter().find(|c| c.value == value).cloned();
                pick_list(choices, shown, move |choice: Choice| edit(choice.value))
                    .width(COMPACT)
                    .into()
            }
        }
        "mode" => {
            let modes = live.map(|o| o.modes.as_slice()).unwrap_or(&[]);
            if modes.is_empty() {
                text_input("Automatic", &value)
                    .on_input(edit)
                    .id(format!("field-{}", field.id()))
                    .width(COMPACT)
                    .into()
            } else {
                let mut resolutions = vec![
                    Choice {
                        value: "preferred".into(),
                        label: "Preferred".into(),
                    },
                    Choice {
                        value: "max".into(),
                        label: "Highest".into(),
                    },
                ];
                for mode in modes {
                    let resolution = format!("{}x{}", mode.width, mode.height);
                    if !resolutions.iter().any(|c| c.value == resolution) {
                        resolutions.push(Choice {
                            label: format!("{} × {}", mode.width, mode.height),
                            value: resolution,
                        });
                    }
                }
                let resolution = value
                    .split('@')
                    .next()
                    .filter(|s| !s.is_empty())
                    .unwrap_or("preferred")
                    .to_owned();
                let shown = resolutions.iter().find(|c| c.value == resolution).cloned();
                let rate_value = value.split_once('@').map(|(_, hz)| hz.to_owned());
                rows.push(style::setting(
                    text("Resolution").into(),
                    None,
                    pick_list(resolutions, shown, move |choice: Choice| edit(choice.value))
                        .width(COMPACT)
                        .into(),
                    reset,
                ));
                // The refresh rates of the chosen resolution, or of the current mode when the
                // resolution is left to the monitor (preferred, highest).
                let size = resolution
                    .split_once('x')
                    .and_then(|(w, h)| Some((w.parse::<i32>().ok()?, h.parse::<i32>().ok()?)))
                    .or_else(|| {
                        live.and_then(|o| o.current.as_ref())
                            .and_then(|c| c.mode)
                            .map(|m| (m.width, m.height))
                    });
                if let Some((w, h)) = size {
                    let mut rates: Vec<Choice> = modes
                        .iter()
                        .filter(|m| m.width == w && m.height == h)
                        .map(|m| Choice {
                            value: format!("{:.3}", f64::from(m.refresh_mhz) / 1000.0),
                            label: format!("{} Hz", refresh_label(m.refresh_mhz)),
                        })
                        .collect();
                    rates.dedup();
                    let shown =
                        rate_value.and_then(|hz| rates.iter().find(|c| c.value == hz).cloned());
                    let name = selected.to_owned();
                    let resolution = format!("{w}x{h}");
                    rows.push(style::setting(
                        text("Refresh rate").into(),
                        None,
                        pick_list(rates, shown, move |choice: Choice| {
                            Message::OutputEdit(
                                name.clone(),
                                index,
                                format!("{resolution}@{}", choice.value),
                            )
                        })
                        .placeholder("Highest for the resolution")
                        .width(COMPACT)
                        .into(),
                        None,
                    ));
                }
                return rows;
            }
        }
        "scale" => {
            let mut presets: Vec<Choice> = [1.0, 1.25, 1.5, 1.75, 2.0, 2.5, 3.0]
                .into_iter()
                .map(|scale: f64| Choice {
                    value: scale.to_string(),
                    label: format!("{:.0}%", scale * 100.0),
                })
                .collect();
            let current = value.parse::<f64>().ok();
            if let Some(scale) = current.filter(|s| {
                !presets
                    .iter()
                    .any(|c| c.value.parse::<f64>().ok() == Some(*s))
            }) {
                presets.push(Choice {
                    value: scale.to_string(),
                    label: format!("{:.1}%", scale * 100.0),
                });
            }
            let shown = current.and_then(|s| {
                presets
                    .iter()
                    .find(|c| c.value.parse::<f64>().ok() == Some(s))
                    .cloned()
            });
            if let Some(mode) =
                current.zip(live.and_then(|o| o.current.as_ref()).and_then(|o| o.mode))
            {
                let transform = app
                    .monitors
                    .selected()
                    .map(|m| m.transform.as_str())
                    .unwrap_or("normal");
                if let Some((size, fractional)) = skarn_settings::geometry::logical_size(
                    [mode.1.width, mode.1.height],
                    mode.0,
                    transform,
                ) {
                    note = Some(format!(
                        "Looks like {} × {}{}",
                        size[0],
                        size[1],
                        if fractional { ", rounded" } else { "" }
                    ));
                }
            }
            let custom = selected.to_owned();
            row![
                text_input("Custom", &value)
                    .on_input(move |v| Message::OutputEdit(custom.clone(), index, v))
                    .id(format!("field-{}", field.id()))
                    .width(80),
                pick_list(presets, shown, move |choice: Choice| edit(choice.value))
                    .placeholder("Automatic")
                    .width(COMPACT - 90.0)
            ]
            .spacing(10)
            .into()
        }
        "icc_profile" => {
            if live.is_some_and(|entry| entry.current.as_ref().is_some_and(|c| c.hdr.active)) {
                note = Some("Not used while the monitor is in HDR mode".into());
            }
            let target = crate::controls::Target {
                index,
                path: field.path.clone(),
            };
            row![
                text_input("None", &value)
                    .on_input(edit)
                    .id(format!("field-{}", field.id()))
                    .width(COMPACT - 100.0),
                button("Browse…")
                    .style(button::secondary)
                    .on_press(Message::Control(crate::controls::Edit::Browse(target)))
            ]
            .spacing(10)
            .align_y(Alignment::Center)
            .into()
        }
        "brightness" | "sdr_white" | "sdr_saturation" => {
            let (min, max, default) = match key {
                "brightness" => (0.05, 1.0, 1.0),
                "sdr_saturation" => (0.0, 2.0, 1.0),
                // Up to what the monitor can show: SDR white above its peak is nothing it has.
                _ => {
                    let max = sdr_white_max(configured_peak(app, selected), edid_peak(app, selected, live));
                    note = Some(format!("Up to {max:.0} cd/m², {}", sdr_white_max_source(app, selected, live)));
                    (SDR_WHITE_MIN, max, 203.0)
                }
            };
            let percent = key != "sdr_white";
            let number = value.parse::<f64>().unwrap_or(default).clamp(min, max);
            let name = selected.to_owned();
            row![
                slider(min..=max, number, move |value| {
                    Message::OutputEdit(name.clone(), index, format!("{value:.3}"))
                })
                .step(if percent { 0.01 } else { 1.0 })
                .width(COMPACT - 60.0),
                text(if percent {
                    format!("{:.0}%", number * 100.0)
                } else {
                    format!("{number:.0}")
                })
                .width(50)
            ]
            .spacing(10)
            .align_y(Alignment::Center)
            .into()
        }
        _ => match field.kind {
            Kind::Bool => {
                let on = value == "true";
                let last = key == "enabled"
                    && on
                    && live.is_some()
                    && app.live.as_ref().is_some_and(|s| {
                        s.outputs
                            .outputs
                            .iter()
                            .filter(|o| {
                                o.current
                                    .as_ref()
                                    .is_some_and(|c| c.power == skarn_ipc::model::Power::On)
                            })
                            .count()
                            <= 1
                    });
                if last {
                    note = Some("The last lit monitor stays on".into());
                }
                if key == "tearing" && live.is_some_and(|o| o.tearing_capable == Some(false)) {
                    note = Some("The graphics driver cannot do this here".into());
                }
                toggler(on)
                    .size(20)
                    .on_toggle_maybe((!last).then_some(move |on: bool| edit(on.to_string())))
                    .into()
            }
            Kind::Enum => {
                let unsupported = match key {
                    "vrr" => live.is_some_and(|o| o.vrr_capable == Some(false)),
                    "hdr" => live.is_some_and(|o| o.hdr_capable == Some(false)),
                    _ => false,
                };
                if unsupported {
                    note = Some("This monitor does not support it".into());
                }
                let choices: Vec<Choice> = field
                    .choices
                    .iter()
                    .map(|v| Choice {
                        value: v.clone(),
                        label: choice_label(key, v),
                    })
                    .collect();
                let shown = choices.iter().find(|c| c.value == value).cloned();
                if unsupported {
                    style::subtle("Unavailable").into()
                } else {
                    pick_list(choices, shown, move |choice: Choice| edit(choice.value))
                        .placeholder(match field.default.as_deref() {
                            Some(default) => choice_label(key, default.trim_matches('"')),
                            None if key == "transform" => "Normal".into(),
                            None => "Automatic".into(),
                        })
                        .width(COMPACT)
                        .into()
                }
            }
            _ => {
                if let Some(edid) = live.and_then(|entry| match key {
                    "max_luminance" => entry.edid_max_luminance,
                    "min_luminance" => entry.edid_min_luminance,
                    "max_fall" => entry.edid_max_fall,
                    _ => None,
                }) {
                    note = Some(format!("The monitor reports {edid} cd/m²"));
                }
                text_input("Automatic", &value)
                    .on_input(edit)
                    .id(format!("field-{}", field.id()))
                    .width(COMPACT)
                    .into()
            }
        },
    };
    let description = note.map(|note| style::subtle(note).into());
    let title = tooltip(
        text(field.label.clone()),
        container(text(field.help.clone()).size(13))
            .max_width(460)
            .padding(8)
            .style(container::rounded_box),
        tooltip::Position::Top,
    );
    rows.push(style::setting(title.into(), description, control, reset));
    rows
}

pub fn position_parts(app: &App, name: &str) -> [String; 2] {
    let index = output_editor::fields()
        .find(|(_, f)| f.path[2] == "position")
        .unwrap()
        .0;
    let field = output_editor::field(&app.model.document, index, name);
    let value = app.model.field_text(&field);
    if let Some((x, y)) = value
        .trim()
        .trim_start_matches('[')
        .trim_end_matches(']')
        .split_once(',')
    {
        return [x.trim().into(), y.trim().into()];
    }
    let rect = app
        .monitors
        .monitors
        .iter()
        .find(|m| m.name == name)
        .and_then(|m| m.rect);
    [
        rect.map(|r| r.x).unwrap_or(0).to_string(),
        rect.map(|r| r.y).unwrap_or(0).to_string(),
    ]
}

/// Exists only while a lease is active. The deadline belongs to the server; this merely redraws
/// the countdown and queries status. Condvar cancellation wakes and joins the sleeper on Drop.
pub fn ticks() -> impl iced::futures::Stream<Item = Message> {
    iced::stream::channel(
        1,
        move |mut output: iced::futures::channel::mpsc::Sender<Message>| async move {
            use iced::futures::{channel::mpsc, SinkExt, StreamExt};
            use std::sync::{Arc, Condvar, Mutex};
            struct Guard(
                Arc<(Mutex<bool>, Condvar)>,
                Option<std::thread::JoinHandle<()>>,
            );
            impl Drop for Guard {
                fn drop(&mut self) {
                    *self.0 .0.lock().unwrap() = true;
                    self.0 .1.notify_one();
                    if let Some(t) = self.1.take() {
                        let _ = t.join();
                    }
                }
            }
            let stop = Arc::new((Mutex::new(false), Condvar::new()));
            let wake = stop.clone();
            let (mut tx, mut rx) = mpsc::channel(1);
            let thread = std::thread::spawn(move || {
                let mut stopped = wake.0.lock().unwrap();
                while !*stopped {
                    stopped = wake
                        .1
                        .wait_timeout(stopped, std::time::Duration::from_secs(1))
                        .unwrap()
                        .0;
                    if !*stopped {
                        let _ = tx.try_send(());
                    }
                }
            });
            let _guard = Guard(stop, Some(thread));
            while rx.next().await.is_some() {
                if output.send(Message::PreviewTick).await.is_err() {
                    break;
                }
            }
        },
    )
}

#[cfg(test)]
mod range_tests {
    use super::{sdr_white_max, SDR_WHITE_MAX_UNKNOWN};

    #[test]
    fn the_sdr_white_slider_ends_at_the_monitor_s_peak() {
        // What the monitor reports, rounded to the slider's step.
        assert_eq!(sdr_white_max(None, Some(1015.4)), 1015.0);
        assert_eq!(sdr_white_max(None, Some(400.0)), 400.0);
        // A maximum luminance set in the config is the peak Skarn tells the display: it wins,
        // above or below what the EDID says.
        assert_eq!(sdr_white_max(Some(800.0), Some(1015.0)), 800.0);
        assert_eq!(sdr_white_max(Some(1500.0), Some(1015.0)), 1500.0);
        assert_eq!(sdr_white_max(Some(600.0), None), 600.0);
        // Nothing known or nothing usable: the old fixed end.
        assert_eq!(sdr_white_max(None, None), SDR_WHITE_MAX_UNKNOWN);
        assert_eq!(sdr_white_max(Some(f64::NAN), None), SDR_WHITE_MAX_UNKNOWN);
        assert_eq!(sdr_white_max(Some(0.0), Some(80.0)), SDR_WHITE_MAX_UNKNOWN);
        // A nonsensical setting falls through to the monitor's own.
        assert_eq!(sdr_white_max(Some(-5.0), Some(1015.0)), 1015.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Options;
    use iced_test::simulator::Simulator;
    use skarn_ipc::{
        model::{Mode, Output, Rect},
        request::{OutputSettings, OutputSettingsReply},
    };

    #[test]
    fn editing_scale_updates_logical_canvas_and_reset_removes_just_the_override() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(
            &path,
            "# monitor note\n[outputs.\"DP.1\"]\nbrightness = 0.8 # dim\n",
        )
        .unwrap();
        let mut app = App::open(Options {
            config: path.clone(),
            socket: None,
            offline: true,
            validator: "never-run".into(),
        })
        .unwrap();
        let mode = Mode {
            width: 3840,
            height: 2160,
            refresh_mhz: 59940,
            preferred: true,
        };
        let _ = app.update(Message::LiveSnapshot(Ok(crate::live::Snapshot {
            binds: vec![],
            pointing_devices: vec![],
            config: skarn_ipc::model::ConfigInfo {
                path: path.to_string_lossy().into_owned(),
                ..Default::default()
            },
            outputs: OutputSettingsReply {
                outputs: vec![OutputSettings {
                    name: "DP.1".into(),
                    current: Some(Output {
                        name: "DP.1".into(),
                        scale: 1.0,
                        logical: Rect {
                            x: 0,
                            y: 0,
                            width: 3840,
                            height: 2160,
                        },
                        mode: Some(mode),
                        modes: vec![mode],
                        ..Default::default()
                    }),
                    modes: vec![mode],
                    ..Default::default()
                }],
                ..Default::default()
            },
            pointer_output: None,
        })));
        let messages = {
            let mut ui =
                Simulator::with_size(iced::Settings::default(), (950.0, 5000.0), view(&app));
            ui.click(iced::widget::Id::from("field-outputs.DP.1.scale"))
                .unwrap();
            ui.typewrite("1.5");
            ui.into_messages().collect::<Vec<_>>()
        };
        for message in messages {
            let _ = app.update(message);
        }
        assert_eq!(app.monitors.selected().unwrap().rect.unwrap().width, 2560);
        assert_eq!(app.monitors.selected().unwrap().rect.unwrap().height, 1440);
        let index = output_editor::fields()
            .find(|(_, f)| f.path[2] == "scale")
            .unwrap()
            .0;
        let field = output_editor::field(&app.model.document, index, "DP.1");
        app.model.commit_field(&field, false).unwrap();
        assert!(app.model.document.text().contains("scale = 1.5"));
        let _ = app.update(Message::OutputReset("DP.1".into(), index));
        assert!(app
            .model
            .document
            .value(&key_path(&["outputs", "DP.1", "scale"]))
            .is_none());
        assert!(app.model.document.text().contains("brightness = 0.8 # dim"));
        assert!(app.model.document.text().starts_with("# monitor note"));
    }
}
