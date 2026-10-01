//! Draft values and navigation. Views never mutate the parsed document directly.

use crate::document::{same_value, value_text, Document, KeyPath, Segment};
use crate::schema::Field;
use std::collections::{BTreeMap, BTreeSet};

#[derive(Clone, Debug)]
pub struct Model {
    pub document: Document,
    pub page: String,
    pub search: String,
    pub drafts: BTreeMap<String, String>,
    draft_paths: BTreeMap<String, KeyPath>,
    pub error: Option<String>,
    pub conflicts: BTreeSet<String>,
    undo: Vec<Document>,
    redo: Vec<Document>,
}

impl Model {
    /// One undoable operation, even when an editor changes several related keys.
    pub fn transaction(
        &mut self,
        edit: impl FnOnce(&mut Document) -> Result<(), String>,
    ) -> Result<(), String> {
        let before = self.document.clone();
        if let Err(error) = edit(&mut self.document) {
            self.document = before;
            return Err(error);
        }
        if before.text() != self.document.text() {
            self.undo.push(before);
            self.redo.clear();
        }
        Ok(())
    }

    pub fn new(source: &str) -> Result<Self, String> {
        Ok(Self {
            document: Document::parse(source)?,
            page: "General".into(),
            search: String::new(),
            drafts: BTreeMap::new(),
            draft_paths: BTreeMap::new(),
            error: None,
            conflicts: BTreeSet::new(),
            undo: vec![],
            redo: vec![],
        })
    }

    pub fn field_text(&self, field: &Field) -> String {
        if let Some(text) = self.drafts.get(&field.id()) {
            return text.clone();
        }
        let path: Vec<_> = field.key_path();
        self.document
            .value(&path)
            .and_then(|item| item.as_value())
            .map(|value| {
                if let Some(text) = value.as_str().filter(|_| {
                    !matches!(
                        field.kind,
                        crate::schema::Kind::Union | crate::schema::Kind::Pattern
                    )
                }) {
                    text.to_owned()
                } else {
                    value_text(value)
                }
            })
            .unwrap_or_else(|| {
                field
                    .default
                    .as_deref()
                    .and_then(|v| v.parse::<toml_edit::Value>().ok())
                    .map(|v| {
                        v.as_str()
                            .filter(|_| {
                                !matches!(
                                    field.kind,
                                    crate::schema::Kind::Union | crate::schema::Kind::Pattern
                                )
                            })
                            .map(str::to_owned)
                            .unwrap_or_else(|| v.to_string())
                    })
                    .unwrap_or_default()
            })
    }

    /// Resolve stored structured draft paths against the same inventory that built the widgets.
    pub fn draft_fields(&self) -> Vec<Field> {
        self.draft_paths
            .iter()
            .filter(|(id, _)| self.drafts.contains_key(*id))
            .filter_map(|(_, path)| {
                crate::schema::fields()
                    .iter()
                    .find(|field| {
                        field.path.len() == path.len()
                            && field.path.iter().zip(path).all(|(a, b)| {
                                a.starts_with('{') || matches!(b, Segment::Key(key) if key == a)
                            })
                    })
                    .map(|template| {
                        let mut field = template.clone();
                        field.path = path
                            .iter()
                            .map(|p| match p {
                                Segment::Key(key) => key.clone(),
                                Segment::Index(index) => index.to_string(),
                            })
                            .collect();
                        field
                    })
            })
            .collect()
    }

    pub fn edit(&mut self, field: &Field, text: String) {
        self.draft_paths.insert(field.id(), field.key_path());
        self.drafts.insert(field.id(), text);
    }

    pub fn commit_field(&mut self, field: &Field, reset: bool) -> Result<(), String> {
        use crate::schema::Kind;
        let text = self.field_text(field);
        let value = if reset || (field.default.is_none() && text.trim().is_empty()) {
            None
        } else {
            let value = match field.kind {
                Kind::String | Kind::Color | Kind::Font | Kind::Path | Kind::Chord | Kind::Enum => {
                    toml_edit::Value::from(text)
                }
                _ => text
                    .parse::<toml_edit::Value>()
                    .map_err(|err| err.to_string())?,
            };
            if let Some(number) = value
                .as_float()
                .or_else(|| value.as_integer().map(|n| n as f64))
            {
                if !number.is_finite()
                    || field.min.is_some_and(|min| number < min)
                    || field.max.is_some_and(|max| number > max)
                {
                    return Err(format!(
                        "Value is outside the allowed range {:?} to {:?}",
                        field.min, field.max
                    ));
                }
            }
            let default = field
                .default
                .as_deref()
                .and_then(|v| v.parse::<toml_edit::Value>().ok());
            if default.as_ref().is_some_and(|v| same_value(v, &value)) {
                None
            } else {
                Some(value)
            }
        };
        let path: Vec<_> = field.key_path();
        let previous = self.document.clone();
        self.document.set(&path, value)?;
        self.undo.push(previous);
        self.redo.clear();
        self.drafts.remove(&field.id());
        self.draft_paths.remove(&field.id());
        Ok(())
    }

    pub fn undo(&mut self) {
        if let Some(previous) = self.undo.pop() {
            self.redo
                .push(std::mem::replace(&mut self.document, previous));
        }
    }

    pub fn redo(&mut self) {
        if let Some(next) = self.redo.pop() {
            self.undo.push(std::mem::replace(&mut self.document, next));
        }
    }

    pub fn dirty(&self) -> bool {
        !self.drafts.is_empty() || self.document.text() != self.document.original()
    }

    /// Rebase intentional edits over an external file. Conflicting local values remain
    /// visible, but saving is blocked until the user chooses which version to keep.
    pub fn rebase(&mut self, source: &str) -> Result<(), String> {
        let base = Document::parse(self.document.original())?;
        let mut incoming = Document::parse(source)?;
        let mut paths = BTreeSet::new();
        fn leaves(item: &toml_edit::Item, path: &mut KeyPath, found: &mut BTreeSet<KeyPath>) {
            if item.as_value().is_some() {
                found.insert(path.clone());
            } else if let Some(table) = item.as_table_like() {
                for (key, item) in table.iter() {
                    path.push(Segment::Key(key.into()));
                    leaves(item, path, found);
                    path.pop();
                }
            } else {
                found.insert(path.clone());
            }
        }
        leaves(base.parsed_item(), &mut vec![], &mut paths);
        leaves(self.document.parsed_item(), &mut vec![], &mut paths);
        paths.extend(
            self.draft_paths
                .iter()
                .filter(|(id, _)| self.drafts.contains_key(*id))
                .map(|(_, path)| path.clone()),
        );
        for field in crate::schema::fields().iter().filter(|f| !f.dynamic()) {
            if self.drafts.contains_key(&field.id()) {
                paths.insert(field.key_path());
            }
        }
        fn equal(a: Option<&toml_edit::Item>, b: Option<&toml_edit::Item>) -> bool {
            match (a, b) {
                (None, None) => true,
                (Some(a), Some(b)) => match (a.as_value(), b.as_value()) {
                    (Some(a), Some(b)) => same_value(a, b),
                    (None, None) => a.to_string() == b.to_string(),
                    _ => false,
                },
                _ => false,
            }
        }
        let paths: BTreeSet<_> = paths
            .into_iter()
            .map(|mut path| {
                if let Some(index) = path.iter().position(|p| matches!(p, Segment::Index(_))) {
                    path.truncate(index);
                }
                path
            })
            .collect();
        for path in paths {
            let id = path
                .iter()
                .map(|p| match p {
                    Segment::Key(k) => k.clone(),
                    Segment::Index(i) => i.to_string(),
                })
                .collect::<Vec<_>>()
                .join(".");
            let local = self.document.value(&path);
            let old = base.value(&path);
            let has_draft = self
                .draft_paths
                .iter()
                .any(|(id, draft)| self.drafts.contains_key(id) && draft.starts_with(&path));
            if equal(local, old) && !has_draft {
                continue;
            }
            if !equal(incoming.value(&path), old) && !equal(incoming.value(&path), local) {
                self.conflicts.insert(id.clone());
            }
            incoming.replace_item(&path, local.cloned())?;
        }
        let old_labels = base.descriptions();
        let local_labels = self.document.descriptions();
        let file_labels = incoming.descriptions();
        let labels: BTreeSet<_> = old_labels.keys().chain(local_labels.keys()).collect();
        for key in labels {
            let old = old_labels.get(key);
            let local = local_labels.get(key);
            let file = file_labels.get(key);
            if old == local {
                continue;
            }
            if file != old && file != local {
                self.conflicts.insert(format!("binds.{key}"));
            }
            incoming.set_description(
                &crate::document::key_path(&["binds", key]),
                local.map(String::as_str).unwrap_or(""),
            )?;
        }
        self.document = incoming;
        self.undo.clear();
        self.redo.clear();
        Ok(())
    }

    pub fn resolve_conflict(&mut self, field: &Field, keep_mine: bool) -> Result<(), String> {
        if !keep_mine {
            let disk = Document::parse(self.document.original())?;
            let path: Vec<_> = field.key_path();
            self.document
                .replace_item(&path, disk.value(&path).cloned())?;
            if field.path.first().is_some_and(|p| p == "binds") {
                self.document
                    .set_description(&path, &disk.description(&path).unwrap_or_default())?;
            }
            let discarded: Vec<_> = self
                .draft_paths
                .iter()
                .filter(|(_, draft)| draft.starts_with(&path))
                .map(|(id, _)| id.clone())
                .collect();
            for id in discarded {
                self.drafts.remove(&id);
                self.draft_paths.remove(&id);
            }
        }
        self.conflicts.remove(&field.id());
        Ok(())
    }
}
