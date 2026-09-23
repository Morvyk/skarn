//! Reading folders, off the UI thread (04 §7.2, §11.1).
//!
//! A listing costs a `stat` per entry, and the user's folders are on a hard disk here: a cold
//! folder of a few thousand files can take seconds. [`spawn`] lists a folder on a thread of its
//! own and streams what it finds in batches, so the list fills as the disk delivers and a
//! navigation away is never kept waiting. The completion of the location entry lists names
//! alone, the same way ([`spawn_names`]), and the watch on the folder on show reads the entries
//! it hears have changed as a scan reads them ([`read_named`]).
//!
//! A scan stops at the next entry once its cancel flag is set or its receiver is dropped (the
//! dialog aborts the stream's task on navigation), so an abandoned folder costs at most the
//! `stat` in flight.

use std::collections::HashSet;
use std::ffi::{OsStr, OsString};
use std::fmt;
use std::fs::{self, DirEntry, File, FileType, Metadata, OpenOptions};
use std::io::{self, Read};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{FileTypeExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use iced::futures::channel::{mpsc, oneshot};
use rustix::fs::OFlags;
use tracing::{debug, warn};

use crate::mime::{MimeDb, MimeId};
use crate::model::entry::{Entry, EntryFlags, EntryId, Kind};

/// The most entries a batch holds. The model sorts each batch and merges it in; 256 fill the
/// visible rows at once without making a merge into a large list frequent.
const BATCH_LEN: usize = 256;

/// The longest a found entry waits before it is sent: a slow disk still shows the list
/// filling, and the first rows arrive within a frame or two.
const BATCH_INTERVAL: Duration = Duration::from_millis(30);

/// The file of a folder that lists names to hide besides those starting with `.`: a GTK and
/// Nautilus convention, which KDE follows.
pub const HIDDEN_FILE: &str = ".hidden";

/// How much of a `.hidden` file is read. It lists a few names; the rest of an outsized one is
/// ignored.
const HIDDEN_FILE_LIMIT: u64 = 64 * 1024;

/// The most names [`spawn_names`] lists: completion shows a few of them, and a huge folder
/// must not stall the location entry.
pub const COMPLETION_LIMIT: usize = 2000;

/// What a scan sends. Every event carries the generation the scan was started with, so the
/// model can drop what a scan it already abandoned sent before it stopped.
#[derive(Debug)]
pub enum ScanEvent {
    /// Entries of the folder, in no particular order. Their ids continue from the previous
    /// batch: the first batch starts at 0.
    Batch(u64, Vec<Entry>),
    /// The scan is over, the last event of a scan that was not cancelled. On an error the
    /// batches sent before it (if any) are still valid.
    Done(u64, Result<(), ScanError>),
}

/// Why a folder could not be listed (04 §11.2).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ScanError {
    PermissionDenied,
    NotFound,
    NotADirectory,
    /// Any other error, as the system describes it.
    Other(String),
}

impl From<io::Error> for ScanError {
    fn from(err: io::Error) -> ScanError {
        match err.kind() {
            io::ErrorKind::PermissionDenied => ScanError::PermissionDenied,
            io::ErrorKind::NotFound => ScanError::NotFound,
            io::ErrorKind::NotADirectory => ScanError::NotADirectory,
            _ => ScanError::Other(err.to_string()),
        }
    }
}

/// The message the list shows in place of the folder's entries.
impl fmt::Display for ScanError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ScanError::PermissionDenied => {
                f.write_str("You don't have permission to view this folder")
            }
            ScanError::NotFound => f.write_str("This folder no longer exists"),
            ScanError::NotADirectory => f.write_str("This is not a folder"),
            ScanError::Other(err) => write!(f, "This folder cannot be read: {err}"),
        }
    }
}

/// Lists `dir` on a new thread, as [`ScanEvent`]s numbered `generation`: batches of entries,
/// then `Done`. Every entry is listed, hidden ones flagged [`EntryFlags::HIDDEN`], so showing
/// or hiding them needs no new scan. Files get their type from `mime` by name, folders
/// [`MimeId::DIRECTORY`].
///
/// The scan stops without a `Done` once `cancel` is set or the receiver is dropped.
pub fn spawn(
    dir: PathBuf,
    mime: Arc<MimeDb>,
    generation: u64,
    cancel: Arc<AtomicBool>,
) -> mpsc::UnboundedReceiver<ScanEvent> {
    let (events, receiver) = mpsc::unbounded();
    let failed = events.clone();
    let scan = Scan {
        dir,
        mime,
        generation,
        cancel,
        events,
    };
    if let Err(err) = thread::Builder::new()
        .name("scan".into())
        .spawn(move || scan.run())
    {
        warn!("cannot start a folder scan: {err}");
        let _ = failed.unbounded_send(ScanEvent::Done(generation, Err(err.into())));
    }
    receiver
}

/// How a scan ended.
#[derive(Debug, PartialEq, Eq)]
enum Outcome {
    /// It sent `Done`.
    Done,
    /// It was cancelled, or its receiver dropped, and stopped.
    Cancelled,
}

/// One folder's scan: the worker thread's state.
struct Scan {
    dir: PathBuf,
    mime: Arc<MimeDb>,
    generation: u64,
    cancel: Arc<AtomicBool>,
    events: mpsc::UnboundedSender<ScanEvent>,
}

impl Scan {
    fn run(self) -> Outcome {
        let start = Instant::now();
        let hidden = read_hidden_file(&self.dir);
        let entries = match fs::read_dir(&self.dir) {
            Ok(entries) => entries,
            Err(err) => {
                debug!(dir = %self.dir.display(), "cannot list the folder: {err}");
                return self.finish(Err(err.into()));
            }
        };

        let mut batch = Vec::with_capacity(BATCH_LEN);
        let mut last_send = start;
        let mut next_id = 0;
        for entry in entries {
            if self.cancelled() {
                return Outcome::Cancelled;
            }
            let entry = match entry {
                Ok(entry) => entry,
                // The folder's stream failed (an I/O error, or the folder went away): what was
                // read so far stays listed, with the error.
                Err(err) => {
                    debug!(dir = %self.dir.display(), "folder listing failed: {err}");
                    if !self.send(&mut batch) {
                        return Outcome::Cancelled;
                    }
                    return self.finish(Err(err.into()));
                }
            };
            batch.push(self.read_entry(EntryId(next_id), &entry, &hidden));
            next_id += 1;
            if batch.len() >= BATCH_LEN || last_send.elapsed() >= BATCH_INTERVAL {
                if !self.send(&mut batch) {
                    return Outcome::Cancelled;
                }
                last_send = Instant::now();
            }
        }
        if !self.send(&mut batch) {
            return Outcome::Cancelled;
        }
        debug!(
            dir = %self.dir.display(),
            entries = next_id,
            elapsed = ?start.elapsed(),
            "folder listed"
        );
        self.finish(Ok(()))
    }

    fn cancelled(&self) -> bool {
        self.cancel.load(Ordering::Relaxed) || self.events.is_closed()
    }

    /// Sends the entries of `batch`, if any, and empties it. False when nobody listens any
    /// more.
    fn send(&self, batch: &mut Vec<Entry>) -> bool {
        if batch.is_empty() {
            return !self.cancelled();
        }
        let entries = std::mem::replace(batch, Vec::with_capacity(BATCH_LEN));
        !self.cancelled()
            && self
                .events
                .unbounded_send(ScanEvent::Batch(self.generation, entries))
                .is_ok()
    }

    fn finish(&self, result: Result<(), ScanError>) -> Outcome {
        if self.cancelled() {
            return Outcome::Cancelled;
        }
        let done = ScanEvent::Done(self.generation, result);
        match self.events.unbounded_send(done) {
            Ok(()) => Outcome::Done,
            Err(_) => Outcome::Cancelled,
        }
    }

    /// The entry for `dir_entry`, the `id`th of the folder (see [`describe`]). An entry whose
    /// own metadata cannot be read (a folder the user may list but not search, mode `r--`) is
    /// `UNREADABLE`, of the kind the folder's listing gives.
    fn read_entry(&self, id: EntryId, dir_entry: &DirEntry, hidden: &HashSet<Vec<u8>>) -> Entry {
        let name = dir_entry.file_name();
        if let Ok(own) = dir_entry.metadata() {
            return describe(id, name, own, || dir_entry.path(), hidden, &self.mime);
        }
        let mut flags = hidden_flag(&name, hidden) | EntryFlags::UNREADABLE;
        // The type the folder's listing recorded, which needs no `stat`.
        let kind = match dir_entry.file_type() {
            Ok(file_type) if file_type.is_symlink() => {
                flags.insert(EntryFlags::SYMLINK);
                Kind::File
            }
            Ok(file_type) => kind_of(file_type),
            Err(_) => Kind::File,
        };
        make_entry(id, name, kind, flags, None, &self.mime)
    }
}

/// The entry `id` called `name`, whose own metadata (`lstat`) is `own`.
///
/// The kind, size and time come from the entry itself, or for a symbolic link from its target
/// at `path` (`stat`). A link whose target cannot be reached is a `BROKEN` file.
fn describe(
    id: EntryId,
    name: OsString,
    own: Metadata,
    path: impl FnOnce() -> PathBuf,
    hidden: &HashSet<Vec<u8>>,
    mime: &MimeDb,
) -> Entry {
    let mut flags = hidden_flag(&name, hidden);
    let (kind, metadata) = if own.file_type().is_symlink() {
        flags.insert(EntryFlags::SYMLINK);
        match fs::metadata(path()) {
            Ok(target) => (kind_of(target.file_type()), Some(target)),
            Err(_) => {
                flags.insert(EntryFlags::BROKEN);
                (Kind::File, None)
            }
        }
    } else {
        (kind_of(own.file_type()), Some(own))
    };
    make_entry(id, name, kind, flags, metadata.as_ref(), mime)
}

/// The entry `id` called `name`, of `kind`, with `flags`, and the size and time of `metadata`
/// when it could be read. Files get their type from `mime` by name.
fn make_entry(
    id: EntryId,
    name: OsString,
    kind: Kind,
    flags: EntryFlags,
    metadata: Option<&Metadata>,
    mime: &MimeDb,
) -> Entry {
    let mime = match kind {
        Kind::Dir => MimeId::DIRECTORY,
        Kind::File => mime.lookup(&name),
        // The database the dialog reads has no types for these (`inode/fifo` and the like
        // are only in its list of all types).
        Kind::Other => MimeId::OCTET_STREAM,
    };
    let mut entry = Entry::new(id, name, kind, mime);
    entry.flags = flags;
    if let Some(metadata) = metadata {
        entry.mtime = metadata.modified().ok();
        if kind == Kind::File {
            entry.size = metadata.len();
        }
    }
    entry
}

/// The entry called `name` in `dir`, read on its own as a scan reads it: for the watch on the
/// folder (`crate::watch`), which hears of changes by name. Its id is 0, which means nothing
/// here. `Ok(None)` when there is no such entry any more. An error when its metadata cannot be
/// read, which only a listing of the whole folder can make up for: the listing records the
/// type of an entry that cannot be `stat`ed.
pub fn read_named(
    dir: &Path,
    name: OsString,
    hidden: &HashSet<Vec<u8>>,
    mime: &MimeDb,
) -> io::Result<Option<Entry>> {
    let path = dir.join(&name);
    match fs::symlink_metadata(&path) {
        Ok(own) => Ok(Some(describe(EntryId(0), name, own, || path, hidden, mime))),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err),
    }
}

/// The kind of an entry of type `file_type` (never a symbolic link).
fn kind_of(file_type: FileType) -> Kind {
    if file_type.is_dir() {
        Kind::Dir
    } else if file_type.is_file() {
        Kind::File
    } else if file_type.is_fifo()
        || file_type.is_socket()
        || file_type.is_block_device()
        || file_type.is_char_device()
    {
        Kind::Other
    } else {
        Kind::File
    }
}

/// Whether the list hides a file called `name` of a folder whose `.hidden` file lists `hidden`:
/// a name starting with `.` (Unix), ending with `~` (a backup, as GLib hides them), or listed.
fn is_hidden(name: &OsStr, hidden: &HashSet<Vec<u8>>) -> bool {
    let bytes = name.as_bytes();
    bytes.starts_with(b".") || bytes.ends_with(b"~") || hidden.contains(bytes)
}

/// [`EntryFlags::HIDDEN`] for a name [`is_hidden`], else no flags.
fn hidden_flag(name: &OsStr, hidden: &HashSet<Vec<u8>>) -> EntryFlags {
    if is_hidden(name, hidden) {
        EntryFlags::HIDDEN
    } else {
        EntryFlags::empty()
    }
}

/// The names `dir/.hidden` lists, one per line, as GLib and the GTK and KDE file managers
/// read it: whole lines, no comments, no patterns. A missing or unreadable file lists none.
pub fn read_hidden_file(dir: &Path) -> HashSet<Vec<u8>> {
    let mut text = Vec::new();
    match open_hidden_file(&dir.join(HIDDEN_FILE)) {
        Ok(Some(file)) => {
            if let Err(err) = file.take(HIDDEN_FILE_LIMIT).read_to_end(&mut text) {
                debug!(dir = %dir.display(), "cannot read .hidden: {err}");
            }
        }
        Ok(None) => {}
        Err(err) => debug!(dir = %dir.display(), "cannot read .hidden: {err}"),
    }
    let mut lines: Vec<&[u8]> = text.split(|&byte| byte == b'\n').collect();
    // A file cut at the limit ends in a partial line.
    if text.len() as u64 == HIDDEN_FILE_LIMIT {
        lines.pop();
    }
    lines
        .into_iter()
        .filter(|line| !line.is_empty())
        .map(<[u8]>::to_vec)
        .collect()
}

/// Opens the `.hidden` file at `path` for reading if it is a file, or a link to one, as GLib
/// follows it; `None` when there is none, or when it is anything else.
///
/// A folder can hold what anybody put there, from an archive or a checkout: a `.hidden` that is
/// a FIFO would keep the read, and the folder's listing with it, waiting for a writer for ever,
/// and a link to `/proc/self/fd/1` would read the dialog's own answer to the portal. So the
/// file's type is looked at before it is opened, which spares a device the side effects of an
/// open, and again once it is open, in case another file took its place meanwhile. The open
/// does not block, so a FIFO swapped in waits for no writer; that changes nothing for the reads
/// of a regular file.
fn open_hidden_file(path: &Path) -> io::Result<Option<File>> {
    match fs::metadata(path) {
        Ok(metadata) if metadata.is_file() => {}
        Ok(_) => {
            debug!(path = %path.display(), "not a file: ignored");
            return Ok(None);
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err),
    }
    let flags = OFlags::NONBLOCK | OFlags::NOCTTY;
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(flags.bits() as i32)
        .open(path)?;
    if !file.metadata()?.is_file() {
        debug!(path = %path.display(), "not a file: ignored");
        return Ok(None);
    }
    Ok(Some(file))
}

/// Lists the names in `dir` on a new thread, for completing a typed location (04 §9.7): at
/// most [`COMPLETION_LIMIT`] of them, in no particular order, each with whether it is a folder
/// (a link to one counts). An unreadable folder has no names.
pub fn spawn_names(dir: PathBuf) -> oneshot::Receiver<Vec<(OsString, bool)>> {
    let (sender, receiver) = oneshot::channel();
    let spawned = thread::Builder::new()
        .name("scan-names".into())
        .spawn(move || {
            let _ = sender.send(list_names(&dir, COMPLETION_LIMIT));
        });
    if let Err(err) = spawned {
        // The sender went with the closure: the receiver reports the channel as cancelled,
        // which the dialog takes for no names.
        warn!("cannot start a completion listing: {err}");
    }
    receiver
}

/// The names in `dir`, at most `limit` of them, each with whether it is a folder. The folder's
/// listing says which entries are folders without a `stat`; only symbolic links are followed.
fn list_names(dir: &Path, limit: usize) -> Vec<(OsString, bool)> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(err) => {
            debug!(dir = %dir.display(), "cannot list the folder for completion: {err}");
            return Vec::new();
        }
    };
    entries
        .map_while(Result::ok)
        .take(limit)
        .map(|entry| {
            let is_dir = match entry.file_type() {
                Ok(file_type) if file_type.is_symlink() => {
                    fs::metadata(entry.path()).is_ok_and(|target| target.is_dir())
                }
                Ok(file_type) => file_type.is_dir(),
                Err(_) => false,
            };
            (entry.file_name(), is_dir)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::os::unix::fs::{symlink, PermissionsExt};
    use std::os::unix::net::UnixListener;

    use iced::futures::executor::block_on_stream;

    fn fixture_db() -> Arc<MimeDb> {
        Arc::new(MimeDb::fixture())
    }

    fn not_cancelled() -> Arc<AtomicBool> {
        Arc::new(AtomicBool::new(false))
    }

    /// Every event of a scan of `dir`, the scan run to its end.
    fn scan(dir: &Path, db: &Arc<MimeDb>) -> Vec<ScanEvent> {
        let events = spawn(dir.to_owned(), Arc::clone(db), 7, not_cancelled());
        block_on_stream(events).collect()
    }

    /// The entries of `events`, by name, after checking that the events are well formed:
    /// batches of generation 7 whose ids count up from 0, then one `Done`, whose result is
    /// returned.
    fn listing(events: Vec<ScanEvent>) -> (Vec<Entry>, Result<(), ScanError>) {
        let mut entries = Vec::new();
        let mut result = None;
        for event in events {
            assert!(result.is_none(), "an event after Done: {event:?}");
            match event {
                ScanEvent::Batch(generation, batch) => {
                    assert_eq!(generation, 7);
                    assert!(!batch.is_empty() && batch.len() <= BATCH_LEN);
                    entries.extend(batch);
                }
                ScanEvent::Done(generation, done) => {
                    assert_eq!(generation, 7);
                    result = Some(done);
                }
            }
        }
        for (index, entry) in entries.iter().enumerate() {
            assert_eq!(entry.id.index(), index);
        }
        entries.sort_by(|a, b| a.name.cmp(&b.name));
        (entries, result.expect("no Done"))
    }

    fn find<'a>(entries: &'a [Entry], name: &str) -> &'a Entry {
        entries
            .iter()
            .find(|entry| &*entry.name == OsStr::new(name))
            .unwrap_or_else(|| panic!("{name} not listed"))
    }

    fn write(path: &Path, bytes: usize) {
        fs::write(path, vec![b'x'; bytes]).unwrap();
    }

    /// Whether this process ignores file permissions (root, or CAP_DAC_OVERRIDE): then a
    /// `chmod 000` folder is readable and the permission tests have nothing to test.
    fn ignores_permissions(locked: &Path) -> bool {
        fs::read_dir(locked).is_ok()
    }

    #[test]
    fn files_and_folders() {
        let dir = tempfile::tempdir().unwrap();
        write(&dir.path().join("photo.PNG"), 1234);
        write(&dir.path().join("notes"), 0);
        fs::create_dir(dir.path().join("Pictures")).unwrap();
        let socket = dir.path().join("socket");
        let _listener = UnixListener::bind(&socket).unwrap();
        let db = fixture_db();

        let (entries, result) = listing(scan(dir.path(), &db));
        assert_eq!(result, Ok(()));
        assert_eq!(entries.len(), 4);

        let photo = find(&entries, "photo.PNG");
        assert_eq!(
            (photo.kind, photo.size, photo.flags),
            (Kind::File, 1234, EntryFlags::empty())
        );
        assert_eq!(db.name(photo.mime), "image/png");
        let modified = fs::metadata(dir.path().join("photo.PNG"))
            .unwrap()
            .modified()
            .unwrap();
        assert_eq!(photo.mtime, Some(modified));
        assert_eq!(&*photo.display, "photo.PNG");
        assert_eq!(&*photo.sort_key, "photo.png");

        let notes = find(&entries, "notes");
        assert_eq!(
            (notes.kind, notes.size, notes.mime),
            (Kind::File, 0, MimeId::OCTET_STREAM)
        );

        let pictures = find(&entries, "Pictures");
        assert_eq!((pictures.kind, pictures.size), (Kind::Dir, 0));
        assert_eq!(pictures.mime, MimeId::DIRECTORY);
        assert!(pictures.mtime.is_some());

        let socket = find(&entries, "socket");
        assert_eq!(
            (socket.kind, socket.mime),
            (Kind::Other, MimeId::OCTET_STREAM)
        );
    }

    #[test]
    fn symbolic_links_describe_their_targets() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path();
        fs::create_dir(path.join("real-dir")).unwrap();
        write(&path.join("real.txt"), 99);
        symlink("real-dir", path.join("link-dir")).unwrap();
        symlink(path.join("real.txt"), path.join("link.txt")).unwrap();
        symlink("missing.pdf", path.join("broken.pdf")).unwrap();
        symlink("loop", path.join("loop")).unwrap();

        let db = fixture_db();
        let (entries, result) = listing(scan(path, &db));
        assert_eq!(result, Ok(()));
        assert_eq!(entries.len(), 6);

        let link_dir = find(&entries, "link-dir");
        assert_eq!(link_dir.kind, Kind::Dir);
        assert_eq!(link_dir.flags, EntryFlags::SYMLINK);
        assert_eq!(link_dir.mime, MimeId::DIRECTORY);
        assert!(link_dir.is_dir());

        let link_txt = find(&entries, "link.txt");
        assert_eq!((link_txt.kind, link_txt.size), (Kind::File, 99));
        assert_eq!(link_txt.flags, EntryFlags::SYMLINK);
        assert_eq!(db.name(link_txt.mime), "text/plain");
        let target_time = fs::metadata(path.join("real.txt"))
            .unwrap()
            .modified()
            .unwrap();
        assert_eq!(link_txt.mtime, Some(target_time));

        for name in ["broken.pdf", "loop"] {
            let broken = find(&entries, name);
            assert_eq!(broken.kind, Kind::File, "{name}");
            assert_eq!(
                broken.flags,
                EntryFlags::SYMLINK | EntryFlags::BROKEN,
                "{name}"
            );
            assert_eq!(
                (broken.size, broken.mtime, broken.shown_size()),
                (0, None, None)
            );
        }
        assert_eq!(
            db.name(find(&entries, "broken.pdf").mime),
            "application/pdf"
        );
    }

    #[test]
    fn hidden_entries_are_listed_and_flagged() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path();
        for name in [
            ".profile",
            "draft.txt~",
            "secret.txt",
            "desktop.ini",
            "visible.txt",
            "a~b",
        ] {
            write(&path.join(name), 1);
        }
        fs::create_dir(path.join(".cache")).unwrap();
        fs::create_dir(path.join("snap")).unwrap();
        // Whole lines only: no patterns, no trimming, no comments.
        fs::write(
            path.join(".hidden"),
            "secret.txt\nsnap\n*.ini\n visible.txt\n# a~b\n\nmissing\n",
        )
        .unwrap();

        let (entries, result) = listing(scan(path, &fixture_db()));
        assert_eq!(result, Ok(()));
        let hidden: Vec<&str> = entries
            .iter()
            .filter(|entry| entry.is_hidden())
            .map(|entry| &*entry.display)
            .collect();
        assert_eq!(
            hidden,
            [
                ".cache",
                ".hidden",
                ".profile",
                "draft.txt~",
                "secret.txt",
                "snap"
            ]
        );
        assert_eq!(entries.len(), 9);
    }

    #[test]
    fn an_outsized_hidden_file_is_read_in_part() {
        let dir = tempfile::tempdir().unwrap();
        let mut text = String::from("first\n");
        while text.len() < HIDDEN_FILE_LIMIT as usize - 3 {
            text.push_str("filler\n");
        }
        text.push_str("cut-off\nbeyond\n");
        fs::write(dir.path().join(".hidden"), text).unwrap();
        let hidden = read_hidden_file(dir.path());
        assert!(hidden.contains(&b"first"[..]));
        assert!(!hidden.contains(&b"cut-off"[..]) && !hidden.contains(&b"cut"[..]));
        assert!(!hidden.contains(&b"beyond"[..]));
        assert!(read_hidden_file(&dir.path().join("missing")).is_empty());
    }

    /// A `.hidden` that is no file lists nothing, at once: a FIFO, read, would wait for a writer
    /// for ever, and the folder with it. A link to a file is read as the file.
    #[test]
    fn a_hidden_file_that_is_no_file_is_skipped() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path();
        let fifo = path.join("fifo");
        rustix::fs::mkfifoat(rustix::fs::CWD, &fifo, rustix::fs::Mode::RUSR).unwrap();
        fs::create_dir(path.join("sub")).unwrap();
        fs::write(path.join("list"), "secret.txt\n").unwrap();
        let cases = [
            ("fifo", HashSet::new()),
            ("sub", HashSet::new()),
            ("list", HashSet::from([b"secret.txt".to_vec()])),
        ];
        for (target, listed) in cases {
            let _ = fs::remove_file(path.join(HIDDEN_FILE));
            symlink(target, path.join(HIDDEN_FILE)).unwrap();
            // On a thread of its own, so that a read that blocks fails the test rather than
            // hanging it.
            let (done, read) = std::sync::mpsc::channel();
            let dir = path.to_owned();
            thread::spawn(move || done.send(read_hidden_file(&dir)));
            let hidden = read.recv_timeout(Duration::from_secs(5));
            assert_eq!(hidden, Ok(listed), "{target}");
        }
        fs::remove_file(path.join(HIDDEN_FILE)).unwrap();
        fs::rename(&fifo, path.join(HIDDEN_FILE)).unwrap();
        let (entries, result) = listing(scan(path, &fixture_db()));
        assert_eq!(result, Ok(()));
        assert_eq!(entries.len(), 3);
    }

    #[test]
    fn names_are_kept_as_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let name = OsStr::from_bytes(b"caf\xe9 \xe2\x80\xaegnp.exe.png");
        write(&dir.path().join(name), 3);
        let (entries, _) = listing(scan(dir.path(), &fixture_db()));
        assert_eq!(&*entries[0].name, name);
        assert_eq!(&*entries[0].display, "caf\u{FFFD} \u{FFFD}gnp.exe.png");
    }

    #[test]
    fn unreadable_folders_fail_with_the_reason() {
        let dir = tempfile::tempdir().unwrap();
        let locked = dir.path().join("locked");
        fs::create_dir(&locked).unwrap();
        write(&locked.join("inside"), 1);
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();
        let privileged = ignores_permissions(&locked);

        // The folder itself is listed as usual in its parent.
        let (entries, _) = listing(scan(dir.path(), &fixture_db()));
        let entry = find(&entries, "locked");
        assert_eq!((entry.kind, entry.flags), (Kind::Dir, EntryFlags::empty()));

        let events = scan(&locked, &fixture_db());
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o755)).unwrap();
        if privileged {
            eprintln!("running with permission overrides (root?): chmod 000 tested nothing");
            return;
        }
        let (entries, result) = listing(events);
        assert!(entries.is_empty());
        assert_eq!(result, Err(ScanError::PermissionDenied));
        assert_eq!(
            ScanError::PermissionDenied.to_string(),
            "You don't have permission to view this folder"
        );
    }

    #[test]
    fn a_folder_that_can_be_read_but_not_searched_lists_bare_names() {
        let dir = tempfile::tempdir().unwrap();
        write(&dir.path().join("file.pdf"), 10);
        fs::create_dir(dir.path().join("sub")).unwrap();
        fs::write(dir.path().join(".hidden"), "sub\n").unwrap();
        // r--: names can be read, their metadata cannot.
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o444)).unwrap();
        let privileged = fs::metadata(dir.path().join("file.pdf")).is_ok();
        let db = fixture_db();
        let events = scan(dir.path(), &db);
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o755)).unwrap();
        if privileged {
            eprintln!("running with permission overrides (root?): chmod 444 tested nothing");
            return;
        }
        let (entries, result) = listing(events);
        assert_eq!(result, Ok(()));
        let file = find(&entries, "file.pdf");
        assert_eq!(
            (file.kind, file.flags),
            (Kind::File, EntryFlags::UNREADABLE)
        );
        assert_eq!((file.size, file.mtime, file.shown_size()), (0, None, None));
        assert_eq!(db.name(file.mime), "application/pdf");
        let sub = find(&entries, "sub");
        assert_eq!((sub.kind, sub.mime), (Kind::Dir, MimeId::DIRECTORY));
        // `.hidden` cannot be opened either.
        assert_eq!(sub.flags, EntryFlags::UNREADABLE);
    }

    #[test]
    fn missing_folders_and_files_fail_with_the_reason() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("file");
        write(&file, 1);
        let db = fixture_db();
        let (entries, result) = listing(scan(&dir.path().join("gone"), &db));
        assert!(entries.is_empty());
        assert_eq!(result, Err(ScanError::NotFound));
        let (_, result) = listing(scan(&file, &db));
        assert_eq!(result, Err(ScanError::NotADirectory));
        let error = ScanError::from(io::Error::from_raw_os_error(5));
        assert!(matches!(&error, ScanError::Other(text) if text.contains("Input/output error")));
        assert!(error
            .to_string()
            .starts_with("This folder cannot be read: "));
    }

    #[test]
    fn large_folders_come_in_batches() {
        let dir = tempfile::tempdir().unwrap();
        for i in 0..1000 {
            write(&dir.path().join(format!("file{i}.txt")), i % 7);
        }
        let events = scan(dir.path(), &fixture_db());
        let batches = events
            .iter()
            .filter(|event| matches!(event, ScanEvent::Batch(..)))
            .count();
        assert!(
            batches >= 1000usize.div_ceil(BATCH_LEN),
            "{batches} batches"
        );
        assert!(matches!(events.last(), Some(ScanEvent::Done(7, Ok(())))));
        let (entries, _) = listing(events);
        assert_eq!(entries.len(), 1000);
        let names: HashSet<_> = entries.iter().map(|entry| entry.name.clone()).collect();
        assert_eq!(names.len(), 1000);
    }

    #[test]
    fn an_empty_folder_is_done_at_once() {
        let dir = tempfile::tempdir().unwrap();
        let events = scan(dir.path(), &fixture_db());
        assert!(
            matches!(events[..], [ScanEvent::Done(7, Ok(()))]),
            "{events:?}"
        );
    }

    /// A folder of `count` empty files.
    fn folder_of(count: usize) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        for i in 0..count {
            write(&dir.path().join(i.to_string()), 0);
        }
        dir
    }

    #[test]
    fn a_cancelled_scan_sends_nothing_more() {
        let dir = folder_of(1000);
        let cancel = Arc::new(AtomicBool::new(true));
        let events = spawn(dir.path().to_owned(), fixture_db(), 1, cancel);
        assert_eq!(block_on_stream(events).count(), 0);
    }

    #[test]
    fn a_dropped_receiver_stops_the_scan_at_the_next_entry() {
        let dir = folder_of(1000);
        let (events, receiver) = mpsc::unbounded();
        drop(receiver);
        let scan = Scan {
            dir: dir.path().to_owned(),
            mime: fixture_db(),
            generation: 1,
            cancel: not_cancelled(),
            events,
        };
        assert_eq!(scan.run(), Outcome::Cancelled);
    }

    #[test]
    fn a_dropped_receiver_ends_the_thread() {
        let dir = folder_of(1000);
        let db = fixture_db();
        drop(spawn(
            dir.path().to_owned(),
            Arc::clone(&db),
            1,
            not_cancelled(),
        ));
        // The thread holds the database until it ends.
        let deadline = Instant::now() + Duration::from_secs(10);
        while Arc::strong_count(&db) > 1 {
            assert!(
                Instant::now() < deadline,
                "the scan thread is still running"
            );
            thread::sleep(Duration::from_millis(1));
        }
    }

    #[test]
    fn completion_lists_names_and_folders() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path();
        fs::create_dir(path.join("Documents")).unwrap();
        write(&path.join("Downloads.txt"), 1);
        symlink("Documents", path.join("docs")).unwrap();
        symlink("missing", path.join("dangling")).unwrap();
        let mut names = block_on_names(spawn_names(path.to_owned()));
        names.sort();
        let names: Vec<(&str, bool)> = names
            .iter()
            .map(|(name, dir)| (name.to_str().unwrap(), *dir))
            .collect();
        assert_eq!(
            names,
            [
                ("Documents", true),
                ("Downloads.txt", false),
                ("dangling", false),
                ("docs", true)
            ]
        );
        assert!(block_on_names(spawn_names(path.join("missing"))).is_empty());

        let many = folder_of(50);
        assert_eq!(list_names(many.path(), 20).len(), 20);
    }

    fn block_on_names(receiver: oneshot::Receiver<Vec<(OsString, bool)>>) -> Vec<(OsString, bool)> {
        iced::futures::executor::block_on(receiver).unwrap()
    }

    #[test]
    fn an_entry_read_by_name_is_as_listed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path();
        write(&path.join("photo.png"), 12);
        fs::create_dir(path.join(".config")).unwrap();
        symlink("photo.png", path.join("link")).unwrap();
        symlink("missing", path.join("dangling")).unwrap();
        fs::write(path.join(HIDDEN_FILE), "photo.png\n").unwrap();
        let db = fixture_db();
        let hidden = read_hidden_file(path);
        let (listed, _) = listing(scan(path, &db));
        for entry in &listed {
            let read = read_named(path, entry.name.to_os_string(), &hidden, &db).unwrap();
            let mut read = read.unwrap_or_else(|| panic!("{:?} not read", entry.name));
            read.id = entry.id;
            assert_eq!(&read, entry);
        }
        let photo = find(&listed, "photo.png");
        assert_eq!(photo.flags, EntryFlags::HIDDEN);
        assert_eq!(
            find(&listed, "dangling").flags,
            EntryFlags::SYMLINK | EntryFlags::BROKEN
        );
        assert_eq!(read_named(path, "gone".into(), &hidden, &db).unwrap(), None);
    }

    #[test]
    fn scan_errors_name_the_problem() {
        assert_eq!(
            ScanError::NotFound.to_string(),
            "This folder no longer exists"
        );
        assert_eq!(ScanError::NotADirectory.to_string(), "This is not a folder");
        let not_found = io::Error::from(io::ErrorKind::NotFound);
        assert_eq!(ScanError::from(not_found), ScanError::NotFound);
    }
}
