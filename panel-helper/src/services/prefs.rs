//! The helper's preferences (01 §6.3.3, §7.4, contract A17): `prefs.json` and the `Prefs`
//! singleton Skarn replicates. Two services own a field each, the notification service `dnd` and
//! the wallpaper service `wallpaper`, and the port import's marker (`imported`, DEL.3) rides along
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
        }
    }

    /// Publishes the current preferences. As a snapshot of the singleton's domain, not an upsert:
    /// Skarn's replica of `Prefs` counts as synced (and so is believed, by the wallpaper's
    /// decodes) only after a snapshot, and the helper has no other place that sends one.
    pub fn publish(&self, publish: &Publisher) {
        publish.snapshot(Domain::Prefs, [Object::Prefs(self.get())]);
    }

    /// Changes the preferences with `change`; when that changed anything, the file is written
    /// (debounced) and the new `Prefs` published.
    pub fn update(&self, publish: &Publisher, change: impl FnOnce(&mut PrefsFile)) {
        let mut state = self.lock();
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
                wallpaper: Some("/w.png".into())
            }
        );
        drop((a, b));
        control.shutdown(persist::SHUTDOWN_PATIENCE).await;
        let saved: PrefsFile = persist::load_json(&dirs.state.join(FILE)).ok().unwrap();
        assert!(saved.dnd);
        assert_eq!(saved.imported, Some(marker));
    }
}
