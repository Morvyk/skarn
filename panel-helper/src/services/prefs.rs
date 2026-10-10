//! The helper's preferences (01 §6.3.3, §7.4, contract A17): `prefs.json` and the `Prefs`
//! singleton Skarn replicates. Three services own a field each, the notification service `dnd`,
//! the wallpaper service `wallpaper` and the apps service `launcher_size`, and the port import's marker (`imported`, DEL.3) rides along
//! untouched; a publish replaces the singleton whole, so each field's owner must publish the
//! other's current value too. Both therefore go through one [`PrefsStore`] per file: the first
//! service to ask loads it, every change is published whole and written (debounced) whole.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock, Weak};

use skarn_panel_proto::panel::{Domain, Object, Prefs};

use serde::{Deserialize, Serialize};

use crate::Dirs;
use crate::persist::{self, Debounced, Persist};
use crate::publisher::Publisher;

/// The file's name in the state directory.
pub const FILE: &str = "prefs.json";

/// `prefs.json`: the shape the port import (`src/migrate.rs` of the binary) writes. The import's
/// marker is kept as it was read, whatever its shape.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct PrefsFile {
    #[serde(default)]
    pub dnd: bool,
    /// The chosen wallpaper's absolute path.
    #[serde(default)]
    pub wallpaper: Option<String>,
    /// The launcher's size as the user last resized it, `[width, height]`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub launcher_size: Option<[u32; 2]>,
    /// The desktop ids of the apps pinned to the bar, in their order.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pinned: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub imported: Option<serde_json::Value>,
}

/// One `prefs.json` shared by the services that write it.
pub struct PrefsStore {
    state: Mutex<PrefsFile>,
    file: Debounced<PrefsFile>,
}

impl std::fmt::Debug for PrefsStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PrefsStore").field("path", &self.file.path()).finish()
    }
}

/// The stores alive, by path: every service of one helper gets the same one. (A test process runs
/// several helpers, each with its own directories.)
fn stores() -> &'static Mutex<HashMap<PathBuf, Weak<PrefsStore>>> {
    static STORES: OnceLock<Mutex<HashMap<PathBuf, Weak<PrefsStore>>>> = OnceLock::new();
    STORES.get_or_init(Default::default)
}

impl PrefsStore {
    /// The store of `dirs`'s `prefs.json`, loaded on first use (a blocking read of a small file).
    /// Must be called on the helper's runtime: its writer is a task there.
    pub fn shared(dirs: &Dirs, persist: &Persist) -> Arc<PrefsStore> {
        let path = dirs.state.join(FILE);
        let mut stores = stores().lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        stores.retain(|_, store| store.strong_count() > 0);
        if let Some(store) = stores.get(&path).and_then(Weak::upgrade) {
            return store;
        }
        let store = Arc::new(PrefsStore::load(&path, persist));
        stores.insert(path, Arc::downgrade(&store));
        store
    }

    fn load(path: &Path, persist: &Persist) -> PrefsStore {
        let state = persist::load_json::<PrefsFile>(path).ok().unwrap_or_default();
        PrefsStore {
            state: Mutex::new(state),
            file: Debounced::new(path.to_owned(), persist),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, PrefsFile> {
        self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// The preferences as Skarn sees them.
    pub fn get(&self) -> Prefs {
        let state = self.lock();
        Prefs {
            dnd: state.dnd,
            wallpaper: state.wallpaper.clone(),
            launcher_size: state.launcher_size.map(|[w, h]| (w, h)),
            pinned: state.pinned.iter().cloned().map(skarn_panel_proto::panel::AppId).collect(),
        }
    }

    /// Publishes the current preferences. As a snapshot of the singleton's domain, not an upsert:
    /// Skarn's replica of `Prefs` counts as synced (and so is believed, by the wallpaper's
    /// decodes) only after a snapshot, and the helper has no other place that sends one.
    pub fn publish(&self, publish: &Publisher) {
        publish.snapshot(Domain::Prefs, [Object::Prefs(self.get())]);
    }

    /// Changes the preferences with `change`; when that changed anything, the file is written
    /// (debounced) and the new `Prefs` published. The fields other services write to the file
    /// themselves (the wallpaper's choice, the launcher's size) are read back from it first, so
    /// neither a stale copy is written back nor published.
    pub fn update(&self, publish: &Publisher, change: impl FnOnce(&mut PrefsFile)) {
        let mut state = self.lock();
        if let Some(disk) = persist::load_json::<PrefsFile>(self.file.path()).ok() {
            state.wallpaper = disk.wallpaper;
            state.launcher_size = disk.launcher_size;
            state.pinned = disk.pinned;
        }
        let before = state.clone();
        change(&mut state);
        if *state != before {
            self.file.set(state.clone());
            drop(state);
            self.publish(publish);
        }
    }
}

#[cfg(test)]
mod tests {
    use skarn_panel_proto::panel::ToSkarn;

    use super::*;

    fn dirs(root: &Path) -> Dirs {
        Dirs {
            state_root: root.join("state/skarn"),
            state: root.join("state/skarn/panel"),
            cache_root: root.join("cache/skarn"),
            cache: root.join("cache/skarn/panel"),
            thumbnails: root.join("cache/thumbnails"),
            qalculate: root.join("data/qalculate"),
        }
    }

    /// Skarn believes a domain only once it was synced, and only a snapshot syncs it: the
    /// wallpaper is never decoded from a `Prefs` that arrived as an upsert.
    #[tokio::test]
    async fn the_preferences_go_out_as_a_snapshot() {
        let root = tempfile::tempdir().unwrap();
        let dirs = dirs(root.path());
        let (persist, _control) = Persist::new();
        let (tx, mut rx) = tokio::sync::mpsc::channel(8);
        let publish = Publisher::start(tx);
        PrefsStore::shared(&dirs, &persist).publish(&publish);
        let mut sent = Vec::new();
        while let Some(outgoing) = rx.recv().await {
            let done = matches!(outgoing.msg, ToSkarn::Done { .. });
            sent.push(outgoing.msg);
            if done {
                break;
            }
        }
        assert!(
            sent.contains(&ToSkarn::Snapshot { domain: Domain::Prefs }),
            "no snapshot of Prefs in {sent:?}"
        );
    }

    #[tokio::test]
    async fn one_store_per_file_keeping_the_import_marker() {
        let root = tempfile::tempdir().unwrap();
        let dirs = dirs(root.path());
        let marker = serde_json::json!({ "from": "/q", "at": 1, "taken": ["dnd"] });
        persist::save_json(
            &dirs.state.join(FILE),
            &PrefsFile {
                dnd: false,
                wallpaper: Some("/w.png".into()),
                imported: Some(marker.clone()),
                launcher_size: None,
                pinned: Vec::new(),
            },
        )
        .unwrap();
        let (persist, control) = Persist::new();
        let (tx, _rx) = tokio::sync::mpsc::channel(8);
        let publish = Publisher::start(tx);
        let a = PrefsStore::shared(&dirs, &persist);
        let b = PrefsStore::shared(&dirs, &persist);
        assert!(Arc::ptr_eq(&a, &b));
        a.update(&publish, |prefs| prefs.dnd = true);
        assert_eq!(
            b.get(),
            Prefs {
                dnd: true,
                wallpaper: Some("/w.png".into()),
                launcher_size: None,
                pinned: Vec::new(),
            }
        );
        drop((a, b));
        control.shutdown(persist::SHUTDOWN_PATIENCE).await;
        let saved: PrefsFile = persist::load_json(&dirs.state.join(FILE)).ok().unwrap();
        assert!(saved.dnd);
        assert_eq!(saved.imported, Some(marker));
    }

    /// The wallpaper service and the apps service write their fields to the file themselves: a
    /// change of DND afterwards keeps what they wrote, rather than the copy loaded at start.
    #[tokio::test]
    async fn a_change_keeps_what_the_other_services_wrote_since() {
        let root = tempfile::tempdir().unwrap();
        let dirs = dirs(root.path());
        let path = dirs.state.join(FILE);
        persist::save_json(
            &path,
            &PrefsFile {
                wallpaper: Some("/old.png".into()),
                ..PrefsFile::default()
            },
        )
        .unwrap();
        let (persist, control) = Persist::new();
        let (tx, _rx) = tokio::sync::mpsc::channel(8);
        let publish = Publisher::start(tx);
        let store = PrefsStore::shared(&dirs, &persist);
        super::super::wallpapers::update_prefs(&path, |prefs| {
            prefs.wallpaper = Some("/new.png".into());
            prefs.launcher_size = Some([1000, 700]);
        })
        .unwrap();
        store.update(&publish, |prefs| prefs.dnd = true);
        assert_eq!(
            store.get(),
            Prefs {
                dnd: true,
                wallpaper: Some("/new.png".into()),
                launcher_size: Some((1000, 700)),
                pinned: Vec::new(),
            }
        );
        drop(store);
        control.shutdown(persist::SHUTDOWN_PATIENCE).await;
        let saved: PrefsFile = persist::load_json(&path).ok().unwrap();
        assert_eq!(
            (saved.dnd, saved.wallpaper.as_deref(), saved.launcher_size),
            (true, Some("/new.png"), Some([1000, 700]))
        );
    }
}
