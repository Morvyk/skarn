//! Ordered effect-rule lists and the shared typed field cards for each selected rule. A fresh
//! tester snapshot is requested explicitly; stale replies are discarded after another selection.
use crate::{
    app::{App, Message},
    controls::{self, Target},
    rule_match::{Matcher, Subject},
};
use iced::{
    widget::{button, column, container, pick_list, row, text},
    Element, Fill, Task,
};
use skarn_settings::{
    document::{key_path, Segment},
    rules, schema,
};

#[derive(Clone, Debug)]
pub struct State {
    pub table: String,
    pub selected: Option<usize>,
    pub section: String,
    pub kind: String,
    pub testing: bool,
    pub generation: u64,
    pub results: Vec<(String, bool)>,
    pub error: String,
}
impl Default for State {
    fn default() -> Self {
        Self {
            table: "window_rule".into(),
            selected: None,
            section: "Match".into(),
            kind: "bar".into(),
            testing: false,
            generation: 0,
            results: vec![],
            error: String::new(),
        }
    }
}
#[derive(Clone, Debug)]
pub enum Edit {
    Table(String),
    Select(usize),
    Section(String),
    Kind(String),
    Add,
    Remove(usize),
    Move(usize, bool),
    Resolve(bool),
    Test,
    Tested(u64, Result<Vec<(String, bool)>, String>),
}
fn msg(edit: Edit) -> Message {
    Message::Rule(edit)
}
fn current_path(app: &App) -> Vec<Segment> {
    let mut path = key_path(&[&app.rules.table]);
    if let Some(index) = app.rules.selected {
        path.push(Segment::Index(index));
    }
    path
}
pub fn all_targets(app: &App) -> Vec<Target> {
    let mut targets = vec![];
    for table in rules::TABLES {
        for index in 0..rules::count(&app.model.document, table) {
            targets.extend(rule_targets(table, index));
        }
    }
    for kind in schema::PANEL_KINDS {
        targets.extend(panel_targets(kind));
    }
    targets
}
fn rule_targets(table: &str, rule: usize) -> Vec<Target> {
    schema::fields()
        .iter()
        .enumerate()
        .filter(|(_, f)| f.path[0] == table)
        .map(|(index, _)| {
            let mut target = Target::at(index);
            target.path[1] = rule.to_string();
            target
        })
        .collect()
}
fn panel_targets(kind: &str) -> Vec<Target> {
    schema::fields()
        .iter()
        .enumerate()
        .filter(|(_, f)| f.path.get(1).is_some_and(|p| p == "effects"))
        .map(|(index, _)| {
            let mut target = Target::at(index);
            target.path[2] = kind.into();
            target
        })
        .collect()
}
fn commit_selected(app: &mut App) -> Result<(), String> {
    let targets = if app.rules.table == "panel.effects" {
        panel_targets(&app.rules.kind)
    } else {
        rule_targets(&app.rules.table, app.rules.selected.unwrap_or(usize::MAX))
    };
    for target in targets {
        if let Some(error) = app.pages.errors.get(&target.id()) {
            return Err(error.clone());
        }
        if app.model.drafts.contains_key(&target.id()) {
            app.model.commit_field(&target.field(), false)?;
        }
    }
    Ok(())
}
pub fn update(app: &mut App, edit: Edit) -> Task<Message> {
    if (app.saving || app.pages.io_busy) && !matches!(edit, Edit::Tested(..)) {
        return Task::none();
    }
    let section_only = matches!(edit, Edit::Section(_));
    let structural = matches!(edit, Edit::Add | Edit::Remove(_) | Edit::Move(..));
    if structural {
        // Commit every indexed draft before changing the indices, including an edited rule that
        // is no longer selected. Invalid partial values keep the list stationary.
        for field in app
            .model
            .draft_fields()
            .into_iter()
            .filter(|f| rules::TABLES.contains(&f.path[0].as_str()))
        {
            if let Err(error) = app.model.commit_field(&field, false) {
                app.rules.error = error;
                return Task::none();
            }
        }
    }
    match edit {
        Edit::Table(table) => {
            app.rules.table = table;
            app.rules.selected = None;
        }
        Edit::Select(index) => app.rules.selected = Some(index),
        Edit::Section(section) => app.rules.section = section,
        Edit::Kind(kind) => app.rules.kind = kind,
        Edit::Add => {
            let table = app.rules.table.clone();
            let mut selected = None;
            match app.model.transaction(|doc| {
                selected = Some(rules::add(doc, &table)?);
                Ok(())
            }) {
                Ok(()) => {
                    app.rules.selected = selected;
                    app.rules.section = "Match".into();
                }
                Err(error) => app.rules.error = error,
            }
        }
        Edit::Remove(index) => {
            let table = app.rules.table.clone();
            match app
                .model
                .transaction(|doc| rules::remove(doc, &table, index))
            {
                Ok(()) => {
                    app.rules.selected = None;
                    app.pages
                        .errors
                        .retain(|id, _| !id.starts_with(&format!("{table}.")));
                }
                Err(error) => app.rules.error = error,
            }
        }
        Edit::Move(index, up) => {
            let table = app.rules.table.clone();
            let count = rules::count(&app.model.document, &table);
            let to = if up {
                index.checked_sub(1)
            } else {
                index.checked_add(1).filter(|i| *i < count)
            };
            if let Some(to) = to {
                match app
                    .model
                    .transaction(|doc| rules::move_rule(doc, &table, index, to))
                {
                    Ok(()) => app.rules.selected = Some(to),
                    Err(error) => app.rules.error = error,
                }
            }
        }
        Edit::Resolve(keep) => {
            let mut field = schema::fields()
                .iter()
                .find(|f| f.path[0] == app.rules.table)
                .unwrap()
                .clone();
            field.path = vec![app.rules.table.clone()];
            if let Err(error) = app.model.resolve_conflict(&field, keep) {
                app.rules.error = error;
            } else {
                app.rules.selected = None;
                app.rules.error.clear();
            }
        }
        Edit::Test => {
            if let Err(error) = commit_selected(app) {
                app.rules.error = error;
                return Task::none();
            }
            let Some(connection) = app.connection.clone() else {
                app.rules.error = "Connect to Skarn to test against its windows and layers.".into();
                return Task::none();
            };
            let Some(rule) = app.model.document.value(&current_path(app)).cloned() else {
                return Task::none();
            };
            let table = app.rules.table.clone();
            app.rules.generation += 1;
            let generation = app.rules.generation;
            app.rules.testing = true;
            app.rules.error.clear();
            return Task::perform(
                async move {
                    let matcher = Matcher::new(&table, &rule)?;
                    let subjects: Vec<Subject> = match table.as_str() {
                        "window_rule" => connection
                            .call(&skarn_ipc::request::WindowsParams::default())?
                            .windows
                            .into_iter()
                            .map(Subject::window)
                            .collect(),
                        "layer_rule" => connection
                            .call(&skarn_ipc::request::LayersParams::default())?
                            .layers
                            .into_iter()
                            .map(Subject::layer)
                            .collect(),
                        _ => {
                            let outputs = connection
                                .call(&skarn_ipc::request::OutputsParams::default())?
                                .outputs;
                            outputs
                                .iter()
                                .flat_map(|o| {
                                    schema::PANEL_KINDS
                                        .iter()
                                        .filter(|k| {
                                            !["all", "menus", "popups", "covers"].contains(k)
                                        })
                                        .map(|kind| Subject::panel(kind, &o.name))
                                })
                                .collect()
                        }
                    };
                    Ok(subjects
                        .into_iter()
                        .take(1000)
                        .map(|subject| {
                            let matches = matcher.matches(&subject);
                            (subject.label, matches)
                        })
                        .collect())
                },
                move |result| msg(Edit::Tested(generation, result)),
            );
        }
        Edit::Tested(generation, result) if generation == app.rules.generation => {
            app.rules.testing = false;
            match result {
                Ok(results) => app.rules.results = results,
                Err(error) => app.rules.error = error,
            }
            return Task::none();
        }
        Edit::Tested(..) => return Task::none(),
    }
    if !section_only {
        app.rules.generation += 1;
        app.rules.testing = false;
        app.rules.results.clear();
    }
    Task::none()
}
pub fn view(app: &App) -> Element<'_, Message> {
    let state = &app.rules;
    let mut body=column![crate::style::heading("Effect rules"),crate::style::subtle("Rules run in file order. Every matching rule contributes its values; later values win per field."),pick_list(vec!["window_rule".to_owned(),"layer_rule".into(),"panel_rule".into(),"panel.effects".into()],Some(state.table.clone()),|table|msg(Edit::Table(table)))].spacing(12);
    if app.model.conflicts.contains(&state.table) {
        body=body.push(container(column![text("This ordered rule list changed outside Settings. Choose the complete list to keep."),row![button("Keep my rule list").on_press(msg(Edit::Resolve(true))),button("Use file rule list").on_press(msg(Edit::Resolve(false)))].spacing(8)].spacing(8)).padding(12).style(container::bordered_box));
    }
    if state.table == "panel.effects" {
        body = body
            .push(
                text("Defaults by native panel kind. Specific kinds override their group and all.")
                    .size(13),
            )
            .push(pick_list(
                schema::PANEL_KINDS.to_vec(),
                Some(state.kind.as_str()),
                |kind| msg(Edit::Kind(kind.into())),
            ));
        for target in panel_targets(&state.kind) {
            body = body.push(controls::view(app, target));
        }
    } else {
        body = body.push(
            button("+ Add rule")
                .style(button::secondary)
                .on_press(msg(Edit::Add)),
        );
        for index in 0..rules::count(&app.model.document, &state.table) {
            let path = vec![Segment::Key(state.table.clone()), Segment::Index(index)];
            let description = app
                .model
                .document
                .value(&path)
                .and_then(|item| item.as_table_like())
                .map(|table| {
                    table
                        .iter()
                        .filter(|(key, _)| *key != "exclude")
                        .take(4)
                        .map(|(key, value)| format!("{key} = {}", value.to_string().trim()))
                        .collect::<Vec<_>>()
                        .join(" · ")
                })
                .unwrap_or_default();
            body = body.push(
                container(
                    column![
                        row![
                            button(text(format!("Edit rule {}", index + 1)))
                                .on_press(msg(Edit::Select(index)))
                                .width(Fill),
                            button("↑")
                                .on_press_maybe((index > 0).then(|| msg(Edit::Move(index, true)))),
                            button("↓").on_press_maybe(
                                (index + 1 < rules::count(&app.model.document, &state.table))
                                    .then(|| msg(Edit::Move(index, false)))
                            ),
                            button(text(format!("Remove rule {}", index + 1)))
                                .on_press(msg(Edit::Remove(index)))
                        ]
                        .spacing(6),
                        text(if description.is_empty() {
                            "No values yet".into()
                        } else {
                            description
                        })
                        .size(13)
                    ]
                    .spacing(6),
                )
                .padding(10)
                .style(container::bordered_box),
            );
        }
        if let Some(index) = state
            .selected
            .filter(|index| *index < rules::count(&app.model.document, &state.table))
        {
            body = body.push(text(format!("{} · rule {}", state.table, index + 1)).size(16));
            body = body.push(pick_list(
                vec!["Match".to_owned(), "Exclude".into(), "Effects".into()],
                Some(state.section.clone()),
                |section| msg(Edit::Section(section)),
            ));
            if state.section != "Effects" {
                body=body.push(text("Patterns match the entire value and are case-sensitive. Use .* for any characters and (?i) for case-insensitive matching. A list is any-of; multiple fields are AND. Exclude removes subjects matching all its fields. Reset leaves a field unrestricted.").size(13));
            }
            let names = crate::rule_match::match_keys(&state.table);
            for target in rule_targets(&state.table, index).into_iter().filter(|t| {
                match state.section.as_str() {
                    "Exclude" => t.path.get(2).is_some_and(|p| p == "exclude"),
                    "Match" => t.path.len() == 3 && names.contains(&t.path[2]),
                    _ => t.path.len() == 3 && !names.contains(&t.path[2]),
                }
            }) {
                body = body.push(controls::view(app, target));
            }
            body = body.push(
                button(if state.testing {
                    "Testing…"
                } else {
                    "Test current matches"
                })
                .on_press_maybe((!state.testing).then(|| msg(Edit::Test))),
            );
            body=body.push(text("Uses a fresh snapshot of reported IPC state. Window titles may be truncated and X11 reports its primary type only. Native panel results show potential kind/output pairs.").size(12));
        }
    }
    if !state.error.is_empty() {
        body = body.push(text(&state.error));
    }
    if !state.results.is_empty() {
        body = body.push(text(format!(
            "{} matching / {} inspected",
            state.results.iter().filter(|(_, on)| *on).count(),
            state.results.len()
        )));
    }
    for (label, on) in &state.results {
        body = body.push(
            text(format!(
                "{} {label}",
                if *on { "Matches:" } else { "No match:" }
            ))
            .size(13),
        );
    }
    body.into()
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
            let mut ui = Simulator::with_size(iced::Settings::default(), (1100., 2600.), view(app));
            ui.click(label).unwrap();
            ui.into_messages().collect()
        };
        for message in messages {
            let _ = app.update(message);
        }
    }
    fn target(app: &App, name: &str) -> Target {
        rule_targets(&app.rules.table, app.rules.selected.unwrap())
            .into_iter()
            .find(|t| t.path.len() == 3 && t.path[2] == name)
            .unwrap()
    }
    #[test]
    fn each_rule_page_adds_edits_reorders_and_removes_real_toml_tables() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = app(dir.path());
        for (table, pattern) in [
            ("window_rule", "app_id"),
            ("layer_rule", "namespace"),
            ("panel_rule", "output"),
        ] {
            let _ = app.update(msg(Edit::Table(table.into())));
            click(&mut app, "+ Add rule");
            let t = target(&app, pattern);
            let _ = app.update(Message::Control(controls::Edit::PatternText(
                t.clone(),
                "first".into(),
            )));
            let _ = app.update(Message::Control(controls::Edit::Set(
                target(&app, "opacity"),
                "0.75".into(),
            )));
            click(&mut app, "+ Add rule");
            let _ = app.update(Message::Control(controls::Edit::PatternText(
                target(&app, pattern),
                "second".into(),
            )));
            let _ = app.update(msg(Edit::Move(1, true)));
            let rendered = app.model.document.text();
            let parsed = skarn_settings::document::Document::parse(&rendered).unwrap();
            let path = vec![
                Segment::Key(table.into()),
                Segment::Index(0),
                Segment::Key(pattern.into()),
            ];
            assert_eq!(parsed.value(&path).unwrap().as_str(), Some("second"));
            click(&mut app, "Remove rule 2");
            assert_eq!(rules::count(&app.model.document, table), 1);
        }
        assert!(app.model.document.text().contains("# original header"));
        let _ = app.update(msg(Edit::Table("panel.effects".into())));
        for kind in schema::PANEL_KINDS {
            let _ = app.update(msg(Edit::Kind((*kind).into())));
            let t = panel_targets(kind)
                .into_iter()
                .find(|t| t.path.last().unwrap() == "opacity")
                .unwrap();
            let _ = app.update(Message::Control(controls::Edit::Set(
                t.clone(),
                "0.9".into(),
            )));
            app.model.commit_field(&t.field(), false).unwrap();
            assert_eq!(
                app.model
                    .document
                    .value(&t.field().key_path())
                    .unwrap()
                    .as_float(),
                Some(0.9)
            );
        }
    }
    #[test]
    fn pattern_lists_remain_lists_and_old_tester_results_are_ignored() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = app(dir.path());
        click(&mut app, "+ Add rule");
        let t = target(&app, "app_id");
        let _ = app.update(Message::Control(controls::Edit::PatternText(
            t.clone(),
            "kitty".into(),
        )));
        let _ = app.update(Message::Control(controls::Edit::UseList(t.clone(), true)));
        let _ = app.update(Message::Control(controls::Edit::ListAdd(t.clone())));
        let _ = app.update(Message::Control(controls::Edit::ListSet(
            t.clone(),
            1,
            "foot".into(),
        )));
        commit_selected(&mut app).unwrap();
        assert_eq!(
            app.model
                .document
                .value(&t.field().key_path())
                .unwrap()
                .as_array()
                .unwrap()
                .len(),
            2
        );
        let generation = app.rules.generation;
        let _ = app.update(msg(Edit::Select(0)));
        let _ = app.update(msg(Edit::Tested(
            generation,
            Ok(vec![("old".into(), true)]),
        )));
        assert!(app.rules.results.is_empty());
    }
}
