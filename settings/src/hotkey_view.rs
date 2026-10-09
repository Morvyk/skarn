//! Hotkey rows and the in-page editor. Row save stages one atomic edit; the common Apply flow
//! validates the complete document and preserves comments before replacing the config file.
use crate::{
    action_catalog,
    app::{App, Message},
    hotkeys::{self, Draft, Row},
};
use iced::{
    widget::{button, checkbox, column, container, pick_list, row, text, text_input},
    Element, Fill, Task,
};
use skarn_ipc::{bind::BindValue, request::CaptureChordReply};
use skarn_settings::document::key_path;

#[derive(Clone, Debug)]
pub enum Edit {
    Open(Option<Row>),
    Cancel,
    Filter(String),
    ActionSearch(String),
    Chord(String),
    Description(String),
    Action(String),
    Argument(String, String),
    EnableArgument(String, bool),
    Flag(&'static str, bool),
    Save(bool),
    ApproveApply,
    Remove(Row),
    Restore(Row),
    Capture,
    CancelCapture,
    Progress(u64, String),
    Captured(u64, Result<CaptureChordReply, String>),
    Undo,
    Redo,
    Applications,
    ApplicationsReady(Vec<(String, String)>),
    Program(String),
    Resolve(String, bool),
}
fn message(edit: Edit) -> Message {
    Message::Hotkey(edit)
}
fn rows(app: &App) -> Vec<Row> {
    hotkeys::rows(
        &app.model.document,
        app.live.as_ref().map(|s| s.binds.as_slice()).unwrap_or(&[]),
    )
}

pub fn update(app: &mut App, edit: Edit) -> Task<Message> {
    if app.saving {
        return Task::none();
    }
    let editor = &mut app.hotkeys;
    match edit {
        Edit::Open(row) => {
            let capture = row.is_some();
            editor.open(row);
            if capture {
                return app.update(message(Edit::Capture));
            }
        }
        Edit::Cancel => {
            editor.draft = None;
            editor.capture = None;
            editor.conflicts.clear();
            editor.error.clear();
        }
        Edit::Filter(value) => editor.filter = value,
        Edit::ActionSearch(value) => editor.action_search = value,
        Edit::Chord(value) => editor.edit(|d| d.chord = value),
        Edit::Description(value) => editor.edit(|d| d.description = value),
        Edit::Action(name) => editor.edit(|d| {
            d.form = action_catalog::Form::new(&name);
            d.disabled = false;
        }),
        Edit::Argument(key, value) => editor.edit(|d| {
            d.form.values.insert(key, value);
        }),
        Edit::EnableArgument(key, on) => editor.edit(|d| {
            if on {
                d.form.enabled.insert(key);
            } else {
                d.form.enabled.remove(&key);
            }
        }),
        Edit::Flag(flag, on) => editor.edit(|d| match flag {
            "repeat" => d.form.flags.repeat = on,
            "when-locked" => d.form.flags.when_locked = on,
            "when-inhibited" => d.form.flags.when_inhibited = on,
            "release" => d.form.flags.on_release = on,
            "disabled" => d.disabled = on,
            _ => {}
        }),
        Edit::Undo => editor.undo(),
        Edit::Redo => editor.redo(),
        Edit::Capture => {
            if app
                .connection
                .as_ref()
                .is_some_and(|c| c.features.iter().any(|f| f == "capture-chord"))
            {
                editor.next_capture += 1;
                editor.capture = Some(editor.next_capture);
                editor.capture_modifiers.clear();
                editor.error.clear();
            } else {
                editor.error = "Chord capture needs a connected compositor with capture-chord support. You can type a chord while offline.".into();
            }
        }
        Edit::CancelCapture => editor.capture = None,
        Edit::Progress(id, modifiers) if editor.capture == Some(id) => {
            tracing::debug!("chord capture ready");
            editor.capture_modifiers = modifiers
        }
        Edit::Captured(id, result) if editor.capture == Some(id) => {
            editor.capture = None;
            match result {
                Ok(reply) => {
                    if let Some(chord) = reply.chord {
                        editor.edit(|d| d.chord = chord);
                    } else if reply.clear {
                        editor.edit(|d| d.chord.clear());
                    } else {
                        editor.error = format!("Capture {}", reply.reason);
                    }
                    if let Some(draft) = &editor.draft {
                        editor.conflicts = draft.conflicts(&hotkeys::rows(
                            &app.model.document,
                            app.live.as_ref().map(|s| s.binds.as_slice()).unwrap_or(&[]),
                        ));
                    }
                }
                Err(error) => editor.error = error,
            }
        }
        Edit::Progress(..) | Edit::Captured(..) => {}
        Edit::ApproveApply => {
            for row in &editor.conflicts {
                editor.approved.insert(row.id.clone());
            }
            editor.conflicts.clear();
            editor.error.clear();
            return app.update(Message::Apply);
        }
        Edit::Save(replace) => {
            let all = hotkeys::rows(
                &app.model.document,
                app.live.as_ref().map(|s| s.binds.as_slice()).unwrap_or(&[]),
            );
            if let Some(draft) = editor.draft.clone() {
                editor.conflicts = draft.conflicts(&all);
                if !replace && !editor.conflicts.is_empty() {
                    editor.error =
                        "This chord is already assigned. Replace it or cancel this edit.".into();
                    return Task::none();
                }
                match app.model.transaction(|doc| draft.write(doc, replace, &all)) {
                    Ok(()) => {
                        for row in &editor.conflicts {
                            editor.approved.insert(row.id.clone());
                        }
                        editor.draft = None;
                        editor.capture = None;
                        editor.conflicts.clear();
                        editor.error.clear();
                    }
                    Err(error) => editor.error = error,
                }
            }
        }
        Edit::Remove(row) => {
            if !row.editable() {
                return Task::none();
            }
            if row.switcher.is_some() {
                app.model.page = "Switcher".into();
                return Task::none();
            }
            let result = app.model.transaction(|doc| {
                doc.set(
                    &key_path(&["binds", &row.chord]),
                    row.default.as_ref().map(|_| "none".into()),
                )?;
                doc.set_description(&key_path(&["binds", &hotkeys::canonical(&row.chord)?]), "")
            });
            if let Err(error) = result {
                editor.error = error;
            }
        }
        Edit::Restore(row) => {
            let result = app.model.transaction(|doc| {
                if let Some(key) = row.switcher {
                    doc.set(&key_path(&["switcher", &key]), None)
                } else {
                    doc.set(&key_path(&["binds", &row.chord]), None)?;
                    doc.set_description(&key_path(&["binds", &hotkeys::canonical(&row.chord)?]), "")
                }
            });
            if let Err(error) = result {
                editor.error = error;
            }
        }
        Edit::Applications => {
            return Task::perform(async { crate::programs::scan() }, |apps| {
                message(Edit::ApplicationsReady(apps))
            })
        }
        Edit::ApplicationsReady(apps) => app.programs = Some(apps),
        Edit::Program(command) => {
            editor.edit(|draft| {
                draft.form.values.insert("command".into(), command);
            });
            app.programs = None;
        }
        Edit::Resolve(chord, keep) => {
            let mut field = skarn_settings::schema::fields()
                .iter()
                .find(|f| f.path.first().is_some_and(|p| p == "binds"))
                .unwrap()
                .clone();
            field.path = vec!["binds".into(), chord];
            if let Err(error) = app.model.resolve_conflict(&field, keep) {
                editor.error = error;
            }
        }
    }
    Task::none()
}

pub fn view(app: &App) -> Element<'_, Message> {
    let editor = &app.hotkeys;
    let mut content = column![row![
        text_input("Filter chord, action or description…", &editor.filter)
            .on_input(|v| message(Edit::Filter(v)))
            .id("hotkey-filter"),
        button("+ Add hotkey")
            .style(button::primary)
            .on_press(message(Edit::Open(None)))
    ]
    .spacing(8)]
    .spacing(16);
    if let Some(draft) = &editor.draft {
        content = content.push(edit_form(app, draft));
    }
    if !editor.error.is_empty() {
        content = content.push(text(&editor.error));
    }
    if !editor.conflicts.is_empty() {
        let mut conflicts = column![text("Already assigned").size(18)].spacing(6);
        for row in &editor.conflicts {
            conflicts = conflicts.push(text(format!(
                "{} — {} ({})",
                row.chord, row.description, row.origin
            )));
        }
        conflicts = conflicts.push(
            row![
                button("Cancel edit").on_press(message(Edit::Cancel)),
                button(if editor.draft.is_some() {
                    "Replace assignment"
                } else {
                    "Keep my shortcuts"
                })
                .on_press(message(if editor.draft.is_some() {
                    Edit::Save(true)
                } else {
                    Edit::ApproveApply
                }))
            ]
            .spacing(8),
        );
        content = content.push(
            container(conflicts)
                .padding(12)
                .style(container::bordered_box),
        );
    }
    for conflict in app
        .model
        .conflicts
        .iter()
        .filter_map(|key| key.strip_prefix("binds."))
    {
        content = content.push(
            row![
                text(format!("{conflict} changed in the file")),
                button("Keep my value").on_press(message(Edit::Resolve(conflict.into(), true))),
                button("Use file value").on_press(message(Edit::Resolve(conflict.into(), false)))
            ]
            .spacing(8),
        );
    }
    let mut list = Vec::new();
    for bind in rows(app)
        .into_iter()
        .filter(|row| row.matches(&editor.filter) && row.matches(&app.model.search))
    {
        let flags = match &bind.value {
            BindValue::Bind { flags, .. } => [
                (flags.on_release, "on release"),
                (flags.repeat, "repeats"),
                (flags.when_locked, "when locked"),
                (flags.when_inhibited, "when inhibited"),
            ]
            .iter()
            .filter(|(on, _)| *on)
            .map(|(_, label)| *label)
            .collect::<Vec<_>>()
            .join(", "),
            _ => String::new(),
        };
        let mut subtitle = format!("{} · {}", bind.origin, bind.action_name());
        if lone_modifier(&bind.chord) {
            subtitle = format!("{subtitle} · tapped on its own");
        }
        if !flags.is_empty() {
            subtitle = format!("{subtitle} · {flags}");
        }
        let chord = button(text(bind.chord.clone()).size(14))
            .style(button::secondary)
            .on_press_maybe(
                bind.editable()
                    .then(|| message(Edit::Open(Some(bind.clone())))),
            )
            .width(180);
        let mut actions = row![].spacing(2).align_y(iced::Alignment::Center);
        if bind.editable() {
            if bind.origin.starts_with("Yours") || bind.switcher.is_some() {
                actions = actions.push(crate::style::quiet(
                    "Restore default",
                    message(Edit::Restore(bind.clone())),
                ));
            }
            actions = actions.push(crate::style::quiet(
                if bind.switcher.is_some() {
                    "Settings"
                } else {
                    "Remove"
                },
                message(Edit::Remove(bind.clone())),
            ));
        }
        list.push(
            row![
                column![
                    text(bind.description.clone()),
                    crate::style::subtle(subtitle)
                ]
                .spacing(2)
                .width(Fill),
                chord,
                container(actions).width(170).align_x(iced::Alignment::End)
            ]
            .spacing(12)
            .align_y(iced::Alignment::Center)
            .into(),
        );
    }
    if !list.is_empty() {
        content = content.push(crate::style::group(list));
    }
    content.into()
}

fn edit_form<'a>(app: &'a App, draft: &'a Draft) -> Element<'a, Message> {
    let editor = &app.hotkeys;
    let mut content = column![
        text(if draft.original.is_some() {
            "Edit shortcut"
        } else {
            "New shortcut"
        })
        .size(22),
        row![
            text_input("Super+Return", &draft.chord)
                .id("hotkey-chord")
                .on_input(|v| message(Edit::Chord(v))),
            button("Record chord").on_press(message(Edit::Capture))
        ]
        .spacing(8),
        text_input("Description", &draft.description)
            .id("hotkey-description")
            .on_input(|v| message(Edit::Description(v)))
    ]
    .spacing(10);
    if editor.capture.is_some() {
        content = content.push(row![column![text(format!("Press the keys… {}{}", editor.capture_modifiers, if editor.capture_modifiers.is_empty() { "" } else { "+…" })).size(18), crate::style::subtle("A modifier tapped on its own (Super) is a shortcut too: it runs when the key comes up.")].spacing(2), button("Cancel capture").on_press(message(Edit::CancelCapture))].spacing(8))
            .push(text("Esc cancels. Backspace/Delete clears. Mouse chords need a modifier; capture expires after ten seconds.").size(13));
    }
    if draft
        .original
        .as_ref()
        .is_some_and(|r| r.switcher.is_some())
    {
        content = content.push(text("This edits the switcher's chord. Its direction and repeat behavior belong to the switcher."));
    } else {
        let choices: Vec<_> = action_catalog::catalogue()
            .iter()
            .filter(|s| {
                s.name.contains(&editor.action_search.to_lowercase())
                    || s.label
                        .to_lowercase()
                        .contains(&editor.action_search.to_lowercase())
            })
            .filter(|s| {
                skarn_ipc::Action::from_value(serde_json::json!({ s.name.clone(): s.seed }))
                    .is_ok_and(|a| a.bindable())
            })
            .map(|s| s.name.clone())
            .collect();
        content = content.push(
            row![
                text_input("Find an action…", &editor.action_search)
                    .on_input(|v| message(Edit::ActionSearch(v))),
                pick_list(choices, Some(draft.form.action.clone()), |name| message(
                    Edit::Action(name)
                ))
            ]
            .spacing(8),
        );
        for arg in &action_catalog::spec(&draft.form.action).fields {
            let key = arg.name.clone();
            let value = draft
                .form
                .values
                .get(&key)
                .map(String::as_str)
                .unwrap_or("");
            let enabled = !arg.optional || draft.form.enabled.contains(&key);
            let mut line = row![text(key.replace('_', " ")).width(150)].spacing(10);
            if arg.optional {
                let key = key.clone();
                line = line.push(
                    checkbox(enabled)
                        .label("Use")
                        .on_toggle(move |on| message(Edit::EnableArgument(key.clone(), on))),
                );
            }
            if enabled {
                let input: Element<'a, Message> = match arg.kind.as_str() {
                    "bool" => checkbox(value == "true")
                        .on_toggle(move |v| message(Edit::Argument(key.clone(), v.to_string())))
                        .into(),
                    "enum" if !arg.choices.is_empty() => {
                        pick_list(arg.choices.clone(), Some(value.to_owned()), move |v| {
                            message(Edit::Argument(key.clone(), v))
                        })
                        .into()
                    }
                    _ => text_input(
                        if arg.kind == "toml" {
                            "TOML value"
                        } else {
                            "Value"
                        },
                        value,
                    )
                    .id(format!("action-{}", arg.name))
                    .on_input(move |v| message(Edit::Argument(key.clone(), v)))
                    .width(Fill)
                    .into(),
                };
                line = line.push(input);
            }
            content = content.push(line);
        }
        if draft.form.action == "spawn" {
            content =
                content.push(button("Browse applications").on_press(message(Edit::Applications)));
            if let Some(programs) = &app.programs {
                let names: Vec<String> = programs.iter().map(|(name, _)| name.clone()).collect();
                content = content.push(pick_list(names, None::<String>, |name| {
                    message(Edit::Program(
                        programs
                            .iter()
                            .find(|(n, _)| n == &name)
                            .map(|(_, c)| c.clone())
                            .unwrap_or_default(),
                    ))
                }));
            }
        }
        for (key, label, on) in [
            ("repeat", "Repeat while held", draft.form.flags.repeat),
            ("when-locked", "When locked", draft.form.flags.when_locked),
            (
                "when-inhibited",
                "When shortcuts are inhibited",
                draft.form.flags.when_inhibited,
            ),
            ("release", "Run on release", draft.form.flags.on_release),
            ("disabled", "Disable this chord", draft.disabled),
        ] {
            content = content.push(
                checkbox(on)
                    .label(label)
                    .on_toggle(move |v| message(Edit::Flag(key, v))),
            );
        }
    }
    let preview = draft.preview();
    content = content.push(
        text(match preview {
            Ok(value) => value,
            Err(error) => error,
        })
        .font(iced::Font::MONOSPACE),
    );
    content
        .push(
            row![
                button("Undo edit").on_press(message(Edit::Undo)),
                button("Redo edit").on_press(message(Edit::Redo)),
                button("Cancel edit").on_press(message(Edit::Cancel)),
                button("Save shortcut").on_press(message(Edit::Save(false)))
            ]
            .spacing(8),
        )
        .padding(16)
        .into()
}

/// Whether `chord` is a modifier key alone (`Super_L`), which the compositor runs as a tap.
fn lone_modifier(chord: &str) -> bool {
    let key = chord.rsplit('+').next().unwrap_or(chord);
    matches!(
        key,
        "Super_L"
            | "Super_R"
            | "Control_L"
            | "Control_R"
            | "Alt_L"
            | "Alt_R"
            | "Shift_L"
            | "Shift_R"
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use iced_test::simulator::Simulator;
    fn app(dir: &std::path::Path) -> App {
        let mut app = App::open(crate::Options {
            config: dir.join("config.toml"),
            socket: None,
            offline: true,
            validator: "unused-by-simulator".into(),
        })
        .unwrap();
        app.model.page = "Hotkeys".into();
        app
    }
    fn click(app: &mut App, label: &str) {
        let messages: Vec<_> = {
            let mut ui = Simulator::with_size(iced::Settings::default(), (1200., 2200.), view(app));
            ui.click(label).unwrap();
            ui.into_messages().collect()
        };
        for message in messages {
            let _ = app.update(message);
        }
    }
    fn type_into(app: &mut App, id: &str, value: &str) {
        let messages: Vec<_> = {
            let mut ui = Simulator::with_size(iced::Settings::default(), (1200., 2200.), view(app));
            ui.click(iced::widget::Id::from(id.to_owned())).unwrap();
            ui.typewrite(value);
            ui.into_messages().collect()
        };
        for message in messages {
            let _ = app.update(message);
        }
    }
    #[test]
    fn plus_capture_conflict_replace_and_undo_use_real_widgets() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("config.toml"),
            "# handwritten\n[general]\npanel = true\n",
        )
        .unwrap();
        let mut app = app(dir.path());
        click(&mut app, "+ Add hotkey");
        assert!(app.hotkeys.draft.is_some());
        type_into(&mut app, "hotkey-description", "My custom shortcut");
        // The worker and real compositor are independently exercised across their socket. Feed
        // that worker's terminal message through the identical UI reducer here.
        app.hotkeys.capture = Some(7);
        let _ = app.update(message(Edit::Progress(7, "Super".into())));
        assert_eq!(app.hotkeys.capture_modifiers, "Super");
        let _ = app.update(message(Edit::Captured(
            7,
            Ok(CaptureChordReply {
                chord: Some("Super+l".into()),
                ..Default::default()
            }),
        )));
        assert!(!app.hotkeys.conflicts.is_empty());
        click(&mut app, "Save shortcut");
        assert!(!app.model.document.text().contains("[binds]"));
        click(&mut app, "Replace assignment");
        assert!(app.hotkeys.draft.is_none());
        assert!(app.model.document.text().contains("[binds]"));
        assert!(app.model.document.text().contains("# handwritten"));
        assert_eq!(
            app.model
                .document
                .description(&key_path(&["binds", "Super+l"]))
                .as_deref(),
            Some("My custom shortcut")
        );
        let _ = app.update(Message::Undo);
        assert!(!app.model.document.text().contains("[binds]"));
        let _ = app.update(Message::Redo);
        assert!(app.model.document.text().contains("[binds]"));
    }
    #[test]
    fn partial_form_typing_and_capture_cancellation_are_undoable() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = app(dir.path());
        click(&mut app, "+ Add hotkey");
        type_into(&mut app, "hotkey-chord", "Super+T");
        assert_eq!(app.hotkeys.draft.as_ref().unwrap().chord, "Super+T");
        let before = app.hotkeys.draft.as_ref().unwrap().chord.clone();
        let _ = app.update(message(Edit::Chord("Super+Y".into())));
        click(&mut app, "Undo edit");
        assert_eq!(app.hotkeys.draft.as_ref().unwrap().chord, before);
        click(&mut app, "Redo edit");
        assert_eq!(app.hotkeys.draft.as_ref().unwrap().chord, "Super+Y");
        app.hotkeys.capture = Some(9);
        click(&mut app, "Cancel capture");
        let _ = app.update(message(Edit::Captured(
            9,
            Ok(CaptureChordReply {
                chord: Some("Super+l".into()),
                ..Default::default()
            }),
        )));
        assert_eq!(
            app.hotkeys.draft.as_ref().unwrap().chord,
            "Super+Y",
            "a late reply cannot replace a cancelled edit"
        );
    }
}
