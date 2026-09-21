//! What the dialog remembers between requests (04 §12): for each application the folder its
//! last accepted dialog ended in and the size its window was left at, and for every dialog
//! whether hidden files show (04 §11.5) and how the list is sorted.
//!
//! The memory is `file-chooser.json` in `$XDG_STATE_HOME/skarn` (`~/.local/state/skarn`
//! without it), next to Skarn's logs:
//!
//! ```json
//! { "version": 1,
//!   "global": { "show_hidden": false, "sort": { "column": "name", "descending": false }, "size": [960, 640] },
//!   "apps": { "org.mozilla.firefox": { "last_folder": "/home/u/Downloads", "size": [1100, 700], "last_used": 1789999999 } } }
//! ```
//!
//! Every request runs a dialog of its own, so two can end at the same moment, and each writes
//! the whole file. A dialog therefore merges its part in under an exclusive `flock` on
//! `file-chooser.lock`: it reads the file as it is then, changes its application's entry and
//! the shared settings, writes the result beside the file and renames it over. No dialog undoes
//! another's update, and a reader, which takes no lock, sees the old file or the new one, never
//! part of one. The lock is a file of its own because the rename replaces the data file.
//!
//! Nothing here is precious: the dialog waits at most 200 ms for the lock and then writes
//! nothing, and a missing, damaged or foreign file reads as empty and is replaced by the next
//! write. The file keeps the [`MAX_APPS`] applications used last.

use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rustix::fs::FlockOperation;
use rustix::io::Errno;
use serde::{Deserialize, Serialize};
use skarn_file_chooser::ipc::{FsPath, Request};
use tracing::{debug, warn};

use crate::model::sort::SortOrder;

/// The memory's file name in the state directory.
pub const FILE_NAME: &str = "file-chooser.json";

/// The lock serialising the writers.
const LOCK_FILE_NAME: &str = "file-chooser.lock";

/// What a writer writes before renaming it over [`FILE_NAME`]. Only the holder of the lock
/// writes it, so one name does.
const TEMPORARY_FILE_NAME: &str = "file-chooser.json.tmp";

/// The file format's version. A file of another version reads as empty.
const VERSION: u32 = 1;

/// The most applications remembered; the one used longest ago goes first.
pub const MAX_APPS: usize = 64;

/// How long a dialog that has answered waits for another to finish writing (04 §4.5).
const LOCK_TIMEOUT: Duration = Duration::from_millis(200);

/// How often the lock is tried meanwhile.
const LOCK_POLL: Duration = Duration::from_millis(5);

/// Bytes read at most. The file is a few kilobytes; a larger one is not ours and reads as
/// damaged.
const MAX_FILE_SIZE: u64 = 1 << 20;

/// The longest application key kept, in bytes. Frontend app ids are D-Bus names of at most 255
/// bytes, but a parent window's app id is whatever its client set.
const MAX_KEY_LEN: usize = 255;

/// The smallest window size remembered, the dialog's minimum size (04 §8.1).
pub const MIN_SIZE: WindowSize = WindowSize {
    width: 620,
    height: 420,
};

/// The largest window size remembered (04 §8.1).
pub const MAX_SIZE: WindowSize = WindowSize {
    width: 4096,
    height: 4096,
};

/// A window size in logical pixels; a `[width, height]` array in the file.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(from = "[u32; 2]", into = "[u32; 2]")]
pub struct WindowSize {
    pub width: u32,
    pub height: u32,
}

impl WindowSize {
    /// The size within [`MIN_SIZE`] and [`MAX_SIZE`].
    pub fn clamped(self) -> WindowSize {
        WindowSize {
            width: self.width.clamp(MIN_SIZE.width, MAX_SIZE.width),
            height: self.height.clamp(MIN_SIZE.height, MAX_SIZE.height),
        }
    }
}

impl From<[u32; 2]> for WindowSize {
    fn from([width, height]: [u32; 2]) -> WindowSize {
        WindowSize { width, height }
    }
}

impl From<WindowSize> for [u32; 2] {
    fn from(size: WindowSize) -> [u32; 2] {
        [size.width, size.height]
    }
}

/// What a dialog starts from, and what it leaves behind when it ends.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct AppMemory {
    /// The folder the application's last accepted dialog ended in (the dialog checks that it
    /// still is one). Saved, `None` keeps the folder remembered: a cancelled dialog leaves it.
    pub last_folder: Option<PathBuf>,
    /// The window size: the application's own, else the last size of any dialog, within
    /// [`MIN_SIZE`] and [`MAX_SIZE`]; `None` when nothing is remembered. Saved, `None` keeps
    /// what is remembered.
    pub size: Option<WindowSize>,
    /// Whether hidden files show, in every dialog.
    pub show_hidden: bool,
    /// How the list is sorted, in every dialog.
    pub sort: SortOrder,
}

/// The key of the requesting application's memory: its app id, else the app id of the window
/// the dialog belongs to (an unsandboxed application has no app id of its own), else `""`,
/// which all such applications share (04 §9.1).
pub fn app_key(request: &Request) -> &str {
    let key = if request.app_id.is_empty() {
        request.context.parent_app_id.as_deref().unwrap_or("")
    } else {
        &request.app_id
    };
    let mut len = key.len().min(MAX_KEY_LEN);
    while !key.is_char_boundary(len) {
        len -= 1;
    }
    &key[..len]
}

/// The memory in one directory.
#[derive(Clone, Debug)]
pub struct StateStore {
    dir: PathBuf,
    lock_timeout: Duration,
}

impl StateStore {
    /// The store in Skarn's state directory, `$XDG_STATE_HOME/skarn` (when absolute, as the
    /// base directory specification has it) or `~/.local/state/skarn`; `None` without either.
    pub fn open() -> Option<StateStore> {
        dirs::state_dir().map(|dir| StateStore::in_dir(dir.join("skarn")))
    }

    /// The store in `dir`, which the first save creates.
    pub fn in_dir(dir: impl Into<PathBuf>) -> StateStore {
        StateStore {
            dir: dir.into(),
            lock_timeout: LOCK_TIMEOUT,
        }
    }

    /// The directory the store keeps its files in.
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// What the application `key` ([`app_key`]) left behind, and the shared settings. Reads
    /// without the lock: a writer replaces the file in one step.
    pub fn load(&self, key: &str) -> AppMemory {
        self.read().memory(key)
    }

    /// Merges `memory` into the store as the application `key`'s, now its most recent use, and
    /// the shared settings. Fails when the lock stays taken for 200 ms or the file cannot be
    /// written; the caller logs it at warn level and carries on.
    pub fn save(&self, key: &str, memory: &AppMemory) -> io::Result<()> {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |since| since.as_secs());
        self.save_at(key, memory, now)
    }

    /// [`StateStore::save`] at the time `now`, in seconds since the epoch.
    fn save_at(&self, key: &str, memory: &AppMemory, now: u64) -> io::Result<()> {
        // Skarn's logs are there already; if not, the paths the file names are the user's
        // business alone.
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&self.dir)?;
        let _lock = self.lock()?;
        let mut state = self.read();
        state.remember(key, memory, now);
        let json = serde_json::to_vec_pretty(&state).map_err(io::Error::other)?;
        self.replace(&json)
    }

    /// Takes the writers' lock, polling it for up to the lock timeout; closing the file
    /// returned releases it.
    fn lock(&self) -> io::Result<File> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .open(self.dir.join(LOCK_FILE_NAME))?;
        let deadline = Instant::now() + self.lock_timeout;
        loop {
            match rustix::fs::flock(&file, FlockOperation::NonBlockingLockExclusive) {
                Ok(()) => return Ok(file),
                Err(Errno::INTR) => {}
                Err(Errno::WOULDBLOCK) if Instant::now() < deadline => thread::sleep(LOCK_POLL),
                Err(Errno::WOULDBLOCK) => {
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        format!(
                            "another dialog held {LOCK_FILE_NAME} for {:?}",
                            self.lock_timeout
                        ),
                    ))
                }
                Err(err) => return Err(err.into()),
            }
        }
    }

    /// Replaces the file with `contents` in one step: written beside it and synced, then
    /// renamed over it, so that a crash in between leaves the previous file whole. Readable by
    /// the user alone: the folders tell where the user keeps what.
    fn replace(&self, contents: &[u8]) -> io::Result<()> {
        let temporary = self.dir.join(TEMPORARY_FILE_NAME);
        let mut file = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&temporary)?;
        file.write_all(contents)?;
        file.sync_all()?;
        drop(file);
        fs::rename(&temporary, self.dir.join(FILE_NAME))
    }

    /// The file's contents; empty when there is no file or it is unreadable, damaged or of
    /// another version.
    fn read(&self) -> StateFile {
        let path = self.dir.join(FILE_NAME);
        let mut bytes = Vec::new();
        let read =
            File::open(&path).and_then(|file| file.take(MAX_FILE_SIZE).read_to_end(&mut bytes));
        match read {
            Ok(_) => {}
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                debug!(path = %path.display(), "nothing remembered yet");
                return StateFile::default();
            }
            Err(err) => {
                warn!(path = %path.display(), "cannot read what the dialog remembers: {err}");
                return StateFile::default();
            }
        }
        StateFile::parse(&bytes).unwrap_or_else(|reason| {
            warn!(path = %path.display(), "{reason}; starting afresh");
            StateFile::default()
        })
    }
}

/// The file.
#[derive(Debug, PartialEq, Serialize, Deserialize)]
struct StateFile {
    version: u32,
    #[serde(default)]
    global: Global,
    #[serde(default)]
    apps: BTreeMap<String, AppEntry>,
}

/// The settings every dialog shares.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
struct Global {
    show_hidden: bool,
    sort: SortOrder,
    /// The last size of any dialog, for an application without one of its own.
    #[serde(skip_serializing_if = "Option::is_none")]
    size: Option<WindowSize>,
}

/// What one application's dialogs left behind.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
struct AppEntry {
    #[serde(skip_serializing_if = "Option::is_none")]
    last_folder: Option<FsPath>,
    #[serde(skip_serializing_if = "Option::is_none")]
    size: Option<WindowSize>,
    /// When a dialog of the application last ended, in seconds since the epoch.
    last_used: u64,
}

impl Default for StateFile {
    fn default() -> StateFile {
        StateFile {
            version: VERSION,
            global: Global::default(),
            apps: BTreeMap::new(),
        }
    }
}

impl StateFile {
    /// The file `bytes`, made sane, or why it is not one.
    fn parse(bytes: &[u8]) -> Result<StateFile, String> {
        /// The version alone, to tell a file of another version from a damaged one.
        #[derive(Deserialize)]
        struct Header {
            version: Option<u64>,
        }
        let header: Header = serde_json::from_slice(bytes)
            .map_err(|err| format!("the remembered state is damaged ({err})"))?;
        if header.version != Some(u64::from(VERSION)) {
            return Err(match header.version {
                Some(version) => {
                    format!("the remembered state has version {version}, not {VERSION}")
                }
                None => "the remembered state has no version".into(),
            });
        }
        let mut state: StateFile = serde_json::from_slice(bytes)
            .map_err(|err| format!("the remembered state is damaged ({err})"))?;
        // Written by hand, or by a later chooser with other bounds.
        state.global.size = state.global.size.map(WindowSize::clamped);
        for app in state.apps.values_mut() {
            app.size = app.size.map(WindowSize::clamped);
            if app
                .last_folder
                .as_ref()
                .is_some_and(|folder| !folder.as_path().is_absolute())
            {
                app.last_folder = None;
            }
        }
        state.evict(None);
        Ok(state)
    }

    /// What the application `key` left behind, and the shared settings.
    fn memory(&self, key: &str) -> AppMemory {
        let app = self.apps.get(key);
        AppMemory {
            last_folder: app
                .and_then(|app| app.last_folder.as_ref())
                .map(|folder| folder.as_path().to_path_buf()),
            size: app.and_then(|app| app.size).or(self.global.size),
            show_hidden: self.global.show_hidden,
            sort: self.global.sort,
        }
    }

    /// Takes in `memory` as what the application `key` left behind at `now`.
    fn remember(&mut self, key: &str, memory: &AppMemory, now: u64) {
        self.global.show_hidden = memory.show_hidden;
        self.global.sort = memory.sort;
        let size = memory.size.map(WindowSize::clamped);
        if size.is_some() {
            self.global.size = size;
        }
        let app = self.apps.entry(key.to_owned()).or_default();
        if let Some(folder) = memory
            .last_folder
            .as_deref()
            .filter(|folder| folder.is_absolute())
        {
            app.last_folder = Some(FsPath::from_bytes(folder.as_os_str().as_bytes().to_vec()));
        }
        if size.is_some() {
            app.size = size;
        }
        app.last_used = now;
        self.evict(Some(key));
    }

    /// Forgets the applications used longest ago until [`MAX_APPS`] are left, never `keep`
    /// (the one just used, even should the clock have gone back). Of two used in the same
    /// second, the one first in key order goes first, so the choice does not depend on the
    /// file's order.
    fn evict(&mut self, keep: Option<&str>) {
        while self.apps.len() > MAX_APPS {
            let oldest = self
                .apps
                .iter()
                .filter(|(key, _)| Some(key.as_str()) != keep)
                .min_by_key(|(key, app)| (app.last_used, key.as_str()))
                .map(|(key, _)| key.clone());
            let Some(oldest) = oldest else {
                break;
            };
            self.apps.remove(&oldest);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::ffi::OsStr;
    use std::os::unix::fs::PermissionsExt;
    use std::sync::{Arc, Barrier};

    use crate::model::sort::SortColumn;

    fn memory(folder: &str, size: [u32; 2]) -> AppMemory {
        AppMemory {
            last_folder: Some(folder.into()),
            size: Some(size.into()),
            ..AppMemory::default()
        }
    }

    fn file_json(store: &StateStore) -> serde_json::Value {
        serde_json::from_slice(&fs::read(store.dir().join(FILE_NAME)).unwrap()).unwrap()
    }

    #[test]
    fn a_saved_memory_loads_again() {
        let dir = tempfile::tempdir().unwrap();
        let store = StateStore::in_dir(dir.path().join("skarn"));
        assert_eq!(store.load("org.gnome.Loupe"), AppMemory::default());

        // A folder whose name is not UTF-8 keeps its bytes.
        let odd = PathBuf::from(OsStr::from_bytes(b"/mnt/HDD/caf\xe9"));
        let saved = AppMemory {
            last_folder: Some(odd.clone()),
            size: Some([1100, 700].into()),
            show_hidden: true,
            sort: SortOrder {
                column: SortColumn::Modified,
                descending: true,
            },
        };
        store.save("org.gnome.Loupe", &saved).unwrap();
        assert_eq!(store.load("org.gnome.Loupe"), saved);

        let json = file_json(&store);
        assert_eq!(json["version"], 1);
        assert_eq!(json["global"]["show_hidden"], true);
        assert_eq!(json["global"]["sort"]["column"], "modified");
        assert_eq!(json["global"]["size"], serde_json::json!([1100, 700]));
        let app = &json["apps"]["org.gnome.Loupe"];
        assert_eq!(
            app["last_folder"].as_array().unwrap().len(),
            odd.as_os_str().len()
        );
        assert_eq!(app["size"], serde_json::json!([1100, 700]));
        assert!(app["last_used"].as_u64().unwrap() > 1_700_000_000);
    }

    #[test]
    fn other_applications_share_the_settings_and_the_last_size() {
        let dir = tempfile::tempdir().unwrap();
        let store = StateStore::in_dir(dir.path());
        let mut first = memory("/home/u/Downloads", [1000, 700]);
        first.show_hidden = true;
        store.save_at("org.mozilla.firefox", &first, 10).unwrap();
        assert_eq!(
            store.load("org.gimp.GIMP"),
            AppMemory {
                last_folder: None,
                size: Some([1000, 700].into()),
                show_hidden: true,
                sort: SortOrder::default(),
            }
        );

        // Another application's size becomes the shared one, but not Firefox's own.
        store
            .save_at("org.gimp.GIMP", &memory("/home/u/Pictures", [800, 600]), 11)
            .unwrap();
        assert_eq!(store.load("").size, Some([800, 600].into()));
        let firefox = store.load("org.mozilla.firefox");
        assert_eq!(firefox.size, Some([1000, 700].into()));
        assert_eq!(firefox.last_folder, Some("/home/u/Downloads".into()));
        // The shared settings are whatever the last dialog left.
        assert!(!firefox.show_hidden);
    }

    #[test]
    fn a_cancelled_dialog_keeps_the_folder() {
        let dir = tempfile::tempdir().unwrap();
        let store = StateStore::in_dir(dir.path());
        store
            .save_at("app", &memory("/home/u/Music", [900, 600]), 1)
            .unwrap();
        store.save_at("app", &AppMemory::default(), 2).unwrap();
        let loaded = store.load("app");
        assert_eq!(loaded.last_folder, Some("/home/u/Music".into()));
        assert_eq!(loaded.size, Some([900, 600].into()));
        // A relative folder is no place to start from.
        store
            .save_at("app", &memory("Music", [900, 600]), 3)
            .unwrap();
        assert_eq!(store.load("app").last_folder, Some("/home/u/Music".into()));
    }

    #[test]
    fn sizes_are_kept_within_bounds() {
        let dir = tempfile::tempdir().unwrap();
        let store = StateStore::in_dir(dir.path());
        store.save_at("small", &memory("/", [10, 0]), 1).unwrap();
        assert_eq!(store.load("small").size, Some(MIN_SIZE));
        store
            .save_at("large", &memory("/", [9000, 5000]), 2)
            .unwrap();
        assert_eq!(store.load("large").size, Some(MAX_SIZE));

        // Also when the file says otherwise.
        fs::write(
            store.dir().join(FILE_NAME),
            r#"{"version":1,"global":{"size":[1,99999]},"apps":{"a":{"size":[700,500],"last_folder":"rel"}}}"#,
        )
        .unwrap();
        assert_eq!(
            store.load("b").size,
            Some(WindowSize {
                width: MIN_SIZE.width,
                height: MAX_SIZE.height
            })
        );
        assert_eq!(store.load("a").size, Some([700, 500].into()));
        assert_eq!(store.load("a").last_folder, None);
    }

    #[test]
    fn the_applications_used_longest_ago_are_forgotten() {
        let dir = tempfile::tempdir().unwrap();
        let store = StateStore::in_dir(dir.path());
        let used = memory("/home/u", [900, 600]);
        for i in 0..MAX_APPS as u64 {
            store
                .save_at(&format!("app.{i:02}"), &used, 100 + i)
                .unwrap();
        }
        // app.00 is used again, so app.01 is now the one used longest ago.
        store.save_at("app.00", &used, 500).unwrap();
        store.save_at("app.new", &used, 501).unwrap();

        let json = file_json(&store);
        let apps = json["apps"].as_object().unwrap();
        assert_eq!(apps.len(), MAX_APPS);
        assert!(apps.contains_key("app.00"));
        assert!(!apps.contains_key("app.01"));
        assert!(apps.contains_key("app.02") && apps.contains_key("app.new"));
        assert_eq!(store.load("app.01").last_folder, None);

        // The one just used stays even when the clock went back.
        store.save_at("app.late", &used, 5).unwrap();
        let json = file_json(&store);
        let apps = json["apps"].as_object().unwrap();
        assert_eq!(apps.len(), MAX_APPS);
        assert!(apps.contains_key("app.late") && !apps.contains_key("app.02"));
    }

    #[test]
    fn a_long_file_is_cut_to_the_applications_used_last() {
        let mut state = StateFile::default();
        for i in 0..100 {
            state.apps.insert(
                format!("app.{i:03}"),
                AppEntry {
                    last_used: 1000 - i,
                    ..AppEntry::default()
                },
            );
        }
        let state = StateFile::parse(&serde_json::to_vec(&state).unwrap()).unwrap();
        assert_eq!(state.apps.len(), MAX_APPS);
        assert!(state.apps.contains_key("app.000") && state.apps.contains_key("app.063"));
        assert!(!state.apps.contains_key("app.064"));
    }

    #[test]
    fn a_damaged_file_reads_as_empty_and_is_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let store = StateStore::in_dir(dir.path());
        let settled = memory("/home/u/Documents", [900, 600]);
        for contents in [
            &b"{\"version\":1,\"global\":{\"show_hidden\":tr"[..],
            b"\0\xff\xfe garbage",
            b"",
            b"[1, 2, 3]",
            b"{\"version\":1,\"apps\":{\"app\":{\"size\":\"big\"}}}",
            b"{\"version\":1,\"global\":{\"sort\":{\"column\":\"colour\"}}}",
            b"{\"version\":2,\"apps\":{}}",
            b"{\"apps\":{}}",
        ] {
            let name = String::from_utf8_lossy(contents);
            fs::write(store.dir().join(FILE_NAME), contents).unwrap();
            assert_eq!(store.load("app"), AppMemory::default(), "{name}");
            store.save_at("app", &settled, 1).unwrap();
            assert_eq!(store.load("app"), settled, "{name}");
        }

        // A file larger than any the store writes is not one of its files.
        let mut outsized = br#"{"version":1,"apps":{"app":{"last_used":1}},"pad":""#.to_vec();
        outsized.resize(MAX_FILE_SIZE as usize + 10, b' ');
        outsized.extend_from_slice(b"\"}");
        fs::write(store.dir().join(FILE_NAME), outsized).unwrap();
        assert_eq!(store.load("app"), AppMemory::default());
    }

    #[test]
    fn unknown_fields_are_ignored() {
        let state = StateFile::parse(
            br#"{"version":1,"future":true,"global":{"show_hidden":true,"zoom":2},
                 "apps":{"a":{"last_folder":"/x","pinned":[1]}}}"#,
        )
        .unwrap();
        assert!(state.global.show_hidden);
        assert_eq!(state.memory("a").last_folder, Some("/x".into()));
    }

    #[test]
    fn concurrent_writers_lose_no_update() {
        const WRITES: usize = 30;
        let dir = tempfile::tempdir().unwrap();
        let barrier = Arc::new(Barrier::new(2));
        let writers: Vec<_> = ["a", "b"]
            .into_iter()
            .map(|writer| {
                // A lock timeout long enough that only a lost update can fail the test, not a
                // slow disk.
                let store = StateStore {
                    lock_timeout: Duration::from_secs(60),
                    ..StateStore::in_dir(dir.path())
                };
                let barrier = Arc::clone(&barrier);
                thread::spawn(move || {
                    barrier.wait();
                    for i in 0..WRITES {
                        let folder = format!("/home/u/{writer}/{i}");
                        let key = format!("{writer}.{i}");
                        store
                            .save_at(&key, &memory(&folder, [900, 600]), 1)
                            .unwrap();
                    }
                })
            })
            .collect();
        for writer in writers {
            writer.join().unwrap();
        }

        let store = StateStore::in_dir(dir.path());
        for writer in ["a", "b"] {
            for i in 0..WRITES {
                let folder = PathBuf::from(format!("/home/u/{writer}/{i}"));
                assert_eq!(
                    store.load(&format!("{writer}.{i}")).last_folder,
                    Some(folder)
                );
            }
        }
        assert!(!store.dir().join(TEMPORARY_FILE_NAME).exists());
    }

    #[test]
    fn a_held_lock_times_out_without_writing() {
        let dir = tempfile::tempdir().unwrap();
        let store = StateStore {
            lock_timeout: Duration::from_millis(50),
            ..StateStore::in_dir(dir.path())
        };
        store
            .save_at("app", &memory("/before", [900, 600]), 1)
            .unwrap();

        let holder = StateStore::in_dir(dir.path()).lock().unwrap();
        let start = Instant::now();
        let err = store
            .save_at("app", &memory("/after", [900, 600]), 2)
            .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::TimedOut);
        assert!(start.elapsed() >= Duration::from_millis(50));
        assert_eq!(store.load("app").last_folder, Some("/before".into()));

        drop(holder);
        store
            .save_at("app", &memory("/after", [900, 600]), 3)
            .unwrap();
        assert_eq!(store.load("app").last_folder, Some("/after".into()));
    }

    #[test]
    fn the_files_are_private() {
        let dir = tempfile::tempdir().unwrap();
        let store = StateStore::in_dir(dir.path().join("state/skarn"));
        store
            .save_at("app", &memory("/home/u", [900, 600]), 1)
            .unwrap();
        let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(store.dir()), 0o700);
        assert_eq!(mode(&store.dir().join(FILE_NAME)), 0o600);
        assert_eq!(mode(&store.dir().join(LOCK_FILE_NAME)), 0o600);
    }

    #[test]
    fn app_keys() {
        let mut request = Request::new(skarn_file_chooser::ipc::RequestKind::OpenFile);
        assert_eq!(app_key(&request), "");
        request.context.parent_app_id = Some("firefox".into());
        assert_eq!(app_key(&request), "firefox");
        request.app_id = "org.mozilla.firefox".into();
        assert_eq!(app_key(&request), "org.mozilla.firefox");

        request.app_id = "é".repeat(200);
        assert_eq!(app_key(&request), "é".repeat(127));
    }

    /// Makes [`xdg_state_home_child`] use the store.
    const STATE_CHILD: &str = "SKARN_FILE_CHOOSER_TEST_STATE_CHILD";

    /// [`StateStore::open`] keeps the memory in `$XDG_STATE_HOME/skarn`, in a child process:
    /// this test binary run again on [`xdg_state_home_child`] alone, whose environment names a
    /// temporary directory (setting variables in this process would race the other tests).
    #[test]
    fn the_store_is_in_xdg_state_home() {
        let state_home = tempfile::tempdir().unwrap();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "state_store::tests::xdg_state_home_child",
                "--exact",
                "--ignored",
            ])
            .env(STATE_CHILD, "1")
            .env("XDG_STATE_HOME", state_home.path())
            .env("HOME", "/nonexistent")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed"));
        let store = StateStore::in_dir(state_home.path().join("skarn"));
        assert_eq!(store.load("app").last_folder, Some("/home/u/Videos".into()));
    }

    #[test]
    #[ignore = "the child process of the_store_is_in_xdg_state_home"]
    fn xdg_state_home_child() {
        if std::env::var_os(STATE_CHILD).is_none() {
            return;
        }
        let store = StateStore::open().unwrap();
        let state_home = PathBuf::from(std::env::var_os("XDG_STATE_HOME").unwrap());
        assert_eq!(store.dir(), state_home.join("skarn"));
        store
            .save("app", &memory("/home/u/Videos", [900, 600]))
            .unwrap();
    }
}
