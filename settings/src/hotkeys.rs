//! A unified view of file bindings, built-in defaults, switcher chords and live application
//! shortcuts. Each completed row edit is one document transaction; unfinished form edits have
//! their own undo history and never alter the file behind the user.
use crate::action_catalog::{self, Form};
use skarn_ipc::{
    bind::{BindFlags, BindValue},
    model::{Bind, BindSource},
    Action,
};
use skarn_settings::document::{key_path, Document};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Clone, Debug)]
pub struct Row {
    pub chord: String,
    pub description: String,
    pub value: BindValue,
    pub origin: String,
    pub default: Option<BindValue>,
    pub switcher: Option<String>,
    pub application: Option<String>,
    pub id: String,
}
impl Row {
    pub fn editable(&self) -> bool {
        self.application.is_none()
    }
    pub fn action_name(&self) -> &str {
        if self.application.is_some() {
            return "Application shortcut";
        }
        match &self.value {
            BindValue::Bind { action, .. } => action.name(),
            BindValue::Unbind => "disabled",
        }
    }
    pub fn matches(&self, query: &str) -> bool {
        let query = query.to_lowercase();
        [
            &self.chord,
            &self.description,
            self.action_name(),
            &self.origin,
        ]
        .iter()
        .any(|v| v.to_lowercase().contains(&query))
    }
}

/// xkb names and modifier aliases match the compositor's config grammar. Unknown spellings
/// fail before a rename could overwrite another key. The compositor validates again on Apply.
pub fn canonical(text: &str) -> Result<String, String> {
    use xkbcommon::xkb;
    let text = text.trim();
    if text.contains('\0') {
        return Err("A chord cannot contain NUL".into());
    }
    let (prefix, key) = if let Some(prefix) = text.strip_suffix("++") {
        (prefix, "plus")
    } else if text == "+" {
        ("", "plus")
    } else {
        text.rsplit_once('+').unwrap_or(("", text))
    };
    let mut flags = [false; 4];
    if !prefix.is_empty() {
        for modifier in prefix.split('+') {
            let index = match modifier.trim().to_ascii_lowercase().as_str() {
                "super" | "logo" | "mod4" | "win" => 0,
                "ctrl" | "control" => 1,
                "alt" | "mod1" | "meta" => 2,
                "shift" => 3,
                _ => return Err(format!("Unknown modifier: {modifier}")),
            };
            flags[index] = true;
        }
    }
    let key = key.trim();
    let buttons = [
        "MouseLeft",
        "MouseRight",
        "MouseMiddle",
        "MouseBack",
        "MouseForward",
    ];
    let name = if let Some(button) = buttons.iter().find(|b| b.eq_ignore_ascii_case(key)) {
        if !flags.iter().any(|v| *v) {
            return Err("Mouse chords need a modifier".into());
        }
        button.to_string()
    } else if let Some((trigger, wheel)) = trigger(key) {
        if wheel && !flags.iter().any(|v| *v) {
            return Err("Wheel chords need a modifier".into());
        }
        trigger
    } else {
        let mut sym = xkb::keysym_from_name(key, xkb::KEYSYM_CASE_INSENSITIVE);
        if sym == xkb::Keysym::NoSymbol {
            return Err(format!("Unknown key: {key}"));
        }
        if let Some(ch) = sym.key_char() {
            let mut lower = ch.to_lowercase();
            if let (Some(single), None) = (lower.next(), lower.next()) {
                sym = xkb::Keysym::from_char(single);
            }
        }
        xkb::keysym_get_name(sym)
    };
    let mut parts: Vec<String> = flags
        .into_iter()
        .zip(["Super", "Ctrl", "Alt", "Shift"])
        .filter(|(on, _)| *on)
        .map(|(_, name)| name.to_owned())
        .collect();
    parts.push(name);
    Ok(parts.join("+"))
}

/// A wheel's notch (`WheelUp`) or a swipe of three or four fingers (`Swipe3Left`), as the
/// compositor spells it, and whether it is a wheel's: the chords that are neither keys nor
/// buttons.
fn trigger(key: &str) -> Option<(String, bool)> {
    let lower = key.to_ascii_lowercase();
    let direction = |rest: &str| {
        ["Left", "Right", "Up", "Down"]
            .into_iter()
            .find(|name| name.eq_ignore_ascii_case(rest))
    };
    if let Some(rest) = lower.strip_prefix("wheel") {
        return direction(rest).map(|direction| (format!("Wheel{direction}"), true));
    }
    let rest = lower.strip_prefix("swipe")?;
    let fingers = rest.chars().next().filter(|c| matches!(c, '3' | '4'))?;
    direction(&rest[1..]).map(|direction| (format!("Swipe{fingers}{direction}"), false))
}

fn configured_bool(doc: &Document, table: &str, key: &str, default: bool) -> bool {
    doc.value(&key_path(&[table, key]))
        .and_then(|i| i.as_bool())
        .unwrap_or(default)
}
fn bind_table(doc: &Document) -> BTreeMap<String, BindValue> {
    let Some(table) = doc
        .value(&key_path(&["binds"]))
        .and_then(|i| i.as_table_like())
    else {
        return BTreeMap::new();
    };
    table
        .iter()
        .filter_map(|(chord, item)| {
            let value = item.as_value()?;
            let json =
                action_catalog::parse_toml(&skarn_settings::document::value_text(value)).ok()?;
            Some((chord.into(), BindValue::from_value(json).ok()?))
        })
        .collect()
}
fn describe(value: &BindValue) -> String {
    match value {
        BindValue::Unbind => "Disabled shortcut".into(),
        BindValue::Bind {
            action: Action::Spawn { command, .. },
            ..
        } => match command {
            skarn_ipc::action::Command::Shell(text) => format!("Run {text}"),
            skarn_ipc::action::Command::Argv(args) => format!("Run {}", args.join(" ")),
        },
        BindValue::Bind { action, .. } => action_catalog::spec(action.name()).label.clone(),
    }
}

pub fn rows(doc: &Document, live: &[Bind]) -> Vec<Row> {
    let mut rows = BTreeMap::new();
    if configured_bool(doc, "general", "default_binds", true) {
        for (source, text) in [
            ("Default", include_str!("../data/default-binds.toml")),
            ("Panel default", include_str!("../data/panel-binds.toml")),
        ] {
            if source == "Panel default" && !configured_bool(doc, "general", "panel", true) {
                continue;
            }
            for (chord, value) in bind_table(&Document::parse(text).unwrap()) {
                let key = canonical(&chord).unwrap();
                rows.insert(
                    key.clone(),
                    Row {
                        description: doc
                            .description(&key_path(&["binds", &key]))
                            .unwrap_or_else(|| describe(&value)),
                        chord,
                        default: Some(value.clone()),
                        value,
                        origin: source.into(),
                        switcher: None,
                        application: None,
                        id: key,
                    },
                );
            }
        }
    }
    for (chord, value) in bind_table(doc) {
        let key = canonical(&chord).unwrap_or_else(|_| chord.clone());
        let default = rows.get(&key).map(|r| r.value.clone());
        let description = doc
            .description(&key_path(&["binds", &key]))
            .unwrap_or_else(|| describe(&value));
        rows.insert(
            key.clone(),
            Row {
                chord,
                description,
                value,
                origin: if default.is_some() {
                    "Yours · override"
                } else {
                    "Yours"
                }
                .into(),
                default,
                switcher: None,
                application: None,
                id: key,
            },
        );
    }
    // The compositor always restores an exit binding if the file removed the last one.
    if !rows.values().any(|r| r.action_name() == "exit") {
        let chord = "Super+Shift+E";
        let value = BindValue::from_value("exit".into()).unwrap();
        let id = canonical(chord).unwrap();
        rows.insert(
            id.clone(),
            Row {
                chord: chord.into(),
                description: "Exit Skarn (required fallback)".into(),
                value: value.clone(),
                default: Some(value),
                origin: "Default · required exit".into(),
                switcher: None,
                application: None,
                id,
            },
        );
    }
    let mut ineffective_unbinds = Vec::new();
    if configured_bool(doc, "switcher", "enabled", true) {
        for (key, fallback, direction) in [
            ("forward", "Alt+Tab", "forward"),
            ("backward", "Alt+Shift+Tab", "backward"),
        ] {
            let chord = doc
                .value(&key_path(&["switcher", key]))
                .and_then(|i| i.as_str())
                .unwrap_or(fallback)
                .to_owned();
            let id = canonical(&chord).unwrap_or_else(|_| chord.clone());
            if rows.get(&id).is_some_and(|row| {
                (row.origin.starts_with("Yours") && row.value != BindValue::Unbind)
                    || row.action_name() == "exit"
            }) {
                continue;
            }
            if let Some(row) = rows.get(&id).filter(|row| row.value == BindValue::Unbind) {
                ineffective_unbinds.push(row.clone());
            }
            let action =
                Action::from_value(serde_json::json!({"switch-window": {"direction": direction}}))
                    .unwrap();
            let value = BindValue::Bind {
                action,
                flags: BindFlags {
                    repeat: true,
                    ..Default::default()
                },
            };
            rows.insert(
                id.clone(),
                Row {
                    chord,
                    description: format!("Switch window {direction}"),
                    value,
                    origin: "Switcher".into(),
                    default: None,
                    switcher: Some(key.into()),
                    application: None,
                    id: format!("switcher:{key}"),
                },
            );
        }
    }
    let mut result: Vec<_> = rows.into_values().chain(ineffective_unbinds).collect();
    for bind in live
        .iter()
        .filter(|b| matches!(b.source, BindSource::Client | BindSource::Portal))
    {
        let owner = bind
            .app_id
            .clone()
            .or_else(|| bind.owner.as_ref().and_then(|o| o.program.clone()))
            .unwrap_or_else(|| "Application".into());
        result.push(Row {
            chord: bind.chord.clone(),
            description: bind.description.clone(),
            value: BindValue::Unbind,
            origin: format!("Application · {owner}"),
            default: None,
            switcher: None,
            application: Some(owner),
            id: bind.id.clone(),
        });
    }
    result
}

/// Recheck application shortcuts on Apply, including ones that appeared after row editing.
pub fn application_conflicts(
    doc: &Document,
    live: &[Bind],
    approved: &BTreeSet<String>,
) -> Vec<Row> {
    let before = Document::parse(doc.original())
        .map(|doc| bind_table(&doc))
        .unwrap_or_default();
    let changed: BTreeSet<_> = bind_table(doc)
        .into_iter()
        .filter(|(chord, value)| *value != BindValue::Unbind && before.get(chord) != Some(value))
        .filter_map(|(chord, _)| canonical(&chord).ok())
        .collect();
    rows(doc, live)
        .into_iter()
        .filter(|row| {
            row.application.is_some()
                && !approved.contains(&row.id)
                && canonical(&row.chord).is_ok_and(|chord| changed.contains(&chord))
        })
        .collect()
}

#[derive(Clone, Debug)]
pub struct Draft {
    pub original: Option<Row>,
    pub chord: String,
    pub description: String,
    pub form: Form,
    pub disabled: bool,
}
impl Draft {
    pub fn new(row: Option<Row>) -> Self {
        Self {
            chord: row.as_ref().map(|r| r.chord.clone()).unwrap_or_default(),
            description: row
                .as_ref()
                .map(|r| r.description.clone())
                .unwrap_or_default(),
            form: row
                .as_ref()
                .map(|r| Form::from_bind(&r.value))
                .unwrap_or_else(|| Form::new("spawn")),
            disabled: row.as_ref().is_some_and(|r| r.value == BindValue::Unbind),
            original: row,
        }
    }
    pub fn value(&self) -> Result<BindValue, String> {
        if self.chord.trim().is_empty() && self.original.is_some() {
            return Ok(BindValue::Unbind);
        }
        canonical(&self.chord)?;
        if self.disabled {
            return Ok(BindValue::Unbind);
        }
        let value = self.form.value()?;
        if let BindValue::Bind { action, flags } = &value {
            let mouse = canonical(&self.chord)?
                .rsplit('+')
                .next()
                .is_some_and(|k| k.starts_with("Mouse"));
            if mouse != action.pointer_only() {
                return Err(if mouse {
                    "Mouse chords currently support moving or resizing windows"
                } else {
                    "Interactive move/resize needs a mouse chord"
                }
                .into());
            }
            if mouse && *flags != BindFlags::default() {
                return Err(
                    "Interactive mouse bindings are press-only and have no keyboard flags".into(),
                );
            }
        }
        Ok(value)
    }
    pub fn conflicts(&self, rows: &[Row]) -> Vec<Row> {
        let chord = canonical(&self.chord).ok();
        let mut conflicts: Vec<Row> = rows
            .iter()
            .filter(|row| {
                if let Some(original) = self
                    .original
                    .as_ref()
                    .filter(|old| old.id == row.id && old.application == row.application)
                {
                    return original.value != row.value || original.description != row.description;
                }
                chord.is_some()
                    && canonical(&row.chord).ok() == chord
                    && (row.value != BindValue::Unbind || row.application.is_some())
            })
            .cloned()
            .collect();
        if let Some(original) = self
            .original
            .as_ref()
            .filter(|old| old.origin.starts_with("Yours"))
        {
            if !rows
                .iter()
                .any(|row| row.id == original.id && row.origin.starts_with("Yours"))
            {
                let mut removed = original.clone();
                removed.origin = "Removed outside Settings".into();
                removed.value = BindValue::Unbind;
                conflicts.push(removed);
            }
        }
        conflicts
    }

    pub fn write(&self, doc: &mut Document, replace: bool, rows: &[Row]) -> Result<(), String> {
        let conflicts = self.conflicts(rows);
        if !replace && !conflicts.is_empty() {
            return Err(
                "This shortcut changed or is already assigned. Choose Replace or Cancel.".into(),
            );
        }
        if self.chord.trim().is_empty() {
            let old = self
                .original
                .as_ref()
                .ok_or("Enter a chord for the new shortcut")?;
            if old.switcher.is_some() {
                return Err(
                    "Turn off the switcher on its settings page to disable its chords".into(),
                );
            }
            return doc.set(
                &key_path(&["binds", &old.chord]),
                old.default.as_ref().map(|_| "none".into()),
            );
        }
        let value = self.value()?;
        if let Some(key) = self.original.as_ref().and_then(|r| r.switcher.as_ref()) {
            if conflicts.iter().any(|r| {
                r.application.is_none()
                    && (r.origin.starts_with("Yours") || r.action_name() == "exit")
            }) {
                return Err("A config binding takes precedence over this switcher chord. Edit or remove that binding first.".into());
            }
            let default = if key == "forward" {
                "Alt+Tab"
            } else {
                "Alt+Shift+Tab"
            };
            return doc.set(
                &key_path(&["switcher", key]),
                (canonical(&self.chord)? != canonical(default)?).then(|| self.chord.clone().into()),
            );
        }
        for conflict in conflicts.iter().filter(|r| {
            r.origin.starts_with("Yours")
                && !self
                    .original
                    .as_ref()
                    .is_some_and(|old| old.chord == r.chord)
        }) {
            doc.set(&key_path(&["binds", &conflict.chord]), None)?;
        }
        let original = self
            .original
            .as_ref()
            .filter(|r| r.origin.starts_with("Yours"));
        if let Some(old) = original.filter(|old| old.chord != self.chord) {
            if doc.value(&key_path(&["binds", &old.chord])).is_some() {
                doc.rename_key(&key_path(&["binds"]), &old.chord, &self.chord)?;
            }
        }
        if let Some(old) = &self.original {
            if canonical(&old.chord)? != canonical(&self.chord)? && old.default.is_some() {
                doc.set(&key_path(&["binds", &old.chord]), Some("none".into()))?;
            }
        }
        let default = self
            .original
            .as_ref()
            .filter(|old| canonical(&old.chord).ok() == canonical(&self.chord).ok())
            .and_then(|r| r.default.as_ref());
        let path = key_path(&["binds", &self.chord]);
        if default == Some(&value) {
            doc.set(&path, None)?;
        } else {
            doc.set(&path, Some(action_catalog::bind_toml(&value)?))?;
        }
        if let Some(old) = &self.original {
            if old.chord != self.chord {
                doc.set_description(&key_path(&["binds", &canonical(&old.chord)?]), "")?;
            }
        }
        doc.set_description(
            &key_path(&["binds", &canonical(&self.chord)?]),
            if self.description == describe(&value) {
                ""
            } else {
                &self.description
            },
        )?;
        Ok(())
    }

    pub fn preview(&self) -> Result<String, String> {
        if let Some(key) = self.original.as_ref().and_then(|r| r.switcher.as_ref()) {
            canonical(&self.chord)?;
            return Ok(format!(
                "[switcher]\n{key} = {}",
                toml_edit::Value::from(self.chord.clone())
            ));
        }
        let value = self.value()?;
        let chord = if self.chord.trim().is_empty() {
            let old = self.original.as_ref().ok_or("Enter a chord")?;
            if old.default.is_none() {
                return Ok(format!(
                    "Remove [binds].{}",
                    toml_edit::Value::from(old.chord.clone())
                ));
            }
            &old.chord
        } else {
            &self.chord
        };
        Ok(format!(
            "[binds]\n{} = {}",
            toml_edit::Value::from(chord.clone()),
            action_catalog::bind_toml(&value)?
        ))
    }
}

#[derive(Default)]
pub struct Editor {
    pub draft: Option<Draft>,
    pub filter: String,
    pub action_search: String,
    pub error: String,
    pub conflicts: Vec<Row>,
    pub capture: Option<u64>,
    pub capture_modifiers: String,
    pub approved: BTreeSet<String>,
    undo: Vec<Draft>,
    redo: Vec<Draft>,
    pub next_capture: u64,
}
impl Editor {
    pub fn open(&mut self, row: Option<Row>) {
        self.draft = Some(Draft::new(row));
        self.undo.clear();
        self.redo.clear();
        self.conflicts.clear();
        self.error.clear();
        self.capture = None;
    }
    pub fn edit(&mut self, change: impl FnOnce(&mut Draft)) {
        if let Some(draft) = self.draft.as_mut() {
            self.undo.push(draft.clone());
            self.redo.clear();
            change(draft);
            self.conflicts.clear();
        }
    }
    pub fn undo(&mut self) {
        if let Some(old) = self.undo.pop() {
            if let Some(current) = self.draft.replace(old) {
                self.redo.push(current);
            }
            self.conflicts.clear();
        }
    }
    pub fn redo(&mut self) {
        if let Some(next) = self.redo.pop() {
            if let Some(current) = self.draft.replace(next) {
                self.undo.push(current);
            }
            self.conflicts.clear();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use skarn_settings::model::Model;
    #[test]
    fn clearing_or_rebinding_cannot_silently_replace_an_external_edit() {
        let mut doc = Document::parse("[binds]\n\"Super+T\" = { spawn = \"foot\" }\n").unwrap();
        let original = rows(&doc, &[])
            .into_iter()
            .find(|r| r.id == "Super+t")
            .unwrap();
        let mut draft = Draft::new(Some(original));
        doc.set(
            &key_path(&["binds", "Super+T"]),
            Some("close-window".into()),
        )
        .unwrap();
        draft.chord.clear();
        let all = rows(&doc, &[]);
        assert_eq!(draft.conflicts(&all).len(), 1);
        assert!(draft.write(&mut doc, false, &all).is_err());
        draft.write(&mut doc, true, &all).unwrap();
        draft.chord = "Super+Y".into();
        let all = rows(&doc, &[]);
        assert_eq!(draft.conflicts(&all).len(), 1);
        assert!(draft.write(&mut doc, false, &all).is_err());
        draft.write(&mut doc, true, &all).unwrap();
        assert!(doc.text().contains("Super+Y"));
    }

    #[test]
    fn newly_registered_application_shortcuts_are_rechecked_before_apply() {
        let mut doc = Document::parse("").unwrap();
        doc.set(
            &key_path(&["binds", "Super+T"]),
            Some("close-window".into()),
        )
        .unwrap();
        let live = [Bind {
            id: "portal:new".into(),
            chord: "Logo+t".into(),
            source: BindSource::Portal,
            ..Default::default()
        }];
        assert_eq!(
            application_conflicts(&doc, &live, &BTreeSet::new()).len(),
            1
        );
        assert!(
            application_conflicts(&doc, &live, &BTreeSet::from(["portal:new".into()])).is_empty()
        );
    }
    #[test]
    fn canonical_conflicts_cover_aliases_media_mouse_and_runtime_owners() {
        for (input, expected) in [
            ("logo+CONTROL+shift+L", "Super+Ctrl+Shift+l"),
            ("Super++", "Super+plus"),
            ("XF86AudioRaiseVolume", "XF86AudioRaiseVolume"),
            ("shift+meta+MouseLeft", "Alt+Shift+MouseLeft"),
        ] {
            assert_eq!(canonical(input).unwrap(), expected);
        }
        assert!(canonical("MouseLeft").is_err());
        // A wheel's notch and a swipe are chords too; only the wheel needs a modifier.
        assert_eq!(canonical("ctrl+super+wheelup").unwrap(), "Super+Ctrl+WheelUp");
        assert_eq!(canonical("swipe3left").unwrap(), "Swipe3Left");
        assert_eq!(canonical("Shift+SWIPE4DOWN").unwrap(), "Shift+Swipe4Down");
        assert!(canonical("WheelDown").is_err());
        assert!(canonical("Swipe5Left").is_err());
        assert!(canonical("Caps+L").is_err());
        let doc = Document::parse("[general]\npanel = true\n").unwrap();
        let live = vec![Bind {
            chord: "Super+c".into(),
            id: "client:1".into(),
            source: BindSource::Client,
            ..Default::default()
        }];
        let rows = rows(&doc, &live);
        let mut draft = Draft::new(None);
        draft.chord = "Win+C".into();
        assert_eq!(draft.conflicts(&rows).len(), 2);
        assert!(!rows.iter().find(|r| r.id == "client:1").unwrap().editable());
    }
    #[test]
    fn rebinding_a_default_disables_the_old_chord_and_is_one_undo() {
        let mut model = Model::new("# hand-written header\n[input]\naccel_speed = 0.2\n").unwrap();
        let all = rows(&model.document, &[]);
        let old = all.iter().find(|r| r.id == "Print").unwrap().clone();
        let mut draft = Draft::new(Some(old));
        draft.chord = "Super+T".into();
        draft.description = "My screenshot".into();
        model
            .transaction(|doc| draft.write(doc, false, &all))
            .unwrap();
        assert_eq!(
            model
                .document
                .value(&key_path(&["binds", "Print"]))
                .unwrap()
                .as_str(),
            Some("none")
        );
        assert_eq!(
            model
                .document
                .description(&key_path(&["binds", "Super+t"]))
                .as_deref(),
            Some("My screenshot")
        );
        assert!(model.document.text().contains("# hand-written header"));
        assert!(model.document.text().contains("accel_speed = 0.2"));
        model.undo();
        assert_eq!(model.document.text(), model.document.original());
        model.redo();
        assert!(model.document.text().contains("Super+T"));
    }
    #[test]
    fn conflicts_require_confirmation_and_reset_removes_a_redundant_default() {
        let mut doc =
            Document::parse("[binds]\n# keep note\n\"Super+T\" = { spawn = \"foot\" }\n").unwrap();
        let all = rows(&doc, &[]);
        let old = all.iter().find(|r| r.id == "Super+t").unwrap().clone();
        let mut draft = Draft::new(Some(old));
        draft.chord = "Print".into();
        assert!(draft.write(&mut doc, false, &all).is_err());
        draft.form = Form::new("screenshot");
        draft.write(&mut doc, true, &all).unwrap();
        assert!(doc.text().contains("# keep note"));
        let all = rows(&doc, &[]);
        let row = all.iter().find(|r| r.id == "Print").unwrap().clone();
        let draft = Draft::new(Some(row));
        draft.write(&mut doc, false, &all).unwrap();
        assert!(doc.value(&key_path(&["binds", "Print"])).is_none());
    }
    #[test]
    fn switcher_rebinding_updates_its_setting_and_a_clear_unbinds_an_existing_shortcut() {
        let mut doc = Document::parse("").unwrap();
        let all = rows(&doc, &[]);
        let old = all
            .iter()
            .find(|r| r.switcher.as_deref() == Some("forward"))
            .unwrap()
            .clone();
        let mut draft = Draft::new(Some(old));
        draft.chord = "Super+1".into();
        assert!(!draft.conflicts(&all).is_empty());
        // Super+1 is a default bind; use a free chord here.
        draft.chord = "Super+grave".into();
        draft.write(&mut doc, false, &all).unwrap();
        assert_eq!(
            doc.value(&key_path(&["switcher", "forward"]))
                .unwrap()
                .as_str(),
            Some("Super+grave")
        );
        let all = rows(&doc, &[]);
        let old = all.iter().find(|r| r.id == "Print").unwrap().clone();
        let mut clear = Draft::new(Some(old));
        clear.chord.clear();
        clear.write(&mut doc, false, &all).unwrap();
        assert_eq!(
            doc.value(&key_path(&["binds", "Print"]))
                .unwrap()
                .as_str(),
            Some("none")
        );
    }
}
