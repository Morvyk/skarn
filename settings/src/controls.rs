//! Typed controls share the checked field inventory. Targets retain structured path components
//! so output names, workspace names and rule indices never depend on splitting a dotted label.
use crate::{
    app::{App, Message},
    pages,
};
use iced::{
    widget::{button, column, container, pick_list, row, slider, text, text_input, tooltip},
    Element, Fill,
};
use skarn_settings::{
    document::{value_text, Segment},
    schema::{self, Field, Kind},
};

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Target {
    pub index: usize,
    pub path: Vec<String>,
}
impl Target {
    pub fn at(index: usize) -> Self {
        Self {
            index,
            path: schema::fields()[index].path.clone(),
        }
    }
    pub fn field(&self) -> Field {
        let mut field = schema::fields()[self.index].clone();
        field.path = self.path.clone();
        field
    }
    pub fn id(&self) -> String {
        self.path.join(".")
    }
}
#[derive(Clone, Debug)]
pub enum Edit {
    Set(Target, String),
    PatternText(Target, String),
    UseList(Target, bool),
    Reset(Target),
    Resolve(Target, bool),
    Colour(Target, usize, f32),
    ListSet(Target, usize, String),
    ListAdd(Target),
    ListRemove(Target, usize),
    ListMove(Target, usize, bool),
    MapValue(Target, String, String),
    MapRemove(Target, String),
    MapName(Target, String),
    MapAdd(Target),
    MapRenameDraft(Target, String, String),
    MapRename(Target, String),
    Choices,
    Browse(Target),
}
fn msg(edit: Edit) -> Message {
    Message::Control(edit)
}
fn array(app: &App, target: &Target) -> Result<toml_edit::Array, String> {
    if app.model.field_text(&target.field()).trim().is_empty() {
        return Ok(toml_edit::Array::new());
    }
    app.model
        .field_text(&target.field())
        .parse::<toml_edit::Value>()
        .ok()
        .and_then(|v| v.as_array().cloned())
        .ok_or_else(|| "Enter a TOML array".into())
}
fn strings(target: &Target) -> bool {
    !matches!(
        target.id().as_str(),
        "screenshot.text_sizes" | "screenshot.widths"
    )
}
fn stage(app: &mut App, target: &Target, value: String) {
    let field = target.field();
    app.model.edit(&field, value);
    // Check partial input immediately, while retaining it for the next keystroke. The real
    // compositor parser is still required before any file replacement.
    let mut probe = skarn_settings::model::Model::new(&app.model.document.text()).unwrap();
    probe.edit(&field, app.model.field_text(&field));
    match probe.commit_field(&field, false) {
        Ok(()) => {
            app.pages.errors.remove(&target.id());
        }
        Err(error) => {
            app.pages.errors.insert(target.id(), error);
        }
    }
}
pub fn update(app: &mut App, edit: Edit) -> iced::Task<Message> {
    if app.saving || app.pages.io_busy {
        return iced::Task::none();
    }
    let result: Result<(), String> = (|| {
        match edit {
            Edit::Set(target, value) => stage(app, &target, value),
            Edit::PatternText(target, value) => {
                stage(app, &target, toml_edit::Value::from(value).to_string())
            }
            Edit::UseList(target, list) => {
                let current = app
                    .model
                    .field_text(&target.field())
                    .parse::<toml_edit::Value>()
                    .unwrap_or_else(|_| "".into());
                let value = if list {
                    if current.is_array() {
                        current
                    } else {
                        let mut array = toml_edit::Array::new();
                        array.push(current);
                        array.into()
                    }
                } else {
                    current
                        .as_array()
                        .and_then(|a| a.get(0))
                        .cloned()
                        .unwrap_or(current)
                };
                stage(app, &target, value.to_string());
            }
            Edit::Reset(target) => {
                app.model.commit_field(&target.field(), true)?;
                app.pages.errors.remove(&target.id());
                app.pages
                    .list_inputs
                    .retain(|(id, _), _| *id != target.id());
            }
            Edit::Resolve(target, keep) => app.model.resolve_conflict(&target.field(), keep)?,
            Edit::Colour(target, channel, value) => {
                let color = crate::theme::rgba(&app.model.field_text(&target.field()))
                    .unwrap_or(iced::Color::BLACK);
                let mut rgba = [color.r, color.g, color.b, color.a];
                if let Some(component) = rgba.get_mut(channel) {
                    *component = value.clamp(0.0, 1.0);
                }
                stage(
                    app,
                    &target,
                    format!(
                        "#{:02x}{:02x}{:02x}{:02x}",
                        (rgba[0] * 255.).round() as u8,
                        (rgba[1] * 255.).round() as u8,
                        (rgba[2] * 255.).round() as u8,
                        (rgba[3] * 255.).round() as u8
                    ),
                );
            }
            Edit::ListSet(target, index, value) => {
                app.pages
                    .list_inputs
                    .insert((target.id(), index), value.clone());
                let parsed = if strings(&target)
                    && !(target.id() == "general.startup" && value.trim_start().starts_with('['))
                {
                    Ok(toml_edit::Value::from(value))
                } else {
                    value
                        .parse()
                        .map_err(|e: toml_edit::TomlError| e.to_string())
                };
                match parsed {
                    Ok(mut value) => {
                        let mut values = array(app, &target)?;
                        let previous =
                            values.get_mut(index).ok_or("List entry no longer exists")?;
                        *value.decor_mut() = previous.decor().clone();
                        *previous = value;
                        stage(app, &target, values.to_string());
                        app.pages.list_inputs.remove(&(target.id(), index));
                    }
                    Err(error) => {
                        app.pages.errors.insert(target.id(), error);
                    }
                }
            }
            Edit::ListAdd(target) => {
                let mut values = array(app, &target)?;
                values.push(if strings(&target) {
                    toml_edit::Value::from("")
                } else {
                    toml_edit::Value::from(1.0)
                });
                stage(app, &target, values.to_string());
            }
            Edit::ListRemove(target, index) => {
                let mut values = array(app, &target)?;
                if index < values.len() {
                    values.remove(index);
                }
                app.pages
                    .list_inputs
                    .retain(|(id, _), _| *id != target.id());
                stage(app, &target, values.to_string());
            }
            Edit::ListMove(target, index, up) => {
                let mut values = array(app, &target)?;
                let other = if up {
                    index.checked_sub(1)
                } else {
                    index.checked_add(1).filter(|i| *i < values.len())
                };
                if let Some(other) = other {
                    let a = values
                        .get(index)
                        .ok_or("List entry no longer exists")?
                        .clone();
                    let b = values.get(other).unwrap().clone();
                    *values.get_mut(index).unwrap() = b;
                    *values.get_mut(other).unwrap() = a;
                    app.pages
                        .list_inputs
                        .retain(|(id, _), _| *id != target.id());
                    stage(app, &target, values.to_string());
                }
            }
            Edit::MapName(target, value) => {
                app.pages.map_names.insert(target.id(), value);
            }
            Edit::MapValue(target, key, value) => {
                let mut path: Vec<_> = target.path.iter().cloned().map(Segment::Key).collect();
                path.push(Segment::Key(key));
                app.model
                    .transaction(|doc| doc.set(&path, Some(value.into())))?;
            }
            Edit::MapRemove(target, key) => {
                let mut path: Vec<_> = target.path.iter().cloned().map(Segment::Key).collect();
                path.push(Segment::Key(key));
                app.model.transaction(|doc| doc.set(&path, None))?;
            }
            Edit::MapAdd(target) => {
                let key = app
                    .pages
                    .map_names
                    .get(&target.id())
                    .cloned()
                    .unwrap_or_default();
                if key.trim().is_empty() {
                    return Err("Enter a variable name".into());
                }
                let mut path: Vec<_> = target.path.iter().cloned().map(Segment::Key).collect();
                path.push(Segment::Key(key));
                if app.model.document.value(&path).is_some() {
                    return Err("That variable already exists".into());
                }
                app.model
                    .transaction(|doc| doc.set(&path, Some("".into())))?;
                app.pages.map_names.remove(&target.id());
            }
            Edit::MapRenameDraft(target, key, value) => {
                app.pages.map_renames.insert((target.id(), key), value);
            }
            Edit::MapRename(target, key) => {
                if let Some(name) = app.pages.map_renames.get(&(target.id(), key.clone())) {
                    if name.trim().is_empty() {
                        return Err("Enter a variable name".into());
                    }
                    let path: Vec<_> = target.path.iter().cloned().map(Segment::Key).collect();
                    app.model
                        .transaction(|doc| doc.rename_key(&path, &key, name))?;
                }
                app.pages.map_renames.remove(&(target.id(), key));
            }
            Edit::Choices | Edit::Browse(_) => unreachable!(),
        }
        Ok(())
    })();
    if let Err(error) = result {
        app.report = error;
    }
    app.rules.generation += 1;
    app.rules.testing = false;
    app.rules.results.clear();
    app.rules.error.clear();
    pages::refresh_theme(app)
}

pub fn view<'a>(app: &'a App, target: Target) -> Element<'a, Message> {
    let field = target.field();
    let value = app.model.field_text(&field);
    let input = |placeholder: &str| {
        let target = target.clone();
        text_input(placeholder, &value)
            .id(format!("field-{}", target.id()))
            .font(app.pages.font)
            .on_input(move |value| msg(Edit::Set(target.clone(), value)))
    };
    let control: Element<'a, Message> = match field.kind {
        Kind::Bool if field.default.is_none() => choice(
            app,
            &target,
            &["true".to_owned(), "false".to_owned()],
            &value,
        ),
        Kind::Bool => {
            let target = target.clone();
            iced::widget::toggler(value == "true")
                .on_toggle(move |on| msg(Edit::Set(target.clone(), on.to_string())))
                .size(20)
                .into()
        }
        Kind::Enum if !field.choices.is_empty() => choice(app, &target, &field.choices, &value),
        Kind::Integer | Kind::Number => {
            let mut line = row![].spacing(10).align_y(iced::Alignment::Center);
            if let (Some(min), Some(max)) = (field.min, field.max) {
                let target = target.clone();
                let integer = field.kind == Kind::Integer;
                line = line.push(
                    slider(
                        min..=max,
                        value.parse::<f64>().unwrap_or(min).clamp(min, max),
                        move |n| {
                            msg(Edit::Set(
                                target.clone(),
                                if integer {
                                    (n.round() as i64).to_string()
                                } else {
                                    format!("{n:.4}")
                                },
                            ))
                        },
                    )
                    .step(if integer { 1.0 } else { (max - min) / 500.0 })
                    .width(COMPACT - NUMBER - 10.0),
                );
            }
            line.push(input("Automatic").width(NUMBER)).into()
        }
        Kind::Color => {
            let color = crate::theme::rgba(&value).unwrap_or(iced::Color::BLACK);
            let key = format!("colour:{}", target.id());
            let open = app.pages.advanced_open.contains(&key);
            let swatch = button(text(" "))
                .width(40)
                .height(30)
                .style(move |theme: &iced::Theme, _| button::Style {
                    background: Some(color.into()),
                    border: iced::Border {
                        color: theme.extended_palette().background.strong.color,
                        width: 1.0,
                        radius: 6.0.into(),
                    },
                    ..button::Style::default()
                })
                .on_press(Message::PageEdit(pages::Edit::ToggleAdvanced(key)));
            let mut group = column![row![swatch, input("#RRGGBBAA").width(COMPACT - 50.0)]
                .spacing(10)
                .align_y(iced::Alignment::Center)]
            .spacing(5)
            .width(COMPACT);
            if open {
                for (channel, (label, value)) in ["Red", "Green", "Blue", "Alpha"]
                    .into_iter()
                    .zip([color.r, color.g, color.b, color.a])
                    .enumerate()
                {
                    let target = target.clone();
                    group = group.push(
                        row![
                            text(label).size(12).width(45),
                            slider(0.0..=1.0, value, move |v| msg(Edit::Colour(
                                target.clone(),
                                channel,
                                v
                            )))
                            .step(1.0_f32 / 255.0_f32)
                        ]
                        .spacing(8),
                    );
                }
            }
            group.into()
        }
        Kind::Pattern => {
            let parsed = value.parse::<toml_edit::Value>().ok();
            if parsed.as_ref().is_some_and(toml_edit::Value::is_array) {
                column![
                    list(app, &target),
                    button("Use one pattern").on_press(msg(Edit::UseList(target.clone(), false)))
                ]
                .spacing(8)
                .into()
            } else {
                let pattern = parsed
                    .as_ref()
                    .and_then(toml_edit::Value::as_str)
                    .unwrap_or("");
                let t = target.clone();
                column![
                    text_input("Whole-value regular expression", pattern)
                        .id(format!("field-{}", target.id()))
                        .on_input(move |v| msg(Edit::PatternText(t.clone(), v))),
                    button("Match any of several patterns")
                        .on_press(msg(Edit::UseList(target.clone(), true)))
                ]
                .spacing(8)
                .into()
            }
        }
        Kind::Union
            if matches!(
                field.path.last().map(String::as_str),
                Some("blur" | "kind" | "layer" | "outputs")
            ) =>
        {
            union(app, &target)
        }
        Kind::List => list(app, &target),
        Kind::Map => map(app, &target),
        Kind::Path => row![
            input("Path").width(Fill),
            button("Browse…")
                .style(button::secondary)
                .on_press(msg(Edit::Browse(target.clone())))
        ]
        .spacing(8)
        .width(COMPACT + 80.0)
        .into(),
        Kind::Font => installed_picker(
            app,
            &target,
            input("Font family"),
            &app.pages.installed.fonts,
        ),
        _ if field.id() == "decorations.icon_theme" => installed_picker(
            app,
            &target,
            input("Icon theme"),
            &app.pages.installed.icons,
        ),
        _ if field.id() == "general.cursor_theme" => installed_picker(
            app,
            &target,
            input("Cursor theme"),
            &app.pages.installed.cursors,
        ),
        _ => input(if field.kind == Kind::Union {
            "TOML value"
        } else {
            "Automatic"
        })
        .width(COMPACT)
        .into(),
    };
    let (help, truncated) = summary(&field.help);
    let wide = matches!(
        field.kind,
        Kind::Pattern | Kind::List | Kind::Map | Kind::Union
    );
    let local = app.model.drafts.contains_key(&field.id())
        || app.model.document.value(&field.key_path()).is_some();
    let title = tooltip(
        text(field.label.clone()).font(app.pages.font),
        container(text(field.id()).size(12).font(iced::Font::MONOSPACE))
            .padding(6)
            .style(container::rounded_box),
        tooltip::Position::Top,
    );
    let description: Element<'a, Message> = if truncated {
        tooltip(
            crate::style::subtle(help).font(app.pages.font),
            container(text(field.help.clone()).size(13).font(app.pages.font))
                .max_width(460)
                .padding(8)
                .style(container::rounded_box),
            tooltip::Position::Bottom,
        )
        .into()
    } else {
        crate::style::subtle(help).font(app.pages.font).into()
    };
    let reset = local.then(|| crate::style::quiet("Reset", msg(Edit::Reset(target.clone()))));
    // A switch's title flips it too: the whole row is the target, as in desktop settings.
    let title: Element<'a, Message> = if field.kind == Kind::Bool && field.default.is_some() {
        iced::widget::mouse_area(title)
            .on_press(msg(Edit::Set(
                target.clone(),
                (value != "true").to_string(),
            )))
            .interaction(iced::mouse::Interaction::Pointer)
            .into()
    } else {
        title.into()
    };
    let mut card = column![if wide {
        crate::style::wide_setting(title, Some(description), control, reset)
    } else {
        crate::style::setting(title, Some(description), control, reset)
    }]
    .spacing(6);
    if let Some(error) = app.pages.errors.get(&field.id()) {
        card = card.push(
            text(error)
                .size(13)
                .color(iced::Color::from_rgb8(220, 70, 80)),
        );
    }
    if app.model.conflicts.contains(&field.id()) {
        card = card.push(
            row![
                text("Changed outside Settings"),
                button("Keep my value").on_press(msg(Edit::Resolve(target.clone(), true))),
                button("Use file value").on_press(msg(Edit::Resolve(target.clone(), false)))
            ]
            .spacing(8),
        );
    }
    if matches!(
        field.id().as_str(),
        "panel.clock_format"
            | "panel.clock_tooltip_format"
            | "panel.date_format"
            | "screenshot.path"
    ) {
        card = card.push(crate::style::subtle(format!(
            "Preview: {}",
            crate::choices::format_time(&value, app.pages.now).unwrap_or_else(|e| e)
        )));
    }
    card.into()
}

/// A pick list of `choices` under readable names, with "Automatic" first when the field has
/// no default (choosing it removes the value).
fn choice<'a>(
    app: &'a App,
    target: &Target,
    choices: &[String],
    value: &str,
) -> Element<'a, Message> {
    let field = target.field();
    let mut options: Vec<crate::style::Choice> = choices
        .iter()
        .map(|v| crate::style::Choice::of(v))
        .collect();
    if field.default.is_none() {
        options.insert(
            0,
            crate::style::Choice {
                value: String::new(),
                label: "Automatic".into(),
            },
        );
    }
    let shown = options.iter().find(|c| c.value == value).cloned();
    let target = target.clone();
    pick_list(options, shown, move |choice: crate::style::Choice| {
        msg(Edit::Set(target.clone(), choice.value))
    })
    .placeholder("Automatic")
    .font(app.pages.font)
    .width(COMPACT)
    .into()
}

/// The width of a compact control (a switch's row, a choice, a slider and its number).
pub const COMPACT: f32 = 300.0;
/// The width of a number's text box next to its slider.
const NUMBER: f32 = 90.0;

/// The one-line description of `help`: its first sentence, cut at a word near 110 characters;
/// whether something was left out (the whole text is the description's tooltip).
fn summary(help: &str) -> (String, bool) {
    let first = help
        .split_once(". ")
        .map(|(sentence, _)| format!("{sentence}."))
        .unwrap_or_else(|| help.to_owned());
    let cut = if first.chars().count() > 110 {
        let short: String = first.chars().take(110).collect();
        format!(
            "{}…",
            short.rsplit_once(' ').map(|(s, _)| s).unwrap_or(&short)
        )
    } else {
        first
    };
    let truncated = cut.trim_end_matches('…').len() < help.trim_end_matches('.').len();
    (cut, truncated)
}
fn union<'a>(app: &'a App, target: &Target) -> Element<'a, Message> {
    let value = app
        .model
        .field_text(&target.field())
        .parse::<toml_edit::Value>()
        .ok();
    let key = target.path.last().unwrap().as_str();
    if value.as_ref().is_some_and(toml_edit::Value::is_array) {
        return column![
            list(app, target),
            button("Use one value").on_press(msg(Edit::UseList(target.clone(), false)))
        ]
        .spacing(8)
        .into();
    }
    let names: Vec<String> = match key {
        "blur" => {
            if target.path[0] == "panel_rule" || target.path[0] == "panel" {
                vec!["on".into(), "off".into()]
            } else {
                vec!["on".into(), "off".into(), "client".into()]
            }
        }
        "kind" => schema::PANEL_KINDS
            .iter()
            .map(|s| (*s).to_owned())
            .collect(),
        "layer" => ["background", "bottom", "top", "overlay"]
            .iter()
            .map(|s| (*s).to_owned())
            .collect(),
        _ => vec!["all".into()],
    };
    let mut choices = vec!["Automatic".to_owned()];
    choices.extend(names);
    let selected = value
        .as_ref()
        .and_then(toml_edit::Value::as_str)
        .map(str::to_owned)
        .or_else(|| {
            value
                .as_ref()
                .and_then(toml_edit::Value::as_bool)
                .map(|on| if on { "on".into() } else { "off".into() })
        })
        .unwrap_or_else(|| "Automatic".into());
    let t = target.clone();
    let mut group = column![pick_list(
        choices,
        Some(selected),
        move |value: String| msg(Edit::Set(
            t.clone(),
            if value == "Automatic" {
                String::new()
            } else {
                toml_edit::Value::from(value).to_string()
            }
        ))
    )]
    .spacing(8);
    if key != "blur" {
        group = group.push(button("Use a list").on_press(msg(Edit::UseList(target.clone(), true))));
    }
    group.into()
}

fn installed_picker<'a>(
    app: &'a App,
    target: &Target,
    input: iced::widget::TextInput<'a, Message>,
    choices: &[String],
) -> Element<'a, Message> {
    let mut group = column![row![
        input.width(Fill),
        button("Installed…")
            .style(button::secondary)
            .on_press(msg(Edit::Choices))
    ]
    .spacing(8)]
    .spacing(6)
    .width(COMPACT + 80.0);
    if app.pages.choices_open {
        let target = target.clone();
        group = group.push(
            pick_list(choices.to_vec(), None::<String>, move |v| {
                msg(Edit::Set(target.clone(), v))
            })
            .placeholder("Choose an installed item")
            .font(app.pages.font),
        );
    }
    group.into()
}
fn list<'a>(app: &'a App, target: &Target) -> Element<'a, Message> {
    let mut group = column![].spacing(7);
    let values = array(app, target).unwrap_or_default();
    for (i, value) in values.iter().enumerate() {
        let value = app
            .pages
            .list_inputs
            .get(&(target.id(), i))
            .cloned()
            .unwrap_or_else(|| {
                value
                    .as_str()
                    .map(str::to_owned)
                    .unwrap_or_else(|| value_text(value))
            });
        let input_target = target.clone();
        group = group.push(
            row![
                text_input("Entry", &value)
                    .on_input(move |v| msg(Edit::ListSet(input_target.clone(), i, v)))
                    .id(format!("list-{}-{i}", target.id()))
                    .font(app.pages.font)
                    .width(Fill),
                button("↑").on_press_maybe((i > 0).then(|| msg(Edit::ListMove(
                    target.clone(),
                    i,
                    true
                )))),
                button("↓").on_press_maybe((i + 1 < values.len()).then(|| msg(Edit::ListMove(
                    target.clone(),
                    i,
                    false
                )))),
                button("Remove").on_press(msg(Edit::ListRemove(target.clone(), i)))
            ]
            .spacing(6),
        );
    }
    group
        .push(
            button("+ Add entry")
                .style(button::secondary)
                .on_press(msg(Edit::ListAdd(target.clone()))),
        )
        .into()
}
fn map<'a>(app: &'a App, target: &Target) -> Element<'a, Message> {
    let mut group = column![].spacing(8);
    let path: Vec<_> = target.path.iter().cloned().map(Segment::Key).collect();
    if let Some(table) = app
        .model
        .document
        .value(&path)
        .and_then(|v| v.as_table_like())
    {
        for (key, item) in table.iter() {
            let value = item.as_str().unwrap_or("");
            let name = app
                .pages
                .map_renames
                .get(&(target.id(), key.into()))
                .map(String::as_str)
                .unwrap_or(key);
            let (t, k) = (target.clone(), key.to_owned());
            let name = text_input("Variable", name)
                .on_input(move |v| msg(Edit::MapRenameDraft(t.clone(), k.clone(), v)))
                .width(Fill);
            let (t, k) = (target.clone(), key.to_owned());
            let value = text_input("Value", value)
                .on_input(move |v| msg(Edit::MapValue(t.clone(), k.clone(), v)))
                .width(Fill);
            group = group.push(
                column![
                    row![
                        name,
                        button("Rename").on_press(msg(Edit::MapRename(target.clone(), key.into())))
                    ]
                    .spacing(6),
                    row![
                        value,
                        button("Remove").on_press(msg(Edit::MapRemove(target.clone(), key.into())))
                    ]
                    .spacing(6)
                ]
                .spacing(5),
            );
        }
    }
    let name = app
        .pages
        .map_names
        .get(&target.id())
        .map(String::as_str)
        .unwrap_or("");
    let t = target.clone();
    group
        .push(
            row![
                text_input("New variable name", name)
                    .on_input(move |v| msg(Edit::MapName(t.clone(), v))),
                button("+ Add variable")
                    .style(button::secondary)
                    .on_press(msg(Edit::MapAdd(target.clone())))
            ]
            .spacing(8),
        )
        .into()
}

#[cfg(test)]
mod tests {
    use super::*;
    use iced_test::simulator::{press_key, Simulator};
    fn target(id: &str) -> Target {
        Target::at(schema::fields().iter().position(|f| f.id() == id).unwrap())
    }
    fn app(dir: &std::path::Path, source: &str) -> App {
        std::fs::write(dir.join("config.toml"), source).unwrap();
        App::open(crate::Options {
            config: dir.join("config.toml"),
            socket: None,
            offline: true,
            validator: "never-run-in-simulator".into(),
        })
        .unwrap()
    }
    fn type_into(app: &mut App, target: Target, id: &str, value: &str) {
        let messages: Vec<_> = {
            let mut ui =
                Simulator::with_size(iced::Settings::default(), (850., 1300.), view(app, target));
            ui.click(iced::widget::Id::from(id.to_owned())).unwrap();
            let mut select = press_key(iced::keyboard::Key::Character("a".into()), None);
            if let iced::Event::Keyboard(iced::keyboard::Event::KeyPressed { modifiers, .. }) =
                &mut select
            {
                *modifiers = iced::keyboard::Modifiers::CTRL;
            }
            ui.simulate([
                iced::Event::Keyboard(iced::keyboard::Event::ModifiersChanged(
                    iced::keyboard::Modifiers::CTRL,
                )),
                select,
                iced::Event::Keyboard(iced::keyboard::Event::ModifiersChanged(
                    iced::keyboard::Modifiers::default(),
                )),
            ]);
            ui.typewrite(value);
            ui.into_messages().collect()
        };
        for message in messages {
            let _ = app.update(message);
        }
    }
    #[test]
    fn generated_widgets_on_each_settings_page_edit_the_expected_key() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = app(dir.path(), "# hand-written header\n");
        for (id, value) in [
            ("general.cursor_theme", "Adwaita"),
            ("input.accel_speed", "0.4"),
            ("decorations.active_background", "#abcdef80"),
            ("blur.size", "20"),
            ("switcher.delay_ms", "230"),
            ("idle.lock_after", "900"),
            ("screenshot.path", "/tmp/Capture_%Y.png"),
            ("panel.clock_format", "%H:%M:%S"),
        ] {
            let target = target(id);
            app.model.page = target.field().page;
            type_into(&mut app, target.clone(), &format!("field-{id}"), value);
            assert_eq!(app.model.field_text(&target.field()), value, "{id}");
            app.model.commit_field(&target.field(), false).unwrap();
            assert!(
                app.model
                    .document
                    .value(&target.field().key_path())
                    .is_some(),
                "{id}"
            );
        }
        for id in ["workspaces.wrap", "ipc.audit"] {
            let target = target(id);
            let messages: Vec<_> = {
                let mut ui = Simulator::with_size(
                    iced::Settings::default(),
                    (850., 500.),
                    view(&app, target.clone()),
                );
                ui.click(target.field().label.as_str()).unwrap();
                ui.into_messages().collect()
            };
            for message in messages {
                let _ = app.update(message);
            }
            app.model.commit_field(&target.field(), false).unwrap();
            assert_eq!(
                app.model
                    .document
                    .value(&target.field().key_path())
                    .unwrap()
                    .as_bool(),
                Some(false)
            );
        }
        assert!(app
            .model
            .document
            .text()
            .starts_with("# hand-written header\n"));
    }
    #[test]
    fn partial_list_numbers_block_apply_and_map_renames_preserve_comments() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = app(
            dir.path(),
            "[general.env]\n# keep variable note\nOLD = 'value' # keep inline\n",
        );
        let widths = target("screenshot.widths");
        type_into(&mut app, widths.clone(), "list-screenshot.widths-0", "-");
        assert!(app.pages.errors.contains_key("screenshot.widths"));
        assert!(pages::commit_drafts(&mut app).is_err());
        type_into(&mut app, widths.clone(), "list-screenshot.widths-0", "3.5");
        pages::commit_drafts(&mut app).unwrap();
        assert_eq!(
            app.model
                .document
                .value(&key_path(&["screenshot", "widths"]))
                .unwrap()
                .as_array()
                .unwrap()
                .get(0)
                .unwrap()
                .as_float(),
            Some(3.5)
        );
        let env = target("general.env");
        let _ = app.update(msg(Edit::MapRenameDraft(
            env.clone(),
            "OLD".into(),
            "NEW".into(),
        )));
        let _ = app.update(msg(Edit::MapRename(env, "OLD".into())));
        assert!(app
            .model
            .document
            .text()
            .contains("NEW = 'value' # keep inline"));
        assert!(app.model.document.text().contains("# keep variable note"));
    }
    use skarn_settings::document::key_path;
}
