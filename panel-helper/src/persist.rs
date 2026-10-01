//! The helper's state files (01 §7.4): written whole to a temporary file beside the real one,
//! `fsync`ed and renamed over it, so a crash or a kill at any moment leaves either the old file or
//! the new one, never a torn one. Directories are 0700, files 0600 (they hold notification text,
//! the clipboard history and the weather location).
//!
//! A file that does not parse is renamed `<name>.corrupt-<unix time>` and the service starts
//! empty, with one `warn` (01 §12): the user loses the history once, and the file is kept for a
//! look.
//!
//! [`Debounced`] writes a value 2 s after its last change ([`DEBOUNCE`]), on the blocking pool;
//! when the helper ends (`Shutdown`, SIGTERM, the link's end) every pending value is written at
//! once and the helper waits for them at most [`SHUTDOWN_PATIENCE`].

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::Serialize;
use serde::de::DeserializeOwned;
use tokio::sync::{Notify, mpsc, watch};

/// How long a debounced file waits after the last change.
pub const DEBOUNCE: Duration = Duration::from_secs(2);

/// How long the helper waits at its end for the pending writes.
pub const SHUTDOWN_PATIENCE: Duration = Duration::from_secs(1);

/// Creates `dir` and its missing parents, 0700.
pub fn create_dir(dir: &Path) -> io::Result<()> {
    fs::DirBuilder::new().recursive(true).mode(0o700).create(dir)
}

/// The temporary file a write of `path` goes through: `.<name>.tmp` beside it, so the rename
/// stays within one directory (one filesystem, one Landlock rule).
fn temporary(path: &Path) -> io::Result<PathBuf> {
    let name = path
        .file_name()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "a state file needs a file name"))?;
    let mut temp = std::ffi::OsString::from(".");
    temp.push(name);
    temp.push(".tmp");
    Ok(path.with_file_name(temp))
}

/// New content of `path`, written and synced to its temporary file but not yet in place: the
/// state a kill between the write and the rename leaves.
#[derive(Debug)]
pub struct Staged {
    temp: PathBuf,
    path: PathBuf,
}

impl Staged {
    /// Writes `bytes` to `path`'s temporary file (0600, created or truncated) and syncs it.
    pub fn write(path: &Path, bytes: &[u8]) -> io::Result<Staged> {
        if let Some(parent) = path.parent().filter(|parent| !parent.as_os_str().is_empty()) {
            create_dir(parent)?;
        }
        let temp = temporary(path)?;
        let mut file = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&temp)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        Ok(Staged {
            temp,
            path: path.to_owned(),
        })
    }

    /// Renames the temporary file over the real one and syncs the directory, so the rename
    /// itself survives a power loss.
    pub fn commit(self) -> io::Result<()> {
        fs::rename(&self.temp, &self.path)?;
        if let Some(parent) = self.path.parent().filter(|parent| !parent.as_os_str().is_empty()) {
            File::open(parent)?.sync_all()?;
        }
        Ok(())
    }
}

/// Replaces `path` with `bytes` atomically (0600).
pub fn write_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    Staged::write(path, bytes)?.commit()
}

/// Writes `value` as JSON to `path` atomically.
pub fn save_json<T: Serialize + ?Sized>(path: &Path, value: &T) -> io::Result<()> {
    let bytes = serde_json::to_vec(value).map_err(io::Error::other)?;
    write_atomic(path, &bytes)
}

/// What reading a state file found.
#[derive(Debug, PartialEq, Eq)]
pub enum Loaded<T> {
    /// No file yet: a first start.
    Missing,
    Read(T),
    /// The file did not parse: it was renamed to `kept`, and the service starts empty.
    Corrupt {
        kept: Option<PathBuf>,
    },
}

impl<T> Loaded<T> {
    /// The value, or `None` when there was none to read.
    pub fn ok(self) -> Option<T> {
        match self {
            Loaded::Read(value) => Some(value),
            Loaded::Missing | Loaded::Corrupt { .. } => None,
        }
    }
}

/// Reads the JSON state file `path`. A file that cannot be read or parsed is set aside as
/// `<name>.corrupt-<unix time>` (logged at `warn`, without its content).
pub fn load_json<T: DeserializeOwned>(path: &Path) -> Loaded<T> {
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Loaded::Missing,
        Err(err) => {
            tracing::warn!("cannot read {}: {err}", path.display());
            return Loaded::Corrupt { kept: None };
        }
    };
    match serde_json::from_slice(&bytes) {
        Ok(value) => Loaded::Read(value),
        Err(err) => {
            let kept = set_aside(path);
            tracing::warn!(
                "{} is corrupt ({}); starting empty{}",
                path.display(),
                err.classify_name(),
                kept.as_ref()
                    .map(|kept| format!(", kept as {}", kept.display()))
                    .unwrap_or_default()
            );
            Loaded::Corrupt { kept }
        }
    }
}

trait Classify {
    fn classify_name(&self) -> &'static str;
}

impl Classify for serde_json::Error {
    /// The kind of the error only: its message may quote the file's content.
    fn classify_name(&self) -> &'static str {
        match self.classify() {
            serde_json::error::Category::Io => "unreadable",
            serde_json::error::Category::Syntax => "not JSON",
            serde_json::error::Category::Data => "unexpected content",
            serde_json::error::Category::Eof => "truncated",
        }
    }
}

/// Renames `path` to `<path>.corrupt-<unix time>`.
fn set_aside(path: &Path) -> Option<PathBuf> {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_secs());
    let mut kept = path.as_os_str().to_owned();
    kept.push(format!(".corrupt-{now}"));
    let kept = PathBuf::from(kept);
    fs::rename(path, &kept).ok().map(|()| kept)
}

// ---------------------------------------------------------------------------------------------
// Debounced writers and the final flush
// ---------------------------------------------------------------------------------------------

/// What every debounced writer shares: the signal that the helper is ending, and the count of the
/// writers still running (one sender clone each).
#[derive(Clone, Debug)]
pub struct Persist {
    ending: watch::Receiver<bool>,
    running: mpsc::Sender<()>,
}

/// The owner's end of [`Persist`]: ends every writer and waits for their last writes.
#[derive(Debug)]
pub struct PersistControl {
    ending: watch::Sender<bool>,
    running: mpsc::Receiver<()>,
    token: Option<mpsc::Sender<()>>,
}

impl Persist {
    pub fn new() -> (Persist, PersistControl) {
        let (ending_tx, ending) = watch::channel(false);
        let (running, running_rx) = mpsc::channel(1);
        let persist = Persist {
            ending,
            running: running.clone(),
        };
        let control = PersistControl {
            ending: ending_tx,
            running: running_rx,
            token: Some(running),
        };
        (persist, control)
    }
}

impl PersistControl {
    /// Tells every writer to write what is pending now and waits, at most `patience`, until all
    /// have finished.
    pub async fn shutdown(mut self, patience: Duration) {
        self.ending.send_replace(true);
        self.token = None;
        // `recv` returns `None` once every writer has dropped its sender (nothing is ever sent).
        if tokio::time::timeout(patience, self.running.recv()).await.is_err() {
            tracing::warn!("state files still being written after {patience:?}; exiting anyway");
        }
    }
}

/// A state file written [`DEBOUNCE`] after the last [`Debounced::set`], on the blocking pool, and at
/// once when the helper ends.
pub struct Debounced<T> {
    shared: Arc<DebouncedShared<T>>,
}

struct DebouncedShared<T> {
    path: PathBuf,
    pending: Mutex<Option<T>>,
    changed: Notify,
}

impl<T> std::fmt::Debug for Debounced<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Debounced").field("path", &self.shared.path).finish()
    }
}

impl<T: Serialize + Send + 'static> Debounced<T> {
    /// A writer of `path`; its task runs on the current runtime until the helper ends.
    pub fn new(path: PathBuf, persist: &Persist) -> Debounced<T> {
        let shared = Arc::new(DebouncedShared {
            path,
            pending: Mutex::new(None),
            changed: Notify::new(),
        });
        tokio::spawn(debounce(shared.clone(), persist.clone()));
        Debounced { shared }
    }

    /// The file's new content, written after the debounce.
    pub fn set(&self, value: T) {
        *self
            .shared
            .pending
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(value);
        self.shared.changed.notify_one();
    }

    pub fn path(&self) -> &Path {
        &self.shared.path
    }
}

async fn debounce<T: Serialize + Send + 'static>(shared: Arc<DebouncedShared<T>>, persist: Persist) {
    let Persist { mut ending, running } = persist;
    loop {
        let mut ended = tokio::select! {
            () = shared.changed.notified() => false,
            _ = ending.wait_for(|ending| *ending) => true,
        };
        // Every further change within the debounce starts it again.
        while !ended {
            tokio::select! {
                () = shared.changed.notified() => {}
                () = tokio::time::sleep(DEBOUNCE) => break,
                _ = ending.wait_for(|ending| *ending) => ended = true,
            }
        }
        let value = shared
            .pending
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take();
        if let Some(value) = value {
            let path = shared.path.clone();
            let written = tokio::task::spawn_blocking(move || save_json(&path, &value)).await;
            match written {
                Ok(Ok(())) => {}
                Ok(Err(err)) => tracing::warn!("cannot write {}: {err}", shared.path.display()),
                Err(err) => tracing::warn!("writing {} failed: {err}", shared.path.display()),
            }
        }
        if ended {
            drop(running);
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use serde::Deserialize;

    use super::*;

    #[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
    struct History {
        next_id: u32,
        items: Vec<String>,
    }

    fn history(next_id: u32) -> History {
        History {
            next_id,
            items: vec!["a".into(); next_id as usize],
        }
    }

    #[test]
    fn files_are_written_whole_and_private() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state/panel/notifications.json");
        assert_eq!(load_json::<History>(&path), Loaded::Missing);
        save_json(&path, &history(2)).unwrap();
        assert_eq!(load_json::<History>(&path), Loaded::Read(history(2)));
        save_json(&path, &history(3)).unwrap();
        assert_eq!(load_json::<History>(&path).ok(), Some(history(3)));
        let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&path), 0o600);
        assert_eq!(mode(path.parent().unwrap()), 0o700);
        assert_eq!(mode(&dir.path().join("state")), 0o700);
        assert!(!temporary(&path).unwrap().exists(), "the temporary file was renamed");
    }

    #[test]
    fn a_corrupt_file_is_set_aside() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("favourites.json");
        fs::write(&path, b"{\"next_id\": 1, \"items\": [").unwrap();
        let Loaded::Corrupt { kept: Some(kept) } = load_json::<History>(&path) else {
            panic!("a truncated file is corrupt");
        };
        assert!(!path.exists());
        assert!(
            kept.file_name()
                .unwrap()
                .to_str()
                .unwrap()
                .starts_with("favourites.json.corrupt-")
        );
        assert_eq!(fs::read(&kept).unwrap(), b"{\"next_id\": 1, \"items\": [");
        assert_eq!(
            load_json::<History>(&path),
            Loaded::Missing,
            "the next start is a first start"
        );
    }

    /// The variable telling the re-executed test binary to play the process killed mid-write.
    const KILL_CHILD: &str = "SKARN_PANEL_HELPER_TEST_KILL_CHILD";

    /// 01 §14.2: a process killed after writing the new content and before renaming it leaves the
    /// old file, which still reads; the next write succeeds over the leftover temporary file.
    #[test]
    fn a_kill_between_write_and_rename_keeps_the_old_file() {
        if let Some(path) = std::env::var_os(KILL_CHILD) {
            // The child: stage the new content, say so, and wait for the SIGKILL.
            let path = PathBuf::from(path);
            let staged = Staged::write(&path, &serde_json::to_vec(&history(9)).unwrap()).unwrap();
            fs::write(path.with_extension("staged"), b"").unwrap();
            std::thread::sleep(Duration::from_secs(30));
            staged.commit().unwrap();
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("prefs.json");
        save_json(&path, &history(1)).unwrap();
        let mut child = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "persist::tests::a_kill_between_write_and_rename_keeps_the_old_file",
                "--exact",
                "--nocapture",
                "--test-threads=1",
            ])
            .env(KILL_CHILD, &path)
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let staged = path.with_extension("staged");
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while !staged.exists() {
            assert!(std::time::Instant::now() < deadline, "the child never staged its write");
            std::thread::sleep(Duration::from_millis(10));
        }
        child.kill().unwrap();
        child.wait().unwrap();
        assert!(
            temporary(&path).unwrap().exists(),
            "the child died with its write staged"
        );
        assert_eq!(load_json::<History>(&path), Loaded::Read(history(1)));
        save_json(&path, &history(4)).unwrap();
        assert_eq!(load_json::<History>(&path), Loaded::Read(history(4)));
    }

    #[tokio::test(start_paused = true)]
    async fn debounced_files_wait_for_quiet_and_flush_at_the_end() {
        let dir = tempfile::tempdir().unwrap();
        let (persist, control) = Persist::new();
        let path = dir.path().join("prefs.json");
        let file = Debounced::new(path.clone(), &persist);
        file.set(history(1));
        tokio::time::sleep(DEBOUNCE / 2).await;
        file.set(history(2));
        tokio::time::sleep(DEBOUNCE / 2 + Duration::from_millis(100)).await;
        assert!(!path.exists(), "a change within the debounce restarts it");
        tokio::time::sleep(DEBOUNCE).await;
        // The write runs on the blocking pool, outside the paused clock.
        for _ in 0..200 {
            if path.exists() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(load_json::<History>(&path), Loaded::Read(history(2)));

        file.set(history(3));
        control.shutdown(SHUTDOWN_PATIENCE).await;
        assert_eq!(
            load_json::<History>(&path),
            Loaded::Read(history(3)),
            "written at the end"
        );
    }
}
