//! The global shortcut assignments, `$XDG_CONFIG_HOME/skarn/global-shortcuts.toml` (D34).
//!
//! The user assigns an application's shortcuts once, in Skarn's dialog; afterwards the
//! application binds them without asking. So the portal keeps, per application id and shortcut
//! id, what the shortcut does (`description`, as the application said it), its trigger (Skarn's
//! canonical form, "" when the user left it unassigned: declined, not to be asked again) and how
//! to press it (`trigger_description`, as Skarn describes it, "" while the trigger is not
//! active), so that ListShortcuts needs no round trip to Skarn:
//!
//! ```toml
//! # Written by xdg-desktop-portal-skarn. Triggers use the [binds] chord syntax; "" = unassigned.
//! [apps."com.obsproject.Studio"]
//! "toggle-recording" = { description = "Toggle recording", trigger = "Super+Shift+r", trigger_description = "Super+Shift+R" }
//! "push-to-talk" = { description = "Push to talk", trigger = "", trigger_description = "" }
//! ```
//!
//! The file lives in Skarn's config directory, whose watcher only reacts to `config.toml`. It is
//! written atomically (a temporary file renamed over it, 0600) and read again whenever its
//! modification time, size or inode changed, so that edits by hand are picked up; the portal
//! checks before it reads and before it writes. A file that does not parse, or cannot be read
//! (not UTF-8, larger than a MiB), is not overwritten unseen: the portal keeps what it knew and
//! moves the broken file aside to `global-shortcuts.toml.bad` before it next writes. Reading is
//! lenient: an entry that is not what it should be is skipped, and the rest is kept.

use std::collections::BTreeMap;
use std::io::{ErrorKind, Read, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use crate::paths;

/// The file's name in Skarn's config directory.
pub const FILE_NAME: &str = "global-shortcuts.toml";

/// Where the portal keeps the assignments: [`FILE_NAME`] in Skarn's config directory; none
/// without one.
pub fn default_file() -> Option<PathBuf> {
    paths::config_dir().map(|dir| dir.join(FILE_NAME))
}

/// Bytes read at most: a file this big was not written by the portal.
const MAX_FILE_SIZE: u64 = 1 << 20;

/// The first line of the file.
const HEADER: &str =
    "# Written by xdg-desktop-portal-skarn. Triggers use the [binds] chord syntax; \"\" = unassigned.\n";

/// What is stored for one shortcut of one application.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Entry {
    /// What the shortcut does, as the application described it.
    pub description: String,
    /// Skarn's canonical trigger, "" when unassigned.
    pub trigger: String,
    /// How to press it, as Skarn describes it; "" when unassigned or not active.
    pub trigger_description: String,
}

/// The shortcuts of one application, by shortcut id.
pub type AppShortcuts = BTreeMap<String, Entry>;

/// Every application's shortcuts, by application id ("" for a host application without one).
pub type Assignments = BTreeMap<String, AppShortcuts>;

/// What identifies one version of the file: a change of any of these is an edit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Stamp {
    modified: Option<SystemTime>,
    len: u64,
    inode: u64,
}

/// The store: the assignments as last read or written, and the file they live in.
#[derive(Debug)]
pub struct Store {
    /// None without a config directory: the assignments are then kept for this run only.
    file: Option<PathBuf>,
    assignments: Assignments,
    /// The file as last read or written; `None` when it did not exist (or was never looked at).
    stamp: Option<Stamp>,
    /// Whether the file was looked at yet: nothing is read before the first use.
    loaded: bool,
    /// The file on disk does not parse, or cannot be read: moved aside before the next write.
    broken: bool,
    /// A reading of the file changed the assignments since [`Store::take_reloaded`].
    reloaded: bool,
    /// The last look at the file, or the last write, failed ([`Store::failed`]).
    failed: bool,
}

impl Store {
    /// The store in `file`, not read yet; `None` keeps the assignments in memory only.
    pub fn new(file: Option<PathBuf>) -> Self {
        if file.is_none() {
            tracing::warn!(
                "no config directory (neither XDG_CONFIG_HOME nor HOME): global shortcuts are not remembered"
            );
        }
        Store {
            file,
            assignments: Assignments::new(),
            stamp: None,
            loaded: false,
            broken: false,
            reloaded: false,
            failed: false,
        }
    }

    /// The file, if there is one.
    pub fn file(&self) -> Option<&Path> {
        self.file.as_deref()
    }

    /// Every assignment, as last read or written.
    pub fn assignments(&self) -> &Assignments {
        &self.assignments
    }

    /// Whether the file could not be read (it does not parse, cannot be read or looked at) or
    /// written the last time: the assignments may not be what it holds. The reason was logged.
    pub fn failed(&self) -> bool {
        self.failed
    }

    /// The shortcuts of `app_id`.
    pub fn app(&self, app_id: &str) -> Option<&AppShortcuts> {
        self.assignments.get(app_id)
    }

    /// The entry of shortcut `id` of `app_id`.
    pub fn entry(&self, app_id: &str, id: &str) -> Option<&Entry> {
        self.app(app_id)?.get(id)
    }

    /// Reads the file again if it changed since it was last read or written (or was never
    /// read). Returns whether the assignments changed.
    pub fn reload_if_changed(&mut self) -> bool {
        let Some(file) = &self.file else {
            return false;
        };
        let stamp = match stamp(file) {
            Ok(stamp) => stamp,
            Err(err) => {
                tracing::warn!("cannot look at {}: {err}", file.display());
                self.failed = true;
                return false;
            }
        };
        if self.loaded && stamp == self.stamp {
            return false;
        }
        self.loaded = true;
        self.stamp = stamp;
        let assignments = match read_capped(file) {
            // A file that is gone takes the assignments with it: the user deleted it.
            Ok(None) => {
                self.broken = false;
                Assignments::new()
            }
            Ok(Some(text)) => match parse(&text) {
                Ok(assignments) => {
                    self.broken = false;
                    assignments
                }
                Err(err) => {
                    tracing::warn!(
                        "{} does not parse; keeping the global shortcuts known before: {err}",
                        file.display()
                    );
                    self.broken = true;
                    self.failed = true;
                    return false;
                }
            },
            // Not UTF-8 (an editor saved it as Latin-1), too large or unreadable: the user's
            // edit is kept aside as a file that does not parse is, not written over.
            Err(err) => {
                tracing::warn!(
                    "cannot read {}; keeping the global shortcuts known before: {err}",
                    file.display()
                );
                self.broken = true;
                self.failed = true;
                return false;
            }
        };
        self.failed = false;
        if assignments == self.assignments {
            return false;
        }
        tracing::info!("read the global shortcuts from {}", file.display());
        self.assignments = assignments;
        self.reloaded = true;
        true
    }

    /// Whether a reading of the file changed the assignments since the last call: the grabs
    /// may have to follow.
    pub fn take_reloaded(&mut self) -> bool {
        std::mem::take(&mut self.reloaded)
    }

    /// Reads the file again if it changed, lets `change` change the assignments and writes them
    /// if it says it did. Returns whether they changed.
    pub fn update(&mut self, change: impl FnOnce(&mut Assignments) -> bool) -> bool {
        self.reload_if_changed();
        if !change(&mut self.assignments) {
            return false;
        }
        self.write();
        true
    }

    /// Writes the assignments to the file, moving a broken one aside first.
    fn write(&mut self) {
        let Some(file) = &self.file else {
            return;
        };
        if self.broken {
            let mut aside = file.as_os_str().to_owned();
            aside.push(".bad");
            match std::fs::rename(file, &aside) {
                Ok(()) => tracing::warn!(
                    "moved the broken {} aside to {}",
                    file.display(),
                    Path::new(&aside).display()
                ),
                Err(err) if err.kind() == ErrorKind::NotFound => {}
                Err(err) => tracing::warn!("cannot move the broken {} aside: {err}", file.display()),
            }
            self.broken = false;
        }
        match write_atomically(file, &render(&self.assignments)) {
            Ok(()) => {
                // What was just written is not an edit to read back.
                self.stamp = stamp(file).ok().flatten();
                self.loaded = true;
                self.failed = false;
            }
            Err(err) => {
                tracing::warn!("cannot write {}: {err}", file.display());
                self.failed = true;
            }
        }
    }
}

/// The stamp of `file`; `None` when it does not exist.
fn stamp(file: &Path) -> std::io::Result<Option<Stamp>> {
    match std::fs::metadata(file) {
        Ok(meta) => Ok(Some(Stamp {
            modified: meta.modified().ok(),
            len: meta.len(),
            inode: meta.ino(),
        })),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err),
    }
}

/// Reads `file`, at most [`MAX_FILE_SIZE`] bytes of it; `None` when it does not exist.
fn read_capped(file: &Path) -> std::io::Result<Option<String>> {
    let file = match std::fs::File::open(file) {
        Ok(file) => file,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err),
    };
    let mut bytes = Vec::new();
    file.take(MAX_FILE_SIZE + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_FILE_SIZE {
        return Err(std::io::Error::other(format!(
            "it is larger than {MAX_FILE_SIZE} bytes"
        )));
    }
    String::from_utf8(bytes)
        .map(Some)
        .map_err(|_| std::io::Error::other("it is not UTF-8"))
}

/// The assignments in `text`. Fails only when it is no TOML; entries of the wrong shape are
/// skipped.
pub fn parse(text: &str) -> Result<Assignments, toml::de::Error> {
    let table: toml::Table = toml::from_str(text)?;
    let mut assignments = Assignments::new();
    let Some(apps) = table.get("apps") else {
        return Ok(assignments);
    };
    let Some(apps) = apps.as_table() else {
        tracing::warn!("{FILE_NAME}: `apps` is not a table; ignoring it");
        return Ok(assignments);
    };
    for (app_id, shortcuts) in apps {
        let Some(shortcuts) = shortcuts.as_table() else {
            tracing::warn!(
                app_id,
                "{FILE_NAME}: the application's entry is not a table; ignoring it"
            );
            continue;
        };
        let mut app = AppShortcuts::new();
        for (id, entry) in shortcuts {
            let Some(entry) = entry.as_table() else {
                tracing::warn!(
                    app_id,
                    id,
                    "{FILE_NAME}: the shortcut's entry is not a table; ignoring it"
                );
                continue;
            };
            let text = |key: &str| entry.get(key).and_then(toml::Value::as_str).map(str::to_owned);
            let trigger = text("trigger").unwrap_or_default();
            // A description without a trigger would describe nothing.
            let trigger_description = if trigger.is_empty() {
                String::new()
            } else {
                text("trigger_description").unwrap_or_default()
            };
            app.insert(
                id.clone(),
                Entry {
                    description: text("description").unwrap_or_else(|| id.clone()),
                    trigger,
                    trigger_description,
                },
            );
        }
        assignments.insert(app_id.clone(), app);
    }
    Ok(assignments)
}

/// The file's text for `assignments`: one table per application, one inline table per shortcut.
pub fn render(assignments: &Assignments) -> String {
    let mut text = String::from(HEADER);
    for (app_id, shortcuts) in assignments {
        text.push_str(&format!("\n[apps.{}]\n", quote(app_id)));
        for (id, entry) in shortcuts {
            text.push_str(&format!(
                "{} = {{ description = {}, trigger = {}, trigger_description = {} }}\n",
                quote(id),
                quote(&entry.description),
                quote(&entry.trigger),
                quote(&entry.trigger_description)
            ));
        }
    }
    text
}

/// `text` as a TOML basic string, which also serves as a quoted key: quotes, backslashes and
/// control characters escaped, everything else as it is.
fn quote(text: &str) -> String {
    let mut quoted = String::with_capacity(text.len() + 2);
    quoted.push('"');
    for c in text.chars() {
        match c {
            '"' => quoted.push_str("\\\""),
            '\\' => quoted.push_str("\\\\"),
            '\n' => quoted.push_str("\\n"),
            '\t' => quoted.push_str("\\t"),
            '\r' => quoted.push_str("\\r"),
            c if c.is_control() => quoted.push_str(&format!("\\u{:04X}", c as u32)),
            c => quoted.push(c),
        }
    }
    quoted.push('"');
    quoted
}

/// Replaces `file` with `content` in one step: written next to it, flushed to the disk, then
/// renamed over it, so that a crash leaves the previous assignments or the new ones. A missing
/// directory is created private to the user (0700), the file is readable by the user alone
/// (0600).
fn write_atomically(file: &Path, content: &str) -> std::io::Result<()> {
    let dir = file.parent().ok_or_else(|| std::io::Error::other("no directory"))?;
    std::fs::DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
    let mut name = file.file_name().unwrap_or_default().to_owned();
    name.push(".new");
    let temporary = dir.join(name);
    let mut writer = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&temporary)?;
    writer.write_all(content.as_bytes())?;
    writer.sync_all()?;
    drop(writer);
    std::fs::rename(&temporary, file)
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use super::*;

    fn entry(description: &str, trigger: &str, trigger_description: &str) -> Entry {
        Entry {
            description: description.into(),
            trigger: trigger.into(),
            trigger_description: trigger_description.into(),
        }
    }

    fn obs() -> Assignments {
        let mut obs = AppShortcuts::new();
        obs.insert(
            "toggle-recording".into(),
            entry("Toggle recording", "Super+Shift+r", "Super+Shift+R"),
        );
        obs.insert("push-to-talk".into(), entry("Push to talk", "", ""));
        Assignments::from([("com.obsproject.Studio".into(), obs)])
    }

    #[test]
    fn the_file_reads_back_what_was_written() {
        let mut assignments = obs();
        // A host application without an id, and ids no one would choose.
        let mut odd = AppShortcuts::new();
        odd.insert(
            "quote\" back\\slash\nnewline\ttab \u{7f} ünïcödé".into(),
            entry("line\none \"two\"", "Ctrl+Alt+Return", "Ctrl+Alt+Return"),
        );
        odd.insert(String::new(), entry("", "", ""));
        assignments.insert(String::new(), odd);
        let text = render(&assignments);
        assert!(text.starts_with(HEADER));
        assert_eq!(parse(&text).unwrap(), assignments);
        assert_eq!(parse(HEADER).unwrap(), Assignments::new());
    }

    #[test]
    fn the_file_reads_like_the_design_shows_it() {
        let text = render(&obs());
        assert!(
            text.contains(
                "[apps.\"com.obsproject.Studio\"]\n\"push-to-talk\" = { description = \"Push to talk\", trigger = \"\", \
                 trigger_description = \"\" }\n"
            ),
            "{text}"
        );
    }

    #[test]
    fn entries_of_the_wrong_shape_are_skipped() {
        let text = r#"
            other = 1
            [apps]
            "not.a.table" = 3
            [apps."org.example.App"]
            written = { description = "Written", trigger = "CTRL+ALT+w" }
            bare = { trigger = 7 }
            wrong = "Ctrl+a"
            [apps."org.example.App".sections]
            description = "As a section"
            trigger = ""
            trigger_description = "stray"
        "#;
        let assignments = parse(text).unwrap();
        let app = &assignments["org.example.App"];
        assert_eq!(app["written"], entry("Written", "CTRL+ALT+w", ""));
        // The description defaults to the id, the trigger to unassigned.
        assert_eq!(app["bare"], entry("bare", "", ""));
        assert_eq!(app["sections"], entry("As a section", "", ""));
        assert!(!app.contains_key("wrong"));
        assert!(!assignments.contains_key("not.a.table"));
        assert!(parse("[apps\n").is_err());
    }

    #[test]
    fn writes_are_atomic_and_private() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("skarn").join(FILE_NAME);
        let mut store = Store::new(Some(file.clone()));
        assert!(!store.reload_if_changed(), "no file yet");
        assert!(store.update(|assignments| {
            *assignments = obs();
            true
        }));
        assert_eq!(parse(&std::fs::read_to_string(&file).unwrap()).unwrap(), obs());
        let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&file), 0o600);
        assert_eq!(mode(file.parent().unwrap()), 0o700);
        assert!(!file.with_extension("toml.new").exists(), "no temporary file is left");
        // What the store wrote is not an edit.
        assert!(!store.reload_if_changed());
        assert!(!store.take_reloaded());
        // An update that changes nothing writes nothing.
        std::fs::remove_file(&file).unwrap();
        assert!(!store.update(|_| false));
        assert!(!file.exists());
    }

    #[test]
    fn edits_are_read_when_the_file_changes() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join(FILE_NAME);
        std::fs::write(&file, render(&obs())).unwrap();
        let mut store = Store::new(Some(file.clone()));
        assert!(store.reload_if_changed(), "the first read");
        assert!(store.take_reloaded());
        assert_eq!(
            store
                .entry("com.obsproject.Studio", "push-to-talk")
                .unwrap()
                .description,
            "Push to talk"
        );
        assert!(!store.reload_if_changed());

        // An edit by hand, as an editor saves it: a new file renamed over the old.
        let mut edited = obs();
        edited
            .get_mut("com.obsproject.Studio")
            .unwrap()
            .get_mut("push-to-talk")
            .unwrap()
            .trigger = "Ctrl+Alt+t".into();
        let temporary = dir.path().join("edit");
        std::fs::write(&temporary, render(&edited)).unwrap();
        std::fs::rename(&temporary, &file).unwrap();
        assert!(store.reload_if_changed());
        assert!(store.take_reloaded());
        assert!(!store.take_reloaded());
        assert_eq!(
            store.entry("com.obsproject.Studio", "push-to-talk").unwrap().trigger,
            "Ctrl+Alt+t"
        );

        // An update reads the edit before it changes anything.
        std::fs::write(&temporary, render(&obs())).unwrap();
        std::fs::rename(&temporary, &file).unwrap();
        store.update(|assignments| {
            assignments
                .entry("org.example.App".into())
                .or_default()
                .insert("new".into(), Entry::default());
            true
        });
        let written = parse(&std::fs::read_to_string(&file).unwrap()).unwrap();
        assert_eq!(written["com.obsproject.Studio"]["push-to-talk"].trigger, "");
        assert!(written["org.example.App"].contains_key("new"));

        // Deleting the file forgets everything.
        std::fs::remove_file(&file).unwrap();
        assert!(store.reload_if_changed());
        assert!(store.assignments().is_empty());
    }

    #[test]
    fn a_broken_file_is_kept_aside() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join(FILE_NAME);
        std::fs::write(&file, render(&obs())).unwrap();
        let mut store = Store::new(Some(file.clone()));
        store.reload_if_changed();
        assert!(!store.failed());
        std::fs::write(&file, "[apps\nbroken").unwrap();
        assert!(!store.reload_if_changed(), "what was known stays");
        assert_eq!(store.assignments(), &obs());
        assert!(store.failed(), "the file was not read");
        store.update(|assignments| {
            assignments.clear();
            true
        });
        assert!(!store.failed(), "written again");
        let aside = dir.path().join(format!("{FILE_NAME}.bad"));
        assert_eq!(std::fs::read_to_string(aside).unwrap(), "[apps\nbroken");
        assert_eq!(
            parse(&std::fs::read_to_string(&file).unwrap()).unwrap(),
            Assignments::new()
        );
    }

    /// A file that cannot be read (an edit saved as Latin-1, a file too large) is kept aside
    /// like one that does not parse: the next write does not replace the user's edit with the
    /// assignments known before.
    #[test]
    fn a_file_that_cannot_be_read_is_kept_aside() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join(FILE_NAME);
        let aside = dir.path().join(format!("{FILE_NAME}.bad"));
        let latin1 = b"[apps.\"org.example.App\"]\nrecord = { description = \"Enregistr\xe9\" }\n".to_vec();
        let too_large = vec![b'#'; MAX_FILE_SIZE as usize + 1];
        for edit in [latin1, too_large] {
            std::fs::write(&file, render(&obs())).unwrap();
            let mut store = Store::new(Some(file.clone()));
            store.reload_if_changed();
            std::fs::write(&file, &edit).unwrap();
            assert!(!store.reload_if_changed(), "what was known stays");
            assert_eq!(store.assignments(), &obs());
            assert!(store.failed(), "the file was not read");
            store.update(|assignments| {
                assignments.remove("com.obsproject.Studio");
                true
            });
            assert!(!store.failed(), "written again");
            assert_eq!(std::fs::read(&aside).unwrap(), edit, "the edit is kept");
            assert_eq!(
                parse(&std::fs::read_to_string(&file).unwrap()).unwrap(),
                Assignments::new()
            );
            std::fs::remove_file(&aside).unwrap();
        }
    }

    #[test]
    fn without_a_file_the_store_lives_in_memory() {
        let mut store = Store::new(None);
        assert!(!store.reload_if_changed());
        assert!(store.update(|assignments| {
            *assignments = obs();
            true
        }));
        assert_eq!(store.assignments(), &obs());
        assert_eq!(store.file(), None);
    }
}
