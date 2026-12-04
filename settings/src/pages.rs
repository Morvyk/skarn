//! Page-specific interactions around the common field controls. Expensive discovery, validation,
//! portal requests and HTTP all run as explicit worker jobs; the idle page has no timers.
use crate::{
    app::{App, Message},
    choices,
    controls::{self, Target},
    file_dialog, theme,
};
use iced::{
    widget::{button, column, container, pick_list, row, text, text_input},
    Element, Fill, Task,
};
use skarn_settings::{
    document::{key_path, Document, SaveSession},
    schema::{self, Field, Kind},
};
use std::{collections::BTreeMap, path::PathBuf};

pub struct State {
    /// The pages (and monitors) whose advanced settings are shown.
    pub advanced_open: std::collections::BTreeSet<String>,
    pub errors: BTreeMap<String, String>,
    pub list_inputs: BTreeMap<(String, usize), String>,
    pub map_names: BTreeMap<String, String>,
    pub map_renames: BTreeMap<(String, String), String>,
    pub installed: choices::Installed,
    pub choices_open: bool,
    pub font: iced::Font,
    pub now: chrono::DateTime<chrono::Local>,
    pub icon_theme: String,
    pub workspace_name: String,
    pub device_name: String,
    pub weather_query: String,
    pub weather_results: Vec<choices::Place>,
    pub weather_busy: bool,
    pub effective: String,
    pub validating: bool,
    pub validation_source: String,
    pub reset_confirm: bool,
    pub dialog: Option<(u64, Selection, file_dialog::Cancel)>,
    pub next_dialog: u64,
    pub io_busy: bool,
    pub transfer_path: String,
}
impl Default for State {
    fn default() -> Self {
        Self {
            advanced_open: Default::default(),
            errors: BTreeMap::new(),
            list_inputs: BTreeMap::new(),
            map_names: BTreeMap::new(),
            map_renames: BTreeMap::new(),
            installed: Default::default(),
            choices_open: false,
            font: iced::Font::DEFAULT,
            now: chrono::Local::now(),
            icon_theme: String::new(),
            workspace_name: String::new(),
            device_name: String::new(),
            weather_query: String::new(),
            weather_results: vec![],
            weather_busy: false,
            effective: String::new(),
            validating: false,
            validation_source: String::new(),
            reset_confirm: false,
            dialog: None,
            next_dialog: 0,
            io_busy: false,
            transfer_path: String::new(),
        }
    }
}
#[derive(Clone, Debug)]
pub enum Selection {
    Field(Target),
    Import,
    Export,
}
#[derive(Clone, Debug)]
pub enum Edit {
    Installed(choices::Installed),
    Preset(bool),
    WorkspaceName(String),
    WorkspaceAdd,
    WorkspaceRemove(String),
    DeviceName(String),
    DeviceAdd,
    DeviceRemove(String),
    WeatherQuery(String),
    WeatherSearch,
    WeatherFound(Result<Vec<choices::Place>, String>),
    WeatherChoose(choices::Place),
    Validate,
    Validated(Result<String, String>),
    OpenFile,
    Opened(Result<String, String>),
    Import,
    Export,
    TransferPath(String),
    ImportPath,
    ExportPath,
    Chosen(Selection, Result<PathBuf, String>),
    Picked(u64, Result<PathBuf, String>),
    Imported(Result<String, String>),
    Exported(Result<String, String>),
    CancelDialog,
    ResetAll,
    ConfirmReset(bool),
    SearchPage(String),
    /// Shows or hides the advanced settings of a page (or of a monitor, `monitor:<name>`).
    ToggleAdvanced(String),
    /// Hides the validator's report under the page.
    DismissReport,
}
fn msg(edit: Edit) -> Message {
    Message::PageEdit(edit)
}
pub fn field(id: &str) -> &'static Field {
    schema::fields()
        .iter()
        .find(|f| f.id() == id)
        .expect("known settings field")
}
pub fn theme_document(app: &App) -> Document {
    let mut doc = app.model.document.clone();
    for field in schema::fields()
        .iter()
        .filter(|f| f.path[0] == "decorations")
    {
        if let Some(value) = app.model.drafts.get(&field.id()) {
            let value = if matches!(field.kind, Kind::String | Kind::Font | Kind::Color) {
                Some(toml_edit::Value::from(value.clone()))
            } else {
                value.parse().ok()
            };
            if let Some(value) = value {
                let _ = doc.set(&field.key_path(), Some(value));
            }
        }
    }
    doc
}
pub fn refresh_theme(app: &mut App) -> Task<Message> {
    let doc = theme_document(app);
    app.pages.font = theme::font(&doc);
    app.pages.now = chrono::Local::now();
    let next = app.model.field_text(field("decorations.icon_theme"));
    if app.pages.icon_theme != next {
        app.pages.icon_theme = next.clone();
        return Task::perform(
            async move { (next.clone(), theme::icons(next)) },
            |(name, icons)| Message::Icons(name, icons),
        );
    }
    Task::none()
}
pub fn browse(app: &mut App, selection: Selection) -> Task<Message> {
    if app.pages.dialog.is_some() || app.saving {
        return Task::none();
    }
    let mode = match &selection {
        Selection::Export => file_dialog::Mode::Save,
        Selection::Import => file_dialog::Mode::File,
        Selection::Field(target)
            if matches!(
                target.id().as_str(),
                "lock.pam_config_dir" | "panel.wallpaper.folder"
            ) =>
        {
            file_dialog::Mode::Directory
        }
        Selection::Field(target) if target.id() == "screenshot.path" => file_dialog::Mode::Save,
        Selection::Field(_) => file_dialog::Mode::File,
    };
    app.pages.next_dialog += 1;
    let id = app.pages.next_dialog;
    let title = match &selection {
        Selection::Field(t) => t.field().label,
        Selection::Import => "Import Skarn configuration".into(),
        Selection::Export => "Export Skarn configuration".into(),
    };
    let (cancel, task) = file_dialog::start(mode, title, id);
    app.pages.dialog = Some((id, selection, cancel));
    task
}
pub fn commit_drafts(app: &mut App) -> Result<(), String> {
    if let Some((id, error)) = app.pages.errors.first_key_value() {
        return Err(format!("{id}: {error}"));
    }
    for mut field in app.model.draft_fields() {
        if field.path.first().is_some_and(|p| p == "outputs") {
            let index = crate::output_editor::fields()
                .find(|(_, template)| template.path.last() == field.path.last())
                .unwrap()
                .0;
            field = crate::output_editor::field(&app.model.document, index, &field.path[1]);
        }
        if let Err(error) = app.model.commit_field(&field, false) {
            app.pages.errors.insert(field.id(), error.clone());
            app.model.page = field.page.clone();
            app.model.search = field.id();
            return Err(format!("{}: {error}", field.label));
        }
    }
    Ok(())
}
pub fn update(app: &mut App, edit: Edit) -> Task<Message> {
    if (app.saving
        && !matches!(
            edit,
            Edit::Installed(_) | Edit::WeatherFound(_) | Edit::Validated(_) | Edit::Opened(_)
        ))
        || (app.pages.io_busy
            && !matches!(
                edit,
                Edit::Imported(_) | Edit::Exported(_) | Edit::Opened(_)
            ))
    {
        return Task::none();
    }
    match edit {
        Edit::Installed(items) => {
            app.pages.installed = items;
            app.pages.choices_open = true;
        }
        Edit::Preset(light) => {
            let result = app.model.transaction(|doc| {
                for field in schema::fields()
                    .iter()
                    .filter(|f| f.path[0] == "decorations" && f.kind == Kind::Color)
                {
                    let default = field
                        .default
                        .as_deref()
                        .unwrap()
                        .parse::<toml_edit::Value>()
                        .unwrap();
                    let value = if light {
                        light_colour(&field.path[1])
                            .map(toml_edit::Value::from)
                            .unwrap_or_else(|| default.clone())
                    } else {
                        default.clone()
                    };
                    doc.set(
                        &field.key_path(),
                        if skarn_settings::document::same_value(&value, &default) {
                            None
                        } else {
                            Some(value)
                        },
                    )?;
                }
                Ok(())
            });
            match result {
                Ok(()) => app
                    .model
                    .drafts
                    .retain(|id, _| !id.starts_with("decorations.")),
                Err(error) => app.report = error,
            }
        }
        Edit::WorkspaceName(value) => app.pages.workspace_name = value,
        Edit::WorkspaceAdd => {
            let name = app.pages.workspace_name.trim().to_owned();
            let valid = name.parse::<u32>().is_ok_and(|n| (1..=9999).contains(&n))
                || name.strip_prefix("special:").is_some_and(|s| {
                    !s.is_empty() && s.len() <= 128 && !s.chars().any(char::is_control)
                });
            if !valid {
                app.report = "Use a workspace number from 1 to 9999, or special:NAME".into();
                return Task::none();
            }
            let path = key_path(&["workspaces", "rules", &name]);
            if app.model.document.value(&path).is_some() {
                app.report = "That workspace rule already exists".into();
                return Task::none();
            }
            if let Err(error) = app.model.transaction(|doc| {
                doc.edit_item(&path, |item| {
                    *item = toml_edit::Item::Table(toml_edit::Table::new());
                    Ok(())
                })
            }) {
                app.report = error;
            } else {
                app.pages.workspace_name.clear();
            }
        }
        Edit::WorkspaceRemove(name) => {
            if let Err(error) = app
                .model
                .transaction(|doc| doc.set(&key_path(&["workspaces", "rules", &name]), None))
            {
                app.report = error;
            }
            let prefix = format!("workspaces.rules.{name}.");
            app.model.drafts.retain(|id, _| !id.starts_with(&prefix));
        }
        Edit::DeviceName(value) => app.pages.device_name = value,
        Edit::DeviceAdd => {
            let name = app.pages.device_name.trim().to_owned();
            if name.is_empty() || name.len() > 256 || name.chars().any(char::is_control) {
                app.report = "Give the device's name as `skarn msg input-devices` prints it".into();
                return Task::none();
            }
            let path = key_path(&["input", "devices", &name]);
            if app.model.document.value(&path).is_some() {
                app.report = "That device already has its own settings".into();
                return Task::none();
            }
            if let Err(error) = app.model.transaction(|doc| {
                doc.edit_item(&path, |item| {
                    *item = toml_edit::Item::Table(toml_edit::Table::new());
                    Ok(())
                })
            }) {
                app.report = error;
            } else {
                app.pages.device_name.clear();
            }
        }
        Edit::DeviceRemove(name) => {
            if let Err(error) = app
                .model
                .transaction(|doc| doc.set(&key_path(&["input", "devices", &name]), None))
            {
                app.report = error;
            }
            let prefix = format!("input.devices.{name}.");
            app.model.drafts.retain(|id, _| !id.starts_with(&prefix));
        }
        Edit::WeatherQuery(value) => app.pages.weather_query = value,
        Edit::WeatherSearch if !app.pages.weather_busy => {
            app.pages.weather_busy = true;
            let query = app.pages.weather_query.clone();
            return Task::perform(async move { choices::search_place(&query) }, |result| {
                msg(Edit::WeatherFound(result))
            });
        }
        Edit::WeatherFound(result) => {
            app.pages.weather_busy = false;
            match result {
                Ok(places) => {
                    app.report = if places.is_empty() {
                        "No places found".into()
                    } else {
                        String::new()
                    };
                    app.pages.weather_results = places;
                }
                Err(error) => app.report = error,
            }
        }
        Edit::WeatherChoose(place) => {
            if let Err(error) = app.model.transaction(|doc| {
                for (name, value) in [
                    ("place", toml_edit::Value::from(place.name)),
                    ("latitude", place.latitude.into()),
                    ("longitude", place.longitude.into()),
                ] {
                    doc.set(&key_path(&["panel", "weather", name]), Some(value))?;
                }
                Ok(())
            }) {
                app.report = error;
            }
            for name in ["place", "latitude", "longitude"] {
                app.model.drafts.remove(&format!("panel.weather.{name}"));
            }
            app.pages.weather_results.clear();
        }
        Edit::Validate if !app.pages.validating => {
            if let Err(error) = commit_drafts(app) {
                app.report = error;
                return Task::none();
            }
            app.pages.validating = true;
            app.pages.validation_source = app.model.document.text();
            let session = app.session.clone();
            let bytes = app.model.document.text().into_bytes();
            let validator = app.options.validator.clone();
            return Task::perform(
                async move {
                    let session = session
                        .lock()
                        .map_err(|_| "Validation worker stopped".to_owned())?;
                    let prepared = session
                        .prepare(&bytes, |path| crate::validate::run(&validator, path))
                        .map_err(|e| e.to_string())?;
                    Ok(prepared.report().to_owned())
                },
                |result| msg(Edit::Validated(result)),
            );
        }
        Edit::Validated(result) => {
            app.pages.validating = false;
            if app.model.document.text() != app.pages.validation_source
                || !app.model.drafts.is_empty()
            {
                app.report = "The draft changed during validation. Validate again to check the current values.".into();
                return Task::none();
            }
            match result {
                Ok(report) => {
                    app.pages.effective = report.clone();
                    app.report = report;
                    app.pages.errors.clear();
                }
                Err(error) => {
                    show_diagnostic(app, &error);
                    app.pages.effective = error.clone();
                    app.report = error;
                }
            }
        }
        Edit::OpenFile => {
            let path = app.options.config.clone();
            return Task::perform(
                async move {
                    // This is an explicit launch. Reap the launcher without killing the editor
                    // it opened, which may legitimately outlive the Settings window.
                    let status = std::process::Command::new("xdg-open")
                        .arg(&path)
                        .stdin(std::process::Stdio::null())
                        .stdout(std::process::Stdio::null())
                        .stderr(std::process::Stdio::null())
                        .status()
                        .map_err(|e| e.to_string())?;
                    if status.success() {
                        Ok("Opened configuration file.".into())
                    } else {
                        Err(format!("Could not open file: {status}"))
                    }
                },
                |result| msg(Edit::Opened(result)),
            );
        }
        Edit::Opened(result) | Edit::Exported(result) => {
            app.pages.io_busy = false;
            app.report = result.unwrap_or_else(|e| e);
        }
        Edit::Import => return browse(app, Selection::Import),
        Edit::Export => {
            if let Err(error) = commit_drafts(app) {
                app.report = error;
                return Task::none();
            }
            return browse(app, Selection::Export);
        }
        Edit::TransferPath(path) => app.pages.transfer_path = path,
        Edit::ImportPath | Edit::ExportPath => {
            if app.pages.transfer_path.trim().is_empty() {
                app.report = "Enter a configuration file path".into();
                return Task::none();
            }
            let selection = if matches!(edit, Edit::ImportPath) {
                Selection::Import
            } else {
                Selection::Export
            };
            return update(
                app,
                Edit::Chosen(selection, Ok(app.pages.transfer_path.clone().into())),
            );
        }
        Edit::CancelDialog => {
            app.pages.dialog = None;
        }
        Edit::Picked(id, result) => {
            if !app
                .pages
                .dialog
                .as_ref()
                .is_some_and(|(active, _, _)| *active == id)
            {
                return Task::none();
            }
            let (_, selection, _) = app.pages.dialog.take().unwrap();
            return update(app, Edit::Chosen(selection, result));
        }
        Edit::Chosen(selection, result) => {
            let path = match result {
                Ok(path) => path,
                Err(error) => {
                    app.report = format!("File chooser: {error}. You can enter a path directly.");
                    return Task::none();
                }
            };
            match selection {
                // A monitor's setting (its ICC profile) is edited as the monitors page edits.
                Selection::Field(target) if target.path.first().is_some_and(|key| key == "outputs") => {
                    return app.update(Message::OutputEdit(
                        target.path[1].clone(),
                        target.index,
                        path.to_string_lossy().into_owned(),
                    ))
                }
                Selection::Field(target) => {
                    return app.update(Message::Control(controls::Edit::Set(
                        target,
                        path.to_string_lossy().into_owned(),
                    )))
                }
                Selection::Import => {
                    app.pages.io_busy = true;
                    return Task::perform(
                        async move {
                            use std::io::Read;
                            let file = std::fs::File::open(path).map_err(|e| e.to_string())?;
                            let mut bytes = vec![];
                            file.take(4 * 1024 * 1024 + 1)
                                .read_to_end(&mut bytes)
                                .map_err(|e| e.to_string())?;
                            if bytes.len() > 4 * 1024 * 1024 {
                                return Err("Config is larger than 4 MiB".into());
                            }
                            String::from_utf8(bytes).map_err(|e| e.to_string())
                        },
                        |result| msg(Edit::Imported(result)),
                    );
                }
                Selection::Export => {
                    if let Err(error) = commit_drafts(app) {
                        app.report = error;
                        return Task::none();
                    }
                    if crate::live::same_file(&path, &app.options.config) {
                        app.report = "Use Apply to save to the active configuration file.".into();
                        return Task::none();
                    }
                    app.pages.io_busy = true;
                    let bytes = app.model.document.text().into_bytes();
                    let validator = app.options.validator.clone();
                    return Task::perform(
                        async move {
                            let mut session = SaveSession::open(path).map_err(|e| e.to_string())?;
                            session
                                .save(&bytes, |path| crate::validate::run(&validator, path))
                                .map_err(|e| e.to_string())?;
                            Ok("Exported the validated configuration.".into())
                        },
                        |result| msg(Edit::Exported(result)),
                    );
                }
            }
        }
        Edit::Imported(result) => {
            app.pages.io_busy = false;
            match result.and_then(|source| app.model.transaction(|doc| doc.replace_text(&source))) {
                Ok(()) => {
                    app.model.drafts.clear();
                    app.invalid_source = None;
                    app.pages.errors.clear();
                    app.report =
                        "Imported into the draft. Review and Apply to replace the current file."
                            .into();
                }
                Err(error) => app.report = error,
            }
        }
        Edit::ResetAll => app.pages.reset_confirm = true,
        Edit::ConfirmReset(yes) => {
            app.pages.reset_confirm = false;
            if yes {
                if let Err(error) = app.model.transaction(|doc| doc.replace_text("")) {
                    app.report = error;
                }
                app.model.drafts.clear();
                app.pages.errors.clear();
                app.report =
                    "All settings reset in the draft. Apply to save, or Undo to restore.".into();
            }
        }
        Edit::DismissReport => app.report.clear(),
        Edit::ToggleAdvanced(page) => {
            if !app.pages.advanced_open.remove(&page) {
                app.pages.advanced_open.insert(page);
            }
        }
        Edit::SearchPage(page) => {
            app.model.page = page;
            app.model.search.clear();
        }
        _ => {}
    }
    refresh_theme(app)
}
fn light_colour(name: &str) -> Option<&'static str> {
    Some(match name {
        "active_background" => "#eff0f1ff",
        "inactive_background" => "#e3e5e7ff",
        "inactive_border" => "#bdc3c7ff",
        "active_text" | "panel_text" => "#232629ff",
        "inactive_text" | "panel_subtext" => "#626b73ff",
        "button_hover" => "#00000018",
        "panel_background" => "#eff0f1f0",
        "panel_popup_background" => "#eff0f1f5",
        "panel_border" => "#00000020",
        "panel_card" => "#00000008",
        "panel_card_hover" => "#00000012",
        "panel_divider" => "#00000020",
        "panel_desktop" => "#d7dce0ff",
        "panel_on_accent" => "#ffffffff",
        _ => return None,
    })
}

/// The fields of every table under `table` that the draft has, with the name of each in place
/// of `slot`: `[workspaces.rules.<name>]`, `[input.devices."<name>"]`.
fn slot_targets(app: &App, table: &[&str], slot: &str) -> Vec<Target> {
    let mut result = vec![];
    if let Some(table) = app
        .model
        .document
        .value(&key_path(table))
        .and_then(|i| i.as_table_like())
    {
        for (name, _) in table.iter() {
            for (index, field) in schema::fields()
                .iter()
                .enumerate()
                .filter(|(_, f)| f.path.iter().any(|p| p == slot))
            {
                let mut target = Target::at(index);
                target.path = field
                    .path
                    .iter()
                    .map(|p| if p == slot { name.to_owned() } else { p.clone() })
                    .collect();
                result.push(target);
            }
        }
    }
    result
}
pub fn workspace_targets(app: &App) -> Vec<Target> {
    slot_targets(app, &["workspaces", "rules"], "{workspace}")
}
/// The settings of each device that has a table of its own (`[input.devices."<name>"]`).
pub fn device_targets(app: &App) -> Vec<Target> {
    slot_targets(app, &["input", "devices"], "{device}")
}
pub fn extra<'a>(app: &'a App) -> Element<'a, Message> {
    let mut body = column![].spacing(16);
    match app.model.page.as_str() {
        "Appearance" => {
            body = body.push(crate::previews::decorations(app)).push(
                row![
                    crate::style::subtle("Start from a preset, then adjust the colours below.")
                        .width(Fill),
                    button("Light")
                        .style(button::secondary)
                        .on_press(msg(Edit::Preset(true))),
                    button("Dark")
                        .style(button::secondary)
                        .on_press(msg(Edit::Preset(false)))
                ]
                .spacing(8)
                .align_y(iced::Alignment::Center),
            )
        }
        "Effects" => body = body.push(crate::previews::blur(app)),
        "Panel" => {
            let mut rows = vec![crate::style::setting(
                text("Find a place").into(),
                Some(
                    crate::style::subtle("Searches Open-Meteo and stores the place's coordinates.")
                        .into(),
                ),
                row![
                    text_input("City or place name", &app.pages.weather_query)
                        .on_input(|v| msg(Edit::WeatherQuery(v)))
                        .on_submit_maybe(
                            (!app.pages.weather_busy).then(|| msg(Edit::WeatherSearch))
                        )
                        .id("weather-search")
                        .width(200),
                    button(if app.pages.weather_busy {
                        "Searching…"
                    } else {
                        "Search"
                    })
                    .style(button::secondary)
                    .on_press_maybe((!app.pages.weather_busy).then(|| msg(Edit::WeatherSearch)))
                ]
                .spacing(8)
                .into(),
                None,
            )];
            if !app.pages.weather_results.is_empty() {
                rows.push(crate::style::setting(
                    text("Results").into(),
                    None,
                    pick_list(
                        app.pages.weather_results.clone(),
                        None::<choices::Place>,
                        |place| msg(Edit::WeatherChoose(place)),
                    )
                    .placeholder("Choose a place")
                    .width(controls::COMPACT)
                    .into(),
                    None,
                ));
            }
            body = body.extend(crate::style::section(Some("Weather location"), rows));
        }
        "Input" => {
            body = body.push(crate::style::heading("One device")).push(crate::style::subtle(
                "A device with settings of its own, in place of those above. Its name is \
                 libinput's, letter for letter.",
            ));
            let targets = device_targets(app);
            let mut names: Vec<String> = targets.iter().map(|t| t.path[2].clone()).collect();
            names.dedup();
            for name in &names {
                let rows = targets
                    .iter()
                    .filter(|t| &t.path[2] == name)
                    .map(|t| controls::view(app, t.clone()))
                    .collect();
                body = body.push(
                    column![
                        row![
                            text(name.clone()).size(16).width(Fill),
                            button("Remove")
                                .style(button::text)
                                .on_press(msg(Edit::DeviceRemove(name.clone())))
                        ]
                        .align_y(iced::Alignment::Center),
                        crate::style::group(rows)
                    ]
                    .spacing(6),
                );
            }
            // The devices the session has that are not listed yet, to pick instead of typing.
            let connected: Vec<String> = app
                .live
                .as_ref()
                .map(|live| live.pointing_devices.clone())
                .unwrap_or_default()
                .into_iter()
                .filter(|device| !names.contains(device))
                .collect();
            let mut add = row![text_input("Device name", &app.pages.device_name)
                .id("device-name")
                .on_input(|v| msg(Edit::DeviceName(v)))
                .on_submit(msg(Edit::DeviceAdd))
                .width(260)]
            .spacing(8);
            if !connected.is_empty() {
                add = add.push(
                    pick_list(connected, None::<String>, |name| msg(Edit::DeviceName(name)))
                        .placeholder("Connected devices")
                        .width(controls::COMPACT),
                );
            }
            body = body.push(add.push(
                button("Add a device").style(button::secondary).on_press(msg(Edit::DeviceAdd)),
            ));
        }
        "Workspaces" => {
            body = body.push(crate::style::heading("Workspace rules"));
            let targets = workspace_targets(app);
            let mut names: Vec<String> = targets.iter().map(|t| t.path[2].clone()).collect();
            names.dedup();
            for name in names {
                let rows = targets
                    .iter()
                    .filter(|t| t.path[2] == name)
                    .map(|t| controls::view(app, t.clone()))
                    .collect();
                body = body.push(
                    column![
                        row![
                            text(format!("Workspace {name}")).size(16).width(Fill),
                            button("Remove")
                                .style(button::text)
                                .on_press(msg(Edit::WorkspaceRemove(name.clone())))
                        ]
                        .align_y(iced::Alignment::Center),
                        crate::style::group(rows)
                    ]
                    .spacing(6),
                );
            }
            body = body.push(
                row![
                    text_input(
                        "Workspace number, or special:NAME",
                        &app.pages.workspace_name
                    )
                    .id("workspace-name")
                    .on_input(|v| msg(Edit::WorkspaceName(v)))
                    .width(260),
                    button("Add a rule")
                        .style(button::secondary)
                        .on_press(msg(Edit::WorkspaceAdd))
                ]
                .spacing(8),
            );
        }
        "Advanced" => {
            body = body.push(
                row![
                    button(if app.pages.validating {
                        "Validating…"
                    } else {
                        "Validate draft"
                    })
                    .on_press_maybe((!app.pages.validating).then(|| msg(Edit::Validate))),
                    button("Open configuration file").on_press(msg(Edit::OpenFile))
                ]
                .spacing(8),
            );
            body = body.push(
                row![
                    button("Import…").on_press(msg(Edit::Import)),
                    button("Export…").on_press(msg(Edit::Export)),
                    button("Reset everything…").on_press(msg(Edit::ResetAll))
                ]
                .spacing(8),
            );
            body = body
                .push(
                    text_input(
                        "Import/export path (when a file chooser is unavailable)",
                        &app.pages.transfer_path,
                    )
                    .id("transfer-path")
                    .on_input(|path| msg(Edit::TransferPath(path))),
                )
                .push(
                    row![
                        button("Import from path").on_press(msg(Edit::ImportPath)),
                        button("Export to path").on_press(msg(Edit::ExportPath))
                    ]
                    .spacing(8),
                );
            if app.pages.reset_confirm {
                body = body.push(container(column![text("Reset every setting to its built-in default? The draft can be restored with Undo; the file changes only on Apply."), row![button("Cancel").on_press(msg(Edit::ConfirmReset(false))), button("Reset draft").on_press(msg(Edit::ConfirmReset(true)))].spacing(8)].spacing(8)).padding(12).style(container::bordered_box));
            }
            if !app.pages.effective.is_empty() {
                body = body
                    .push(crate::style::heading(
                        "Effective configuration and diagnostics",
                    ))
                    .push(text(&app.pages.effective).font(iced::Font::MONOSPACE));
            }
            body = body.push(crate::style::heading("Raw TOML"));
        }
        _ => {}
    }
    body.into()
}

pub fn show_diagnostic(app: &mut App, report: &str) {
    let Some((line, column)) = location(report) else {
        return;
    };
    if let Some(path) = app.model.document.path_at(line, column) {
        if let Some(field) = schema::fields().iter().find(|f| {
            f.path.len() == path.len()
                && f.path
                    .iter()
                    .zip(&path)
                    .all(|(a, b)| a.starts_with('{') || a == b)
        }) {
            app.pages.errors.insert(path.join("."), report.to_owned());
            app.model.page = field.page.clone();
            app.model.search = path.join(".");
        }
    }
}
fn location(report: &str) -> Option<(usize, usize)> {
    let rest = report.split("line ").nth(1)?;
    let line = rest
        .split(|c: char| !c.is_ascii_digit())
        .next()?
        .parse()
        .ok()?;
    let rest = rest.split("column ").nth(1)?;
    let column = rest
        .split(|c: char| !c.is_ascii_digit())
        .next()?
        .parse()
        .ok()?;
    Some((line, column))
}

#[cfg(test)]
mod tests {
    use super::*;
    use iced_test::simulator::Simulator;
    fn app(dir: &std::path::Path) -> App {
        std::fs::write(dir.join("config.toml"), "# original header\n").unwrap();
        App::open(crate::Options {
            config: dir.join("config.toml"),
            socket: None,
            offline: true,
            validator: "unused".into(),
        })
        .unwrap()
    }
    fn click(app: &mut App, label: &str) {
        let messages: Vec<_> = {
            let mut ui =
                Simulator::with_size(iced::Settings::default(), (1000., 1500.), extra(app));
            ui.click(label).unwrap();
            ui.into_messages().collect()
        };
        for message in messages {
            let _ = app.update(message);
        }
    }
    #[test]
    fn presets_workspace_forms_and_reset_confirmation_are_undoable() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = app(dir.path());
        app.model.page = "Appearance".into();
        click(&mut app, "Light");
        assert_eq!(
            app.model.field_text(field("decorations.active_background")),
            "#eff0f1ff"
        );
        assert!(app.model.document.text().starts_with("# original header\n"));
        let _ = app.update(Message::Undo);
        assert_eq!(app.model.document.text(), app.model.document.original());
        app.model.page = "Workspaces".into();
        app.pages.workspace_name = "special:dev.tools".into();
        click(&mut app, "Add a rule");
        let targets = workspace_targets(&app);
        assert!(!targets.is_empty());
        let output = targets
            .into_iter()
            .find(|t| t.path.last().unwrap() == "output")
            .unwrap();
        let _ = app.update(Message::Control(controls::Edit::Set(output, "DP.1".into())));
        commit_drafts(&mut app).unwrap();
        assert_eq!(
            app.model
                .document
                .value(&key_path(&[
                    "workspaces",
                    "rules",
                    "special:dev.tools",
                    "output"
                ]))
                .unwrap()
                .as_str(),
            Some("DP.1")
        );
        // A device's own table is added by name, edited, and taken away again whole.
        app.model.page = "Input".into();
        click(&mut app, "Add a device");
        assert!(device_targets(&app).is_empty(), "{}", app.report);
        app.pages.device_name = " ELAN0676:00 04F3:3195 Touchpad ".into();
        click(&mut app, "Add a device");
        let targets = device_targets(&app);
        assert_eq!(targets.len(), 15);
        assert!(targets.iter().all(|t| t.path[2] == "ELAN0676:00 04F3:3195 Touchpad"));
        let natural = targets
            .into_iter()
            .find(|t| t.path.last().unwrap() == "natural_scroll")
            .unwrap();
        let _ = app.update(Message::Control(controls::Edit::Set(natural, "true".into())));
        commit_drafts(&mut app).unwrap();
        let own = key_path(&["input", "devices", "ELAN0676:00 04F3:3195 Touchpad", "natural_scroll"]);
        assert_eq!(app.model.document.value(&own).unwrap().as_bool(), Some(true));
        click(&mut app, "Remove");
        assert!(device_targets(&app).is_empty());
        assert!(app.model.document.value(&own).is_none());
        app.model.page = "Advanced".into();
        let before = app.model.document.text();
        click(&mut app, "Reset everything…");
        assert_eq!(app.model.document.text(), before);
        click(&mut app, "Reset draft");
        assert_eq!(app.model.document.text(), "");
        let _ = app.update(Message::Undo);
        assert_eq!(app.model.document.text(), before);
    }
    #[test]
    fn place_choice_is_one_transaction_and_invalid_formats_are_visible() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = app(dir.path());
        let places = choices::parse_places(
            r#"{"results":[{"name":"Göteborg","latitude":57.7,"longitude":11.9}]}"#,
        )
        .unwrap();
        let _ = app.update(msg(Edit::WeatherChoose(places[0].clone())));
        assert_eq!(
            app.model
                .document
                .value(&key_path(&["panel", "weather", "latitude"]))
                .unwrap()
                .as_float(),
            Some(57.7)
        );
        let _ = app.update(Message::Undo);
        assert_eq!(app.model.document.text(), app.model.document.original());
        assert_eq!(
            location("exit status: 1: file: line 12, column 8: invalid value"),
            Some((12, 8))
        );
    }
    #[test]
    fn import_retains_the_disk_base_and_diagnostics_select_the_matching_field() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = app(dir.path());
        let _ = app.update(msg(Edit::Imported(Ok(
            "[input]\naccel_speed = 4.0\n".into()
        ))));
        assert_eq!(app.model.document.original(), "# original header\n");
        show_diagnostic(&mut app, "line 2, column 15: outside range");
        assert_eq!(app.model.page, "Input");
        assert!(app.pages.errors.contains_key("input.accel_speed"));
        let _ = app.update(Message::Undo);
        assert_eq!(app.model.document.text(), app.model.document.original());
    }
}
