//! Comment-preserving edits and optimistic file transactions.
//!
//! Paths are structured: a connector or chord containing a dot is one key, not a
//! dotted path. File replacement checks the original bytes again after validation;
//! the validator is supplied by the caller, so pure tests never execute Skarn.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use toml_edit::{DocumentMut, Item, Table, Value};

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Segment {
    Key(String),
    Index(usize),
}

pub type KeyPath = Vec<Segment>;

pub fn key_path(parts: &[&str]) -> KeyPath {
    parts
        .iter()
        .map(|part| Segment::Key((*part).to_owned()))
        .collect()
}

/// Editable value text excludes the source's leading spaces and trailing comment.
pub fn value_text(value: &Value) -> String {
    let mut value = value.clone();
    value.decor_mut().clear();
    value.to_string()
}

pub fn same_value(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::String(a), Value::String(b)) => a.value() == b.value(),
        (Value::Boolean(a), Value::Boolean(b)) => a.value() == b.value(),
        (Value::Integer(a), Value::Integer(b)) => a.value() == b.value(),
        (Value::Float(a), Value::Float(b)) => a.value() == b.value(),
        (Value::Integer(a), Value::Float(b)) => *a.value() as f64 == *b.value(),
        (Value::Float(a), Value::Integer(b)) => *a.value() == *b.value() as f64,
        (Value::Array(a), Value::Array(b)) => {
            a.len() == b.len() && a.iter().zip(b.iter()).all(|(a, b)| same_value(a, b))
        }
        (Value::InlineTable(a), Value::InlineTable(b)) => {
            a.len() == b.len()
                && a.iter()
                    .all(|(key, a)| b.get(key).is_some_and(|b| same_value(a, b)))
        }
        _ => value_text(a) == value_text(b),
    }
}

#[derive(Clone, Debug)]
pub struct Document {
    original: String,
    rendered: String,
    parsed: DocumentMut,
}

impl Document {
    pub fn parse(source: &str) -> Result<Self, String> {
        Ok(Self {
            original: source.into(),
            rendered: source.into(),
            parsed: source
                .parse::<DocumentMut>()
                .map_err(|err| err.to_string())?,
        })
    }

    pub fn text(&self) -> String {
        self.rendered.clone()
    }

    /// Explicit import/reset replaces the draft, while retaining the on-disk base for conflicts.
    pub fn replace_text(&mut self, source: &str) -> Result<(), String> {
        let next = Self::parse(source)?;
        self.parsed = next.parsed;
        self.rendered = next.rendered;
        Ok(())
    }

    /// Locate a parser diagnostic in the original syntax tree, retaining connector names as one
    /// path component. Key spans catch unknown-key diagnostics; value spans catch bad values.
    pub fn path_at(&self, line: usize, column: usize) -> Option<Vec<String>> {
        let source = &self.rendered;
        let offset = source
            .split_inclusive('\n')
            .take(line.saturating_sub(1))
            .map(str::len)
            .sum::<usize>()
            + column.saturating_sub(1);
        let parsed = toml_edit::Document::parse(source.as_str()).ok()?;
        fn find(item: &Item, offset: usize, path: &mut Vec<String>) -> Option<Vec<String>> {
            if let Some(table) = item.as_table_like() {
                for (key, item) in table.iter() {
                    path.push(key.into());
                    if table
                        .key(key)
                        .and_then(|k| k.span())
                        .is_some_and(|s| s.contains(&offset))
                    {
                        return Some(path.clone());
                    }
                    if let Some(found) = find(item, offset, path) {
                        return Some(found);
                    }
                    path.pop();
                }
            } else if let Some(array) = item.as_array_of_tables() {
                for (index, table) in array.iter().enumerate() {
                    path.push(index.to_string());
                    if let Some(found) = find(&Item::Table(table.clone()), offset, path) {
                        return Some(found);
                    }
                    path.pop();
                }
            }
            item.span()
                .filter(|span| span.contains(&offset))
                .map(|_| path.clone())
        }
        find(parsed.as_item(), offset, &mut vec![])
    }

    pub fn original(&self) -> &str {
        &self.original
    }

    pub(crate) fn parsed_item(&self) -> &Item {
        self.parsed.as_item()
    }

    pub fn value(&self, path: &[Segment]) -> Option<&Item> {
        let mut item = self.parsed.as_item();
        for segment in path {
            item = match segment {
                Segment::Key(key) => item.get(key)?,
                Segment::Index(index) => item.get(*index)?,
            };
        }
        Some(item)
    }

    /// None removes the local override. Callers compare against inherited defaults,
    /// not merely built-ins, before deciding a value should be removed.
    pub fn set(&mut self, path: &[Segment], value: Option<Value>) -> Result<(), String> {
        let before = self.parsed.to_string();
        let (leaf, parents) = path.split_last().ok_or("an edit needs a key")?;
        let mut item = self.parsed.as_item_mut();
        for segment in parents {
            item = match segment {
                Segment::Key(key) => {
                    if item.is_none() {
                        let mut table = Table::new();
                        table.set_implicit(true);
                        *item = Item::Table(table);
                    }
                    if item.get(key).is_none() && value.is_none() {
                        return Ok(());
                    }
                    if item.as_table_like().is_none() {
                        return Err("the parent is not a table".into());
                    }
                    &mut item[key.as_str()]
                }
                Segment::Index(index) => item.get_mut(*index).ok_or("rule no longer exists")?,
            };
        }
        let Segment::Key(key) = leaf else {
            return Err("edit a rule's field, not its index".into());
        };
        if item.is_none() {
            if value.is_none() {
                return Ok(());
            }
            *item = Item::Table(Table::new());
        }
        let table = item
            .as_table_like_mut()
            .ok_or("the parent is not a table")?;
        match value {
            Some(mut value) => {
                if let Some(previous) = table.get(key).and_then(Item::as_value) {
                    *value.decor_mut() = previous.decor().clone();
                }
                if let Some(previous) = table.get_mut(key) {
                    *previous = Item::Value(value);
                } else {
                    table.insert(key, Item::Value(value));
                }
            }
            None => {
                // Keep comments attached to the removed key at the following key (or
                // table suffix). Their text is user content even after Reset.
                let comments = table.get(key).map(|old| comments_of(table.key(key), old));
                table.remove(key);
                if let Some(comments) = comments.filter(|s| !s.is_empty()) {
                    if !table.is_empty() {
                        if let Some((mut next, _)) = table.iter_mut().next() {
                            let prefix = next
                                .leaf_decor()
                                .prefix()
                                .and_then(|v| v.as_str())
                                .unwrap_or("")
                                .to_owned();
                            next.leaf_decor_mut()
                                .set_prefix(format!("{comments}{prefix}"));
                        }
                    } else if let Some(table) = item.as_table_mut() {
                        let prefix = table
                            .decor()
                            .prefix()
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_owned();
                        table.decor_mut().set_prefix(format!("{comments}{prefix}"));
                    }
                }
            }
        }
        self.patch_rendered(&before);
        Ok(())
    }

    /// Edit a structured item while retaining source text outside its smallest changed span.
    /// Used for ordered rules and key renames, which cannot be represented as scalar edits.
    pub fn edit_item(
        &mut self,
        path: &[Segment],
        edit: impl FnOnce(&mut Item) -> Result<(), String>,
    ) -> Result<(), String> {
        let old = self.parsed.clone();
        let before = old.to_string();
        let result = (|| {
            let mut item = self.parsed.as_item_mut();
            for segment in path {
                item = match segment {
                    Segment::Key(key) => {
                        if item.is_none() {
                            let mut table = Table::new();
                            table.set_implicit(true);
                            *item = Item::Table(table);
                        }
                        if item.as_table_like().is_none() {
                            return Err("The parent is not a table".into());
                        }
                        &mut item[key.as_str()]
                    }
                    Segment::Index(index) => {
                        item.get_mut(*index).ok_or("The rule no longer exists")?
                    }
                };
            }
            edit(item)
        })();
        if result.is_err() {
            self.parsed = old;
        } else {
            self.patch_rendered(&before);
        }
        result
    }

    /// Replace one semantic unit during a rebase or conflict resolution. Ordered rule arrays
    /// are indivisible across external edits, because numeric indices are not identities.
    pub fn replace_item(&mut self, path: &[Segment], item: Option<Item>) -> Result<(), String> {
        match item {
            None | Some(Item::None) => self.set(path, None),
            Some(Item::Value(value)) => self.set(path, Some(value)),
            Some(mut replacement) => {
                if let Some(array) = replacement.as_array_of_tables_mut() {
                    for table in array.iter_mut() {
                        crate::rules::clear_positions(table);
                    }
                }
                self.edit_item(path, |item| {
                    *item = replacement;
                    Ok(())
                })
            }
        }
    }

    /// A renamed key keeps its position, attached comments and the original value formatting.
    pub fn rename_key(&mut self, parent: &[Segment], old: &str, new: &str) -> Result<(), String> {
        if old == new {
            return Ok(());
        }
        self.edit_item(parent, |item| {
            let table = item
                .as_table_like_mut()
                .ok_or("The binding table no longer exists")?;
            if table.contains_key(new) {
                return Err("The new key already exists".into());
            }
            let entries: Vec<_> = table
                .iter()
                .map(|(name, item)| {
                    let previous = table.key(name).expect("existing key");
                    let mut key = previous.clone();
                    if name == old {
                        key = toml_edit::Key::new(new);
                        *key.leaf_decor_mut() = previous.leaf_decor().clone();
                    }
                    (key, item.clone())
                })
                .collect();
            if !table.contains_key(old) {
                return Err("The original key no longer exists".into());
            }
            table.clear();
            for (key, item) in entries {
                table.entry_format(&key).or_insert(item);
            }
            Ok(())
        })
    }

    /// Descriptions are namespaced comments, keyed by the chord's own spelling. Keeping them
    /// outside bind values allows a default-valued override to disappear without losing its label.
    pub fn descriptions(&self) -> std::collections::BTreeMap<String, String> {
        let mut result = std::collections::BTreeMap::new();
        for line in self.rendered.lines() {
            let Some(note) = line.trim_start().strip_prefix("# skarn-settings: ") else {
                continue;
            };
            if let Ok(parsed) = note.parse::<DocumentMut>() {
                for (key, value) in parsed.iter() {
                    if let Some(label) = value.as_str() {
                        result.insert(key.into(), label.into());
                    }
                }
            }
        }
        result
    }
    pub fn description(&self, path: &[Segment]) -> Option<String> {
        let Segment::Key(key) = path.last()? else {
            return None;
        };
        self.descriptions().remove(key)
    }

    pub fn set_description(&mut self, path: &[Segment], description: &str) -> Result<(), String> {
        let Some(Segment::Key(key)) = path.last() else {
            return Err("A description needs a key".into());
        };
        let mut source = String::new();
        for line in self.rendered.split_inclusive('\n') {
            let ours = line
                .trim_start()
                .strip_prefix("# skarn-settings: ")
                .and_then(|note| note.parse::<DocumentMut>().ok())
                .is_some_and(|table| table.contains_key(key));
            if !ours {
                source.push_str(line);
            }
        }
        let label: String = description
            .chars()
            .map(|ch| if ch.is_control() { ' ' } else { ch })
            .collect();
        if !label.trim().is_empty() {
            let name = Value::from(key.clone());
            let label = Value::from(label.trim());
            let newline = if self.original.contains("\r\n") {
                "\r\n"
            } else {
                "\n"
            };
            source.insert_str(0, &format!("# skarn-settings: {name} = {label}{newline}"));
        }
        self.parsed = source.parse::<DocumentMut>().map_err(|e| e.to_string())?;
        self.rendered = source;
        Ok(())
    }

    /// toml_edit normalizes CRLF while parsing. Apply its smallest changed span to
    /// the original spelling so untouched text, including mixed newlines, survives.
    fn patch_rendered(&mut self, before: &str) {
        let mut after = self.parsed.to_string();
        // A comment-only file is parsed as trailing trivia. Its first setting belongs after
        // that header, not before it; otherwise a preset would visibly move the user's text.
        if !before.is_empty()
            && before
                .lines()
                .all(|line| line.trim().is_empty() || line.trim_start().starts_with('#'))
            && after != before
        {
            if let Some(body) = after.strip_suffix(before) {
                let separator = if before.ends_with('\n') { "" } else { "\n" };
                after = format!("{before}{separator}{body}");
                self.parsed = after
                    .parse()
                    .expect("moving a comment header preserves valid TOML");
            }
        }
        if before == after {
            return;
        }
        let mut prefix = before
            .bytes()
            .zip(after.bytes())
            .take_while(|(a, b)| a == b)
            .count();
        while !before.is_char_boundary(prefix) || !after.is_char_boundary(prefix) {
            prefix -= 1;
        }
        let mut suffix = before[prefix..]
            .bytes()
            .rev()
            .zip(after[prefix..].bytes().rev())
            .take_while(|(a, b)| a == b)
            .count();
        while !before.is_char_boundary(before.len() - suffix)
            || !after.is_char_boundary(after.len() - suffix)
        {
            suffix -= 1;
        }
        let offset = |normalized: usize| {
            let mut seen = 0;
            for (i, byte) in self.rendered.bytes().enumerate() {
                if seen == normalized {
                    return i;
                }
                if byte != b'\r' || self.rendered.as_bytes().get(i + 1) != Some(&b'\n') {
                    seen += 1;
                }
            }
            self.rendered.len()
        };
        let start = offset(prefix);
        let end = offset(before.len() - suffix);
        let changed = &after[prefix..after.len() - suffix];
        let changed = if self.original.contains("\r\n") {
            changed.replace('\n', "\r\n")
        } else {
            changed.to_owned()
        };
        self.rendered.replace_range(start..end, &changed);
    }
}

/// Extract only syntax trivia, never a # inside a string value, when removing a whole rule.
pub(crate) fn item_comments(item: &Item) -> String {
    fn decor(decor: &toml_edit::Decor, out: &mut String) {
        for raw in [decor.prefix(), decor.suffix()].into_iter().flatten() {
            for line in raw.as_str().unwrap_or("").lines() {
                if let Some(index) = line.find('#') {
                    out.push_str(&line[index..]);
                    out.push('\n');
                }
            }
        }
    }
    fn visit_value(value: &Value, out: &mut String) {
        decor(value.decor(), out);
        if let Some(array) = value.as_array() {
            for child in array.iter() {
                visit_value(child, out);
            }
        }
        if let Some(table) = value.as_inline_table() {
            for (key, child) in table.iter() {
                if let Some(key) = table.key(key) {
                    decor(key.leaf_decor(), out);
                }
                visit_value(child, out);
            }
        }
    }
    fn visit(item: &Item, out: &mut String) {
        if let Some(table) = item.as_table() {
            decor(table.decor(), out);
            for (key, child) in table.iter() {
                if let Some(key) = table.key(key) {
                    decor(key.leaf_decor(), out);
                }
                visit(child, out);
            }
        } else if let Some(array) = item.as_array_of_tables() {
            for table in array.iter() {
                visit(&Item::Table(table.clone()), out);
            }
        } else if let Some(v) = item.as_value() {
            visit_value(v, out);
        }
    }
    let mut result = String::new();
    visit(item, &mut result);
    result
}

fn comments_of(key: Option<&toml_edit::Key>, item: &Item) -> String {
    let prefix = key
        .and_then(|k| k.leaf_decor().prefix())
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let suffix = item
        .as_value()
        .and_then(|v| v.decor().suffix())
        .and_then(|v| v.as_str())
        .unwrap_or("");
    [prefix, suffix]
        .into_iter()
        .flat_map(str::lines)
        .filter_map(|line| line.find('#').map(|start| format!("{}\n", &line[start..])))
        .collect()
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Snapshot {
    pub bytes: Vec<u8>,
    pub exists: bool,
    identity: Option<(u64, u64)>,
}

impl Snapshot {
    pub fn read(path: &Path) -> io::Result<Self> {
        match File::open(path) {
            Ok(mut file) => {
                let metadata = file.metadata()?;
                let mut bytes = Vec::new();
                std::io::Read::read_to_end(&mut file, &mut bytes)?;
                Ok(Self {
                    bytes,
                    exists: true,
                    identity: Some((metadata.dev(), metadata.ino())),
                })
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Self {
                bytes: vec![],
                exists: false,
                identity: None,
            }),
            Err(error) => Err(error),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SaveError {
    Conflict,
    Validation(String),
    Io(String),
}

impl std::fmt::Display for SaveError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Conflict => f.write_str("The configuration changed outside Settings"),
            Self::Validation(message) | Self::Io(message) => f.write_str(message),
        }
    }
}
impl std::error::Error for SaveError {}

impl From<io::Error> for SaveError {
    fn from(error: io::Error) -> Self {
        Self::Io(error.to_string())
    }
}

#[derive(Debug)]
pub struct SaveSession {
    path: PathBuf,
    pub base: Snapshot,
    backed_up: bool,
}

#[derive(Clone, Debug)]
pub struct Saved {
    pub report: String,
    pub durability_warning: Option<String>,
}

/// A validated, synced candidate held across the monitor trial. Dropping it cancels the save
/// and releases its cooperative lock; commit rechecks both file identities and exact bytes.
#[derive(Debug)]
pub struct Prepared {
    target: PathBuf,
    source: PathBuf,
    base: Snapshot,
    committed: Snapshot,
    candidate: Temporary,
    _lock: Temporary,
    report: String,
}

impl Prepared {
    pub fn bytes(&self) -> &[u8] {
        &self.committed.bytes
    }
    pub fn report(&self) -> &str {
        &self.report
    }
}

/// Removes only the path this operation created, including during unwinding.
#[derive(Debug)]
struct Temporary(PathBuf);
impl Drop for Temporary {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

fn temporary(parent: &Path, mode: u32) -> io::Result<(File, Temporary)> {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    loop {
        let path = parent.join(format!(
            ".skarn-settings-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(mode)
            .open(&path)
        {
            Ok(file) => return Ok((file, Temporary(path))),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        }
    }
}

impl SaveSession {
    pub fn open(path: PathBuf) -> io::Result<Self> {
        let base = Snapshot::read(&path)?;
        Ok(Self {
            path,
            base,
            backed_up: false,
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Validation sees the exact candidate that will be renamed. A concurrent edit
    /// while it runs is a conflict, even when the editor preserves modification time.
    pub fn save(
        &mut self,
        bytes: &[u8],
        validate: impl FnOnce(&Path) -> Result<String, String>,
    ) -> Result<Saved, SaveError> {
        if bytes == self.base.bytes {
            return Ok(Saved {
                report: String::new(),
                durability_warning: None,
            });
        }
        let prepared = self.prepare(bytes, validate)?;
        self.commit(prepared, || Ok(()))
    }

    pub fn prepare(
        &self,
        bytes: &[u8],
        validate: impl FnOnce(&Path) -> Result<String, String>,
    ) -> Result<Prepared, SaveError> {
        if Snapshot::read(&self.path)? != self.base {
            return Err(SaveError::Conflict);
        }
        let target = if self.path.is_symlink() {
            fs::canonicalize(&self.path)?
        } else {
            self.path.clone()
        };
        let parent = target
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        fs::create_dir_all(parent)?;
        // Create-new is a cooperative cross-process lock. A stale lock is an explicit
        // error, never grounds to steal a writer's lock or overwrite its config.
        let mut lock_name = target.as_os_str().to_owned();
        lock_name.push(".settings-lock");
        let lock_path = PathBuf::from(lock_name);
        let mut lock = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&lock_path)?;
        let _lock = Temporary(lock_path);
        writeln!(lock, "{}", std::process::id())?;
        let mode = fs::metadata(&target)
            .map(|m| m.mode() & 0o777)
            .unwrap_or(0o600);
        let (mut file, candidate) = temporary(parent, mode)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        let metadata = file.metadata()?;
        let committed = Snapshot {
            bytes: bytes.to_vec(),
            exists: true,
            identity: Some((metadata.dev(), metadata.ino())),
        };
        let report = validate(&candidate.0).map_err(SaveError::Validation)?;
        if Snapshot::read(&candidate.0)? != committed
            || Snapshot::read(&self.path)? != self.base
            || (self.path.is_symlink() && fs::canonicalize(&self.path)? != target)
        {
            return Err(SaveError::Conflict);
        }
        Ok(Prepared {
            target,
            source: self.path.clone(),
            base: self.base.clone(),
            committed,
            candidate,
            _lock,
            report,
        })
    }

    /// `permit` runs immediately before rename, after all filesystem checks and backup work.
    /// The GUI uses a connection/deadline guard here; validation never consumes the Keep window.
    pub fn commit(
        &mut self,
        prepared: Prepared,
        permit: impl FnOnce() -> Result<(), String>,
    ) -> Result<Saved, SaveError> {
        let Prepared {
            target,
            source,
            base,
            committed,
            candidate,
            _lock,
            report,
        } = prepared;
        if source != self.path
            || base != self.base
            || Snapshot::read(&candidate.0)? != committed
            || Snapshot::read(&self.path)? != self.base
            || (self.path.is_symlink() && fs::canonicalize(&self.path)? != target)
        {
            return Err(SaveError::Conflict);
        }
        let parent = target
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        if !self.backed_up {
            let (mut backup, backup_temp) = temporary(parent, 0o600)?;
            backup.write_all(&self.base.bytes)?;
            backup.sync_all()?;
            let mut name = target.as_os_str().to_owned();
            name.push(".bak");
            fs::rename(&backup_temp.0, PathBuf::from(name))?;
            File::open(parent)?.sync_all()?;
        }
        if Snapshot::read(&self.path)? != self.base {
            return Err(SaveError::Conflict);
        }
        permit().map_err(SaveError::Validation)?;
        fs::rename(&candidate.0, &target)?;
        self.backed_up = true;
        let durability_warning = File::open(parent)
            .and_then(|dir| dir.sync_all())
            .err()
            .map(|err| err.to_string());
        // Record the inode and bytes we committed, not a later editor's replacement.
        // The watch or the caller's post-save refresh reconciles any subsequent edit.
        self.base = committed;
        Ok(Saved {
            report,
            durability_warning,
        })
    }
}
