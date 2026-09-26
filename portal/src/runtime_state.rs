//! The record of the portal's open sessions, `$XDG_RUNTIME_DIR/xdg-desktop-portal-skarn/sessions`.
//!
//! The frontend learns that a session ended only from the backend's `Session.Closed` signal. A
//! portal that dies (a crash, `kill -9`) cannot send it, so its sessions would stay open in the
//! frontend and in the applications for good. Therefore the portal keeps the object paths of its
//! open sessions in a file, one per line, rewritten on every change; the next instance, once it
//! owns the bus name, sends `Closed` on each path it finds there. The frontend's session proxies
//! follow the name to its new owner, so the signal reaches them.
//!
//! Only the owner of the bus name touches the file: an instance that loses the race for the
//! name (another Skarn session of the same user shares the runtime directory) must leave the
//! record of the live one alone. A [`SessionRecords`] therefore writes nothing until
//! [`SessionRecords::take_over`].

use std::io::{ErrorKind, Read, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

/// The file's name in the runtime directory.
pub const FILE_NAME: &str = "sessions";

/// Records beyond this many are ignored: sessions are few, and a damaged or planted file must not
/// have the portal emit signals for minutes.
const MAX_RECORDS: usize = 4096;

/// Bytes read at most from a record left behind, for the same reason.
const MAX_FILE_SIZE: u64 = 1 << 20;

/// The session record of one portal instance.
#[derive(Debug)]
pub struct SessionRecords {
    /// The record file; none without a runtime directory, when nothing is recorded.
    file: Option<PathBuf>,
    /// Whether this instance owns the record (it owns the bus name).
    active: bool,
    /// Sessions a previous instance left open, kept in the file until their `Closed` went out:
    /// should this instance die before that, the next one closes them.
    stale: Vec<String>,
    /// Whether the last write failed, so that a broken directory warns once, not on every
    /// session.
    failing: bool,
}

impl SessionRecords {
    /// The record in `dir` (the portal's runtime directory, [`crate::paths::runtime_dir`]), or
    /// no record at all without one.
    pub fn new(dir: Option<PathBuf>) -> Self {
        SessionRecords {
            file: dir.map(|dir| dir.join(FILE_NAME)),
            active: false,
            stale: Vec::new(),
            failing: false,
        }
    }

    /// The record file, if there is one.
    pub fn file(&self) -> Option<&Path> {
        self.file.as_deref()
    }

    /// Takes the record over once this instance owns the bus name, and returns the sessions a
    /// previous instance left open. They stay in the file until [`SessionRecords::forget_stale`].
    pub fn take_over(&mut self) -> Vec<String> {
        self.active = true;
        let Some(file) = &self.file else {
            return Vec::new();
        };
        match read_capped(file) {
            Ok(Some(content)) => self.stale = parse(&content),
            Ok(None) => {}
            Err(err) => tracing::warn!("cannot read the session record {}: {err}", file.display()),
        }
        self.stale.clone()
    }

    /// Drops the sessions [`SessionRecords::take_over`] returned from the record, once their
    /// `Closed` went out, and records `live` alone.
    pub fn forget_stale<'a>(&mut self, live: impl IntoIterator<Item = &'a str>) {
        self.stale.clear();
        self.record(live);
    }

    /// Rewrites the record with the open sessions `live` (plus stale ones not yet closed). Does
    /// nothing before [`SessionRecords::take_over`].
    pub fn record<'a>(&mut self, live: impl IntoIterator<Item = &'a str>) {
        if !self.active {
            return;
        }
        let Some(file) = &self.file else {
            return;
        };
        let mut paths: Vec<&str> = self.stale.iter().map(String::as_str).collect();
        for path in live {
            paths.push(path);
        }
        let content = render(paths);
        match write_atomically(file, &content) {
            Ok(()) => self.failing = false,
            Err(err) if !self.failing => {
                self.failing = true;
                tracing::warn!(
                    "cannot write the session record {}: {err}; a crash now would leave sessions open",
                    file.display()
                );
            }
            Err(err) => tracing::debug!("cannot write the session record {}: {err}", file.display()),
        }
    }

    /// Removes the record at a clean exit, when every session has been closed. Does nothing
    /// before [`SessionRecords::take_over`]. Stale sessions whose `Closed` did not go out yet (the
    /// exit came in the middle of it) stay recorded for the next instance.
    pub fn remove(&mut self) {
        if !self.active {
            return;
        }
        if !self.stale.is_empty() {
            self.record([]);
            return;
        }
        if let Some(file) = &self.file {
            match std::fs::remove_file(file) {
                Ok(()) => {}
                Err(err) if err.kind() == ErrorKind::NotFound => {}
                Err(err) => tracing::warn!("cannot remove the session record {}: {err}", file.display()),
            }
        }
    }
}

/// The session paths in a record: one D-Bus object path per line; blank lines, lines starting
/// with `#`, anything that is not an object path, the root path and duplicates are skipped, and
/// at most [`MAX_RECORDS`] paths are returned.
fn parse(content: &str) -> Vec<String> {
    let mut paths: Vec<String> = Vec::new();
    for line in content.lines().map(str::trim) {
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if line == "/" || zbus::zvariant::ObjectPath::try_from(line).is_err() {
            tracing::debug!("ignoring a malformed line in the session record");
            continue;
        }
        if paths.iter().any(|path| path == line) {
            continue;
        }
        if paths.len() == MAX_RECORDS {
            tracing::warn!("the session record holds more than {MAX_RECORDS} sessions; ignoring the rest");
            break;
        }
        paths.push(line.to_owned());
    }
    paths
}

/// The record for `paths`.
fn render<'a>(paths: impl IntoIterator<Item = &'a str>) -> String {
    let mut content = String::from("# Open sessions of xdg-desktop-portal-skarn, closed by its next instance.\n");
    for path in paths {
        content.push_str(path);
        content.push('\n');
    }
    content
}

/// Reads `file`, at most [`MAX_FILE_SIZE`] bytes of it; `None` when it does not exist.
fn read_capped(file: &Path) -> std::io::Result<Option<String>> {
    let file = match std::fs::File::open(file) {
        Ok(file) => file,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err),
    };
    let mut bytes = Vec::new();
    file.take(MAX_FILE_SIZE).read_to_end(&mut bytes)?;
    // A cut-off last line is not a path; `parse` drops it with everything else malformed.
    Ok(Some(String::from_utf8_lossy(&bytes).into_owned()))
}

/// Replaces `file` with `content` in one step: written next to it, then renamed over it, so that
/// a crash in between leaves the previous record. The directory is created private to the user
/// (0700) and the file readable by the user alone (0600): the paths name the user's applications.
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
    drop(writer);
    std::fs::rename(&temporary, file)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    const A: &str = "/org/freedesktop/portal/desktop/session/1_42/a";
    const B: &str = "/org/freedesktop/portal/desktop/session/1_42/b";
    const C: &str = "/org/freedesktop/portal/desktop/session/1_7/c";

    fn read(records: &SessionRecords) -> Vec<String> {
        parse(&std::fs::read_to_string(records.file().unwrap()).unwrap())
    }

    #[test]
    fn parse_skips_what_is_not_a_session_path() {
        let content = format!("# comment\n\n{A}\n  {B}  \nnot a path\n/\n/trailing/\n/a//b\n{A}\n{C}");
        assert_eq!(parse(&content), [A, B, C]);
        assert_eq!(parse(""), Vec::<String>::new());
        let many: String = (0..MAX_RECORDS + 10).map(|n| format!("/s/n{n}\n")).collect();
        assert_eq!(parse(&many).len(), MAX_RECORDS);
    }

    #[test]
    fn render_and_parse_round_trip() {
        assert_eq!(parse(&render([A, B])), [A, B]);
        assert_eq!(parse(&render([])), Vec::<String>::new());
    }

    #[test]
    fn nothing_is_written_before_the_take_over() {
        let dir = tempfile::tempdir().unwrap();
        let runtime = dir.path().join("xdg-desktop-portal-skarn");
        let mut records = SessionRecords::new(Some(runtime.clone()));
        records.record([A]);
        records.remove();
        assert!(!runtime.exists(), "an instance without the bus name wrote the record");

        // The live instance's record survives a losing instance's exit.
        std::fs::create_dir(&runtime).unwrap();
        std::fs::write(runtime.join(FILE_NAME), render([B])).unwrap();
        let mut loser = SessionRecords::new(Some(runtime.clone()));
        loser.record([A]);
        loser.remove();
        assert_eq!(read(&loser), [B]);
    }

    #[test]
    fn records_are_private_and_replaced_whole() {
        let dir = tempfile::tempdir().unwrap();
        let runtime = dir.path().join("xdg-desktop-portal-skarn");
        let mut records = SessionRecords::new(Some(runtime.clone()));
        assert!(records.take_over().is_empty(), "no record yet");
        records.record([A, B]);
        assert_eq!(read(&records), [A, B]);
        records.record([B]);
        assert_eq!(read(&records), [B]);

        let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&runtime), 0o700);
        assert_eq!(mode(records.file().unwrap()), 0o600);
        let names: Vec<_> = std::fs::read_dir(&runtime)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(names, [FILE_NAME], "a temporary file was left behind");

        records.remove();
        assert!(!records.file().unwrap().exists());
        records.remove();
    }

    #[test]
    fn stale_sessions_stay_recorded_until_closed() {
        let dir = tempfile::tempdir().unwrap();
        let runtime = dir.path().join("xdg-desktop-portal-skarn");
        std::fs::create_dir(&runtime).unwrap();
        std::fs::write(runtime.join(FILE_NAME), format!("{A}\ngarbage\n{B}\n")).unwrap();

        let mut records = SessionRecords::new(Some(runtime));
        assert_eq!(records.take_over(), [A, B]);
        // A session opened before the stale ones were closed: a crash now must still leave
        // them for the next instance.
        records.record([C]);
        assert_eq!(read(&records), [A, B, C]);
        // An exit before they were closed keeps them too.
        records.remove();
        assert_eq!(read(&records), [A, B]);
        records.forget_stale([C]);
        assert_eq!(read(&records), [C]);
        records.record([]);
        assert_eq!(read(&records), Vec::<String>::new());
    }

    #[test]
    fn without_a_runtime_directory_nothing_is_recorded() {
        let mut records = SessionRecords::new(None);
        assert!(records.take_over().is_empty());
        records.record([A]);
        records.forget_stale([A]);
        records.remove();
        assert!(records.file().is_none());
    }

    #[test]
    fn an_unwritable_directory_is_not_fatal() {
        let dir = tempfile::tempdir().unwrap();
        // A file where the directory should be.
        let runtime = dir.path().join("xdg-desktop-portal-skarn");
        std::fs::write(&runtime, "").unwrap();
        let mut records = SessionRecords::new(Some(runtime));
        assert!(records.take_over().is_empty());
        records.record([A]);
        assert!(records.failing);
        records.record([A]);
        records.remove();
    }
}
