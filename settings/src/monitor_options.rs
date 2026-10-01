//! Selected monitor controls and the bounded confirmation countdown.
use crate::{
    app::{App, Message},
    output_editor,
};
use iced::{
    widget::{button, checkbox, column, pick_list, row, slider, text, text_input},
    Element, Fill,
};
use skarn_settings::{document::key_path, schema::Kind};

pub fn view(app: &App) -> Element<'_, Message> {
    let mut names: Vec<_> = app
        .monitors
        .monitors
        .iter()
        .map(|m| m.name.clone())
        .collect();
    names.insert(0, "*".into());
    let selected = app.monitors.selected.clone().unwrap_or_else(|| "*".into());
    let mut body = column![
        text(&app.connection_notice).size(13),
        row![
            text("Monitor").width(90),
            pick_list(names, Some(selected.clone()), Message::OutputSelect),
            button("Defaults for all monitors").on_press(Message::OutputSelect("*".into()))
        ]
        .spacing(8),
        row![
            text_input("Disconnected connector name", &app.output_name)
                .on_input(Message::OutputName)
                .width(250),
            button("Add monitor").on_press(Message::OutputAdd)
        ]
        .spacing(8),
    ]
    .spacing(12);
    if !app.options.offline && app.connection.is_none() {
        body = body.push(button("Connect to Skarn").on_press(Message::Reconnect));
    }
    if selected == "*" {
        body = body.push(text("Defaults inherited by every connector, one setting at a time. A connector's explicit values take precedence.").size(13));
    }
    let live = app
        .live
        .as_ref()
        .and_then(|s| s.outputs.outputs.iter().find(|o| o.name == selected));
    if let Some(current) = live.and_then(|o| o.current.as_ref()) {
        body = body.push(
            text(format!(
                "{} {} · {} × {} logical pixels · HDR {} · VRR {}",
                current.make,
                current.model,
                current.logical.width,
                current.logical.height,
                if current.hdr.active {
                    "active"
                } else {
                    "inactive"
                },
                if current.vrr.active {
                    "active"
                } else {
                    "inactive"
                }
            ))
            .size(13),
        );
    }
    let sections: [(&str, &[&str]); 3] = [
        (
            "Display",
            &["enabled", "mode", "scale", "transform", "position"],
        ),
        (
            "Colour",
            &["hdr", "vrr", "brightness", "sdr_white", "sdr_transfer"],
        ),
        (
            "Advanced HDR",
            &[
                "auto_hdr_timeout",
                "max_luminance",
                "min_luminance",
                "max_fall",
            ],
        ),
    ];
    for (section, keys) in sections {
        if section == "Advanced HDR" {
            body = body.push(
                button(if app.advanced_hdr {
                    "Hide advanced HDR"
                } else {
                    "Advanced HDR…"
                })
                .on_press(Message::AdvancedHdr),
            );
            if !app.advanced_hdr {
                continue;
            }
        } else {
            body = body.push(text(section).size(21));
        }
        for key in keys {
            let Some((index, _)) = output_editor::fields().find(|(_, f)| f.path[2] == *key) else {
                continue;
            };
            let field = output_editor::field(&app.model.document, index, &selected);
            let value = app.model.field_text(&field);
            let name = selected.clone();
            let local = app
                .model
                .document
                .value(&key_path(&["outputs", &selected, key]))
                .is_some()
                || app.model.drafts.contains_key(&field.id());
            let mut label = row![
                text(field.label.clone()).width(Fill),
                text(if local {
                    "Override"
                } else if selected == "*" {
                    "Built-in default"
                } else {
                    "Inherited"
                })
                .size(12),
                button("Reset").on_press(Message::OutputReset(name.clone(), index))
            ]
            .spacing(8);
            if selected == "*" && local {
                label = row![
                    text(field.label.clone()).width(Fill),
                    text("Shared default").size(12),
                    button("Reset").on_press(Message::OutputReset(name.clone(), index))
                ]
                .spacing(8);
            }
            let edit = move |value| Message::OutputEdit(name.clone(), index, value);
            let control: Element<'_, Message> = if *key == "position" && selected != "*" {
                let parts = position_parts(app, &selected);
                let x_name = selected.clone();
                let y_name = selected.clone();
                row![
                    text("X"),
                    text_input("X", &parts[0])
                        .on_input(move |v| Message::OutputPosition(x_name.clone(), 0, v))
                        .on_submit(Message::CommitPosition(selected.clone()))
                        .id("output-position-x"),
                    text("Y"),
                    text_input("Y", &parts[1])
                        .on_input(move |v| Message::OutputPosition(y_name.clone(), 1, v))
                        .on_submit(Message::CommitPosition(selected.clone()))
                        .id("output-position-y")
                ]
                .spacing(8)
                .into()
            } else if *key == "mode" && live.is_some_and(|o| !o.modes.is_empty()) {
                let modes = &live.unwrap().modes;
                let mut resolutions = vec!["preferred".to_owned(), "max".into()];
                for mode in modes {
                    let resolution = format!("{}x{}", mode.width, mode.height);
                    if !resolutions.contains(&resolution) {
                        resolutions.push(resolution);
                    }
                }
                let resolution = value
                    .split('@')
                    .next()
                    .filter(|s| !s.is_empty())
                    .unwrap_or("preferred")
                    .to_owned();
                let mut controls =
                    row![pick_list(resolutions, Some(resolution.clone()), edit)].spacing(8);
                if let Some((w, h)) = resolution.split_once('x') {
                    let refresh: Vec<String> = modes
                        .iter()
                        .filter(|m| m.width.to_string() == w && m.height.to_string() == h)
                        .map(|m| format!("{:.3}", f64::from(m.refresh_mhz) / 1000.0))
                        .collect();
                    let selected_rate = value.split_once('@').map(|(_, hz)| hz.to_owned());
                    let name = selected.clone();
                    controls = controls
                        .push(pick_list(refresh, selected_rate, move |hz| {
                            Message::OutputEdit(name.clone(), index, format!("{resolution}@{hz}"))
                        }))
                        .push(text("Hz"));
                }
                controls.into()
            } else {
                match field.kind {
                    Kind::Bool => {
                        let on = value == "true";
                        let last = *key == "enabled"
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
                        let toggle = checkbox(on).label(if last {
                            "Enabled — the last lit monitor must stay on"
                        } else {
                            "Enabled"
                        });
                        if last {
                            toggle.into()
                        } else {
                            toggle.on_toggle(move |on| edit(on.to_string())).into()
                        }
                    }
                    Kind::Enum => {
                        if *key == "vrr" && live.is_some_and(|o| o.vrr_capable == Some(false)) {
                            text("Unavailable: this monitor does not support variable refresh rate")
                                .into()
                        } else {
                            pick_list(
                                field.choices.clone(),
                                (!value.is_empty()).then_some(value.clone()),
                                edit,
                            )
                            .into()
                        }
                    }
                    _ => text_input(
                        if field.default.is_none() {
                            "Automatic / inherited"
                        } else {
                            "Value"
                        },
                        &value,
                    )
                    .on_input(edit)
                    .id(format!("field-{}", field.id()))
                    .width(Fill)
                    .into(),
                }
            };
            let mut row = column![label, control].spacing(6);
            if matches!(*key, "brightness" | "sdr_white") {
                let (min, max, default) = if *key == "brightness" {
                    (0.05, 1.0, 1.0)
                } else {
                    (80.0, 500.0, 203.0)
                };
                let name = selected.clone();
                row = row.push(
                    slider(
                        min..=max,
                        value.parse::<f64>().unwrap_or(default).clamp(min, max),
                        move |value| {
                            Message::OutputEdit(name.clone(), index, format!("{value:.3}"))
                        },
                    )
                    .step(if *key == "brightness" { 0.01 } else { 1.0 }),
                );
            }
            if *key == "scale" {
                let name = selected.clone();
                row = row.push(
                    pick_list(
                        vec!["100%", "125%", "150%", "175%", "200%", "250%", "300%"],
                        None::<&str>,
                        move |label| {
                            Message::OutputEdit(
                                name.clone(),
                                index,
                                (label.trim_end_matches('%').parse::<f64>().unwrap() / 100.0)
                                    .to_string(),
                            )
                        },
                    )
                    .placeholder("Scale presets"),
                );
                if let Some(mode) = live.and_then(|o| o.current.as_ref()).and_then(|o| o.mode) {
                    let transform = app
                        .monitors
                        .selected()
                        .map(|m| m.transform.as_str())
                        .unwrap_or("normal");
                    if let Some((size, fractional)) = value.parse().ok().and_then(|scale| {
                        skarn_settings::geometry::logical_size(
                            [mode.width, mode.height],
                            scale,
                            transform,
                        )
                    }) {
                        row = row.push(
                            text(format!(
                                "{} × {} logical pixels{}",
                                size[0],
                                size[1],
                                if fractional {
                                    " — fractional dimensions are rounded"
                                } else {
                                    ""
                                }
                            ))
                            .size(13),
                        );
                    }
                }
            }
            if *key == "hdr" && live.is_some_and(|o| o.hdr_capable == Some(false)) {
                row = row.push(
                    text("HDR is not available on this monitor with the current backend.").size(13),
                );
            }
            if let Some(entry) = live {
                let edid = match *key {
                    "max_luminance" => entry.edid_max_luminance,
                    "min_luminance" => entry.edid_min_luminance,
                    "max_fall" => entry.edid_max_fall,
                    _ => None,
                };
                if matches!(*key, "max_luminance" | "min_luminance" | "max_fall") {
                    row = row.push(
                        text(format!(
                            "Display reports: {}",
                            edid.map(|n| format!("{n} cd/m²"))
                                .unwrap_or_else(|| "not reported".into())
                        ))
                        .size(12),
                    );
                }
            }
            row = row.push(text(field.help).size(13));
            body = body.push(row);
        }
    }
    body = body.push(text("Hardware brightness").size(21))
        .push(text("Controls the monitor or laptop backlight directly. Changes take effect immediately and are separate from software brightness and the config file.").size(13))
        .push(button("Refresh hardware controls").on_press(Message::HardwareRefresh));
    if !app.hardware_notice.is_empty() {
        body = body.push(text(&app.hardware_notice).size(13));
    }
    for device in app
        .hardware_devices
        .iter()
        .filter(|d| selected == "*" || d.connector.as_ref().is_none_or(|c| c == &selected))
    {
        let label = format!(
            "{} · {}{}",
            device.label,
            device.kind,
            if device.connector.is_none() {
                " · connector not reported"
            } else {
                ""
            }
        );
        body = body.push(text(label));
        if let Some(maximum) = device.maximum.filter(|m| *m > 0) {
            let actual = device.actual.or(device.current).unwrap_or(0);
            let value = app
                .hardware_drafts
                .get(&device.token)
                .copied()
                .unwrap_or(f64::from(actual) * 100.0 / f64::from(maximum));
            let token = device.token.clone();
            body = body
                .push(
                    slider(0.0..=100.0, value.clamp(0.0, 100.0), move |value| {
                        Message::HardwareSet(token.clone(), value)
                    })
                    .step(1.0),
                )
                .push(
                    text(format!(
                        "{value:.0}% · reported {actual}/{maximum}{}",
                        if app.hardware_drafts.contains_key(&device.token) {
                            " · waiting for device"
                        } else {
                            ""
                        }
                    ))
                    .size(12),
                );
        }
        if let Some(error) = &device.error {
            body = body.push(text(error).size(13));
        }
    }
    body.into()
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
