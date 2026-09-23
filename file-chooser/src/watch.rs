//! Following the folder on show while the dialog is open (04 FC-11).
//!
//! A folder changes under an open dialog: a download finishes, the application saves the file
//! the user is about to pick, another program deletes one. [`spawn`] watches the folder with
//! inotify on a thread of its own and reports what changed, so the list follows without the
//! user pressing F5.
//!
//! Changes come in bursts: a program writes a file in many small writes, a copy creates files by
//! the dozen, and every report costs the model a pass over the list. So the watch gathers what
//! happens in the [`DEBOUNCE`] after the first event and reports it at once: each name that
//! changed, with its entry read again as the scan reads it ([`scan::read_named`]), or gone.
//! Under a steady stream of changes (a download writing its file) the list is brought up to date
//! once every [`DEBOUNCE`], no more often.
//!
//! What names cannot tell is reported as [`WatchEvent::Rescan`], for the dialog to list the
//! whole folder again: more than [`MAX_CHANGES`] names in one burst (a big copy; one listing is
//! cheaper than a `stat` per name, and bounds what the watch holds), events the kernel dropped
//! when its queue overflowed, a change to the folder's `.hidden` file, which hides other
//! entries, and the folder itself deleted, moved or unmounted.
//!
//! A watch covers one folder. The dialog starts one for each folder it opens, and drops the one
//! before, which ends its thread, as ending the dialog does.

use std::collections::HashSet;
use std::ffi::{CStr, OsStr, OsString};
use std::io;
use std::mem::MaybeUninit;
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use iced::futures::channel::mpsc;
use rustix::event::{PollFd, PollFlags, Timespec};
use rustix::fs::inotify::{self, CreateFlags, ReadFlags, WatchFlags};
use rustix::io::Errno;
use tracing::{debug, warn};

use crate::mime::MimeDb;
use crate::model::entry::Entry;
use crate::scan;

/// How long a watch gathers changes after the first before it reports them: long enough for a
/// program's burst of writes to come as one report, short enough for the list to follow at once
/// to the eye.
pub const DEBOUNCE: Duration = Duration::from_millis(150);

/// The most names a report holds. More in one burst (a copy into the folder, a build) is a
/// rescan.
pub const MAX_CHANGES: usize = 256;

/// What a watch hears of: entries created, deleted, renamed in or out, written or touched (the
/// list shows sizes and times), and the folder itself deleted or moved. Files that were deleted
/// but are still open are not heard of any more (`EXCL_UNLINK`): they are no longer in the
/// folder.
const WATCHED: WatchFlags = WatchFlags::CREATE
    .union(WatchFlags::DELETE)
    .union(WatchFlags::MOVED_FROM)
    .union(WatchFlags::MOVED_TO)
    .union(WatchFlags::MODIFY)
    .union(WatchFlags::ATTRIB)
    .union(WatchFlags::DELETE_SELF)
    .union(WatchFlags::MOVE_SELF)
    .union(WatchFlags::EXCL_UNLINK)
    .union(WatchFlags::ONLYDIR);

/// The size of the buffer events are read into: a few dozen events with long names. A read into
/// less than one event with a name of the longest length fails.
const BUFFER_LEN: usize = 8192;

/// What a watch reports. Every event carries the generation the watch was started with, so the
/// model can drop what the watch of a folder it left sent before it stopped.
#[derive(Debug)]
pub enum WatchEvent {
    /// Entries of the folder changed.
    Changed(u64, Vec<Change>),
    /// The folder changed more, or otherwise, than names tell: list it again.
    Rescan(u64),
}

/// What became of an entry of the folder.
#[derive(Clone, Debug, PartialEq)]
pub enum Change {
    /// It is new, or it changed, and this is what it is now. Its id means nothing: the model
    /// numbers it.
    Entry(Entry),
    /// There is no entry of this name any more.
    Gone(OsString),
}

impl Change {
    /// The entry's name, and the entry if it is there.
    pub fn into_parts(self) -> (Box<OsStr>, Option<Entry>) {
        match self {
            Change::Entry(entry) => (entry.name.clone(), Some(entry)),
            Change::Gone(name) => (name.into_boxed_os_str(), None),
        }
    }
}

/// A folder's watch, which runs until this is dropped.
pub struct Watch {
    inotify: Arc<OwnedFd>,
    /// The watch descriptor of the folder.
    wd: i32,
    stop: Arc<AtomicBool>,
}

impl Drop for Watch {
    /// Stops the watch: its thread sends nothing more and ends. Removing the watch queues an
    /// `IN_IGNORED` event, which wakes the thread wherever it waits to see `stop`. When the
    /// kernel removed the watch already (the folder is gone), the thread has ended already.
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        let _ = inotify::remove_watch(&*self.inotify, self.wd);
    }
}

/// Watches `dir` from now on, on a new thread, and reports its changes as [`WatchEvent`]s
/// numbered `generation`, the changed entries read with `mime`, until the [`Watch`] or the
/// receiver is dropped, or the folder goes away.
///
/// Fails when the folder cannot be watched: it is missing or unreadable, which its scan tells
/// the user, or the user's inotify instances or watches are used up (`fs.inotify.max_user_*`),
/// when the list does without.
pub fn spawn(
    dir: PathBuf,
    mime: Arc<MimeDb>,
    generation: u64,
) -> io::Result<(Watch, mpsc::UnboundedReceiver<WatchEvent>)> {
    let inotify = inotify::init(CreateFlags::CLOEXEC | CreateFlags::NONBLOCK)?;
    let wd = inotify::add_watch(&inotify, dir.as_path(), WATCHED)?;
    let inotify = Arc::new(inotify);
    let stop = Arc::new(AtomicBool::new(false));
    let (events, receiver) = mpsc::unbounded();
    let watcher = Watcher {
        dir,
        mime,
        generation,
        inotify: Arc::clone(&inotify),
        stop: Arc::clone(&stop),
        events,
    };
    thread::Builder::new()
        .name("watch".into())
        .spawn(move || watcher.run())?;
    Ok((Watch { inotify, wd, stop }, receiver))
}

/// One folder's watch: the thread's state.
struct Watcher {
    dir: PathBuf,
    mime: Arc<MimeDb>,
    generation: u64,
    inotify: Arc<OwnedFd>,
    stop: Arc<AtomicBool>,
    events: mpsc::UnboundedSender<WatchEvent>,
}

impl Watcher {
    fn run(self) {
        let mut buffer = vec![MaybeUninit::uninit(); BUFFER_LEN];
        let mut reader = inotify::Reader::new(self.inotify.as_fd(), &mut buffer);
        // What the scan reads too: the names of other entries it hides.
        let mut hidden = scan::read_hidden_file(&self.dir);
        while let Some(burst) = self.gather(&mut reader) {
            if !self.report(burst, &mut hidden) {
                break;
            }
        }
        debug!(dir = %self.dir.display(), "folder no longer watched");
    }

    /// Whether the watch is to stop: it was dropped, or nobody listens any more.
    fn stopped(&self) -> bool {
        self.stop.load(Ordering::Relaxed) || self.events.is_closed()
    }

    /// Waits for the next burst of changes and gathers it: whatever happens in the
    /// [`DEBOUNCE`] after the first event, or up to the event that ended the watch. `None` when
    /// the watch is to stop, or inotify failed.
    fn gather(&self, reader: &mut inotify::Reader<'_, BorrowedFd<'_>>) -> Option<Burst> {
        let mut burst = Burst::default();
        let mut deadline: Option<Instant> = None;
        loop {
            let timeout =
                deadline.map(|deadline| deadline.saturating_duration_since(Instant::now()));
            if let Err(err) = wait(self.inotify.as_fd(), timeout) {
                warn!(dir = %self.dir.display(), "cannot wait for changes to the folder: {err}");
                return None;
            }
            // Every event queued, also once the time is up: the burst takes what came in it.
            loop {
                match reader.next() {
                    Ok(event) => burst.add(event.events(), event.file_name()),
                    Err(Errno::AGAIN) => break,
                    Err(Errno::INTR) => {}
                    Err(err) => {
                        warn!(dir = %self.dir.display(), "cannot read the folder's changes: {err}");
                        return None;
                    }
                }
            }
            if self.stopped() {
                return None;
            }
            match deadline {
                _ if burst.ended => return Some(burst),
                None if !burst.is_empty() => deadline = Some(Instant::now() + DEBOUNCE),
                Some(deadline) if Instant::now() >= deadline => return Some(burst),
                _ => {}
            }
        }
    }

    /// Reports `burst`: the entries of its names read again, or a rescan. False when the watch
    /// is to stop: it ended, it was dropped, or nobody listens any more.
    fn report(&self, burst: Burst, hidden: &mut HashSet<Vec<u8>>) -> bool {
        let changes = if burst.rescan {
            None
        } else {
            self.read_changes(burst.names, hidden)
        };
        if self.stopped() {
            return false;
        }
        let event = match changes {
            Some(changes) => {
                debug!(dir = %self.dir.display(), changes = changes.len(), "folder changed");
                WatchEvent::Changed(self.generation, changes)
            }
            None => {
                debug!(dir = %self.dir.display(), "folder changed: to be listed again");
                // The listing reads `.hidden` again, and the watch with it.
                *hidden = scan::read_hidden_file(&self.dir);
                WatchEvent::Rescan(self.generation)
            }
        };
        self.events.unbounded_send(event).is_ok() && !burst.ended
    }

    /// The entries called `names` read again. `None` when one cannot be read (a folder the user
    /// may list but not search): only a listing tells what it is. `None` too when the watch is
    /// to stop.
    fn read_changes(
        &self,
        names: HashSet<OsString>,
        hidden: &HashSet<Vec<u8>>,
    ) -> Option<Vec<Change>> {
        let mut changes = Vec::with_capacity(names.len());
        for name in names {
            if self.stopped() {
                return None;
            }
            let change = match scan::read_named(&self.dir, name.clone(), hidden, &self.mime) {
                Ok(Some(entry)) => Change::Entry(entry),
                Ok(None) => Change::Gone(name),
                Err(err) => {
                    debug!(dir = %self.dir.display(), ?name, "cannot read a changed entry: {err}");
                    return None;
                }
            };
            changes.push(change);
        }
        Some(changes)
    }
}

/// Waits until `inotify` has events to read, or `timeout` has passed (`None`: for ever). A
/// signal ends the wait early.
fn wait(inotify: BorrowedFd<'_>, timeout: Option<Duration>) -> rustix::io::Result<()> {
    let timeout = timeout
        .map(Timespec::try_from)
        .transpose()
        .map_err(|_| Errno::INVAL)?;
    let mut fds = [PollFd::from_borrowed_fd(inotify, PollFlags::IN)];
    match rustix::event::poll(&mut fds, timeout.as_ref()) {
        Ok(_) | Err(Errno::INTR) => Ok(()),
        Err(err) => Err(err),
    }
}

/// What happened to the folder in one burst of events.
#[derive(Debug, Default)]
struct Burst {
    /// The names of the entries that changed, while there are at most [`MAX_CHANGES`] and the
    /// burst is no rescan.
    names: HashSet<OsString>,
    /// The folder is to be listed again whole.
    rescan: bool,
    /// The watch has ended: the folder is gone, and nothing more will be heard of it.
    ended: bool,
}

impl Burst {
    /// Whether nothing worth a report happened.
    fn is_empty(&self) -> bool {
        !self.rescan && self.names.is_empty()
    }

    /// Adds an event of `mask` about the entry called `name`, or about the folder itself.
    ///
    /// The folder deleted or unmounted ends the watch (the kernel removes it, `IN_IGNORED`), and
    /// so does the folder moved: the watch follows it, away from the path the dialog shows.
    /// Either way the path now names another folder, or none. Events about the folder that end
    /// nothing (its own time or mode changed) tell nothing about its entries.
    fn add(&mut self, mask: ReadFlags, name: Option<&CStr>) {
        let name = name.map(|name| OsStr::from_bytes(name.to_bytes()));
        self.ended |= mask.intersects(ReadFlags::IGNORED | ReadFlags::MOVE_SELF);
        self.rescan |= self.ended
            || mask.intersects(
                ReadFlags::DELETE_SELF | ReadFlags::UNMOUNT | ReadFlags::QUEUE_OVERFLOW,
            )
            || name == Some(OsStr::new(scan::HIDDEN_FILE));
        if let Some(name) = name.filter(|_| !self.rescan) {
            self.names.insert(name.to_owned());
            self.rescan = self.names.len() > MAX_CHANGES;
        }
        if self.rescan {
            self.names.clear();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::ffi::CString;
    use std::fs;
    use std::path::Path;

    use iced::futures::channel::mpsc::TryRecvError;
    use skarn_file_chooser::ipc::{FsPath, Request, RequestKind};

    use crate::model::entry::{EntryFlags, EntryId, Kind};
    use crate::model::fsprobe::RealFs;
    use crate::model::keys::{KeyCode, KeyPress, Mods};
    use crate::model::{Effect, Env, Model};
    use crate::places::Places;
    use crate::scan::ScanEvent;
    use crate::state_store::AppMemory;

    /// How long a test waits for what a watch or a scan sends: far longer than it takes.
    const PATIENCE: Duration = Duration::from_secs(10);

    fn fixture_db() -> Arc<MimeDb> {
        Arc::new(MimeDb::fixture())
    }

    /// The next event of `events`; `None` when the watch ended. Panics after [`PATIENCE`].
    fn next<T>(events: &mut mpsc::UnboundedReceiver<T>) -> Option<T> {
        let deadline = Instant::now() + PATIENCE;
        loop {
            match events.try_recv() {
                Ok(event) => return Some(event),
                Err(TryRecvError::Closed) => return None,
                Err(TryRecvError::Empty) => {
                    assert!(Instant::now() < deadline, "nothing came");
                    thread::sleep(Duration::from_millis(5));
                }
            }
        }
    }

    /// The changes the next event of `events` reports, of generation 3, sorted by name.
    fn report(events: &mut mpsc::UnboundedReceiver<WatchEvent>) -> Vec<Change> {
        match next(events) {
            Some(WatchEvent::Changed(3, mut changes)) => {
                changes.sort_by(|a, b| name_of(a).cmp(name_of(b)));
                changes
            }
            other => panic!("not a change: {other:?}"),
        }
    }

    fn name_of(change: &Change) -> &OsStr {
        match change {
            Change::Entry(entry) => &entry.name,
            Change::Gone(name) => name,
        }
    }

    /// `change`, which must be an entry, and its name, kind and size.
    fn entry(change: &Change) -> (&str, Kind, u64) {
        match change {
            Change::Entry(entry) => (entry.name.to_str().unwrap(), entry.kind, entry.size),
            Change::Gone(name) => panic!("{name:?} is gone"),
        }
    }

    fn gone(name: &str) -> Change {
        Change::Gone(name.into())
    }

    fn watch(dir: &Path) -> (Watch, mpsc::UnboundedReceiver<WatchEvent>) {
        spawn(dir.to_owned(), fixture_db(), 3).unwrap()
    }

    #[test]
    fn new_changed_renamed_and_deleted_entries_are_reported() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path();
        fs::write(path.join("old.txt"), "x").unwrap();
        let (_watch, mut events) = watch(path);

        fs::write(path.join("new.png"), "12345").unwrap();
        let changes = report(&mut events);
        assert_eq!(changes.len(), 1);
        assert_eq!(entry(&changes[0]), ("new.png", Kind::File, 5));
        let Change::Entry(new) = &changes[0] else {
            unreachable!()
        };
        assert_eq!(fixture_db().name(new.mime), "image/png");

        fs::write(path.join("old.txt"), "longer").unwrap();
        assert_eq!(entry(&report(&mut events)[0]), ("old.txt", Kind::File, 6));

        // A rename is the one name gone and the other there, in one report.
        fs::rename(path.join("old.txt"), path.join("renamed.txt")).unwrap();
        let changes = report(&mut events);
        assert_eq!(changes[0], gone("old.txt"));
        assert_eq!(entry(&changes[1]), ("renamed.txt", Kind::File, 6));

        fs::create_dir(path.join("folder")).unwrap();
        assert_eq!(entry(&report(&mut events)[0]), ("folder", Kind::Dir, 0));
        fs::remove_file(path.join("new.png")).unwrap();
        assert_eq!(report(&mut events), [gone("new.png")]);
        // An entry made and deleted within one burst is reported gone.
        fs::write(path.join(".tmp"), "").unwrap();
        fs::remove_file(path.join(".tmp")).unwrap();
        assert_eq!(report(&mut events), [gone(".tmp")]);
        // Hidden by its name, as the scan hides it.
        fs::write(path.join("backup~"), "").unwrap();
        let Change::Entry(backup) = &report(&mut events)[0] else {
            panic!("backup~ is gone")
        };
        assert_eq!(backup.flags, EntryFlags::HIDDEN);
        // Entries of a subfolder are not the folder's.
        fs::write(path.join("folder/inside"), "").unwrap();
        fs::write(path.join("last"), "").unwrap();
        let changes = report(&mut events);
        let names: Vec<&OsStr> = changes.iter().map(name_of).collect();
        assert!(names.contains(&OsStr::new("last")), "{names:?}");
        assert!(!names.contains(&OsStr::new("inside")), "{names:?}");
    }

    #[test]
    fn a_burst_of_changes_is_reported_once() {
        let dir = tempfile::tempdir().unwrap();
        let (_watch, mut events) = watch(dir.path());
        let start = Instant::now();
        // Each file is created, written to and closed: three events, one entry.
        for i in 0..5 {
            fs::write(dir.path().join(format!("{i}.txt")), "x").unwrap();
        }
        let written = start.elapsed();
        let first = report(&mut events);
        assert!(start.elapsed() >= DEBOUNCE);
        let mut names: HashSet<String> = first
            .iter()
            .map(|change| entry(change).0.to_owned())
            .collect();
        // All in one report, unless writing took longer than the watch gathers, which it
        // should never.
        if written < DEBOUNCE {
            assert_eq!(first.len(), 5, "{first:?}");
        }
        while names.len() < 5 {
            names.extend(
                report(&mut events)
                    .iter()
                    .map(|change| entry(change).0.to_owned()),
            );
        }
        assert_eq!(names.len(), 5);
    }

    #[test]
    fn what_names_cannot_tell_is_a_rescan() {
        let dir = tempfile::tempdir().unwrap();
        let (_watch, mut events) = watch(dir.path());
        // `.hidden` hides other entries.
        fs::write(dir.path().join(scan::HIDDEN_FILE), "a\n").unwrap();
        assert!(matches!(next(&mut events), Some(WatchEvent::Rescan(3))));
    }

    #[test]
    fn bursts_beyond_the_limit_and_self_events_are_rescans() {
        let name = |i: usize| CString::new(i.to_string()).unwrap();
        let mut burst = Burst::default();
        for i in 0..MAX_CHANGES {
            burst.add(ReadFlags::CREATE, Some(name(i).as_c_str()));
        }
        burst.add(ReadFlags::MODIFY, Some(name(0).as_c_str()));
        assert_eq!((burst.names.len(), burst.rescan), (MAX_CHANGES, false));
        burst.add(ReadFlags::CREATE, Some(name(MAX_CHANGES).as_c_str()));
        assert!(burst.rescan && burst.names.is_empty() && !burst.ended);
        burst.add(ReadFlags::CREATE, Some(name(MAX_CHANGES + 1).as_c_str()));
        assert!(burst.names.is_empty());

        let mut burst = Burst::default();
        burst.add(ReadFlags::ATTRIB | ReadFlags::ISDIR, None);
        assert!(burst.is_empty());
        burst.add(ReadFlags::QUEUE_OVERFLOW, None);
        assert!(burst.rescan && !burst.ended);
        for ending in [ReadFlags::IGNORED, ReadFlags::MOVE_SELF] {
            let mut burst = Burst::default();
            burst.add(ending, None);
            assert!(burst.rescan && burst.ended, "{ending:?}");
        }
    }

    #[test]
    fn a_deleted_folder_is_a_rescan_and_ends_the_watch() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("folder");
        fs::create_dir(&folder).unwrap();
        fs::write(folder.join("file"), "").unwrap();
        let (_watch, mut events) = watch(&folder);
        fs::remove_dir_all(&folder).unwrap();
        // The file's deletion may come first, in a report of its own.
        let mut event = next(&mut events);
        if let Some(WatchEvent::Changed(3, changes)) = &event {
            assert_eq!(changes, &[gone("file")]);
            event = next(&mut events);
        }
        assert!(matches!(event, Some(WatchEvent::Rescan(3))), "{event:?}");
        assert!(next(&mut events).is_none());
    }

    #[test]
    fn a_moved_folder_is_a_rescan_and_ends_the_watch() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("folder");
        fs::create_dir(&folder).unwrap();
        let (_watch, mut events) = watch(&folder);
        fs::rename(&folder, dir.path().join("elsewhere")).unwrap();
        assert!(matches!(next(&mut events), Some(WatchEvent::Rescan(3))));
        assert!(next(&mut events).is_none());
    }

    #[test]
    fn a_dropped_watch_ends_its_thread() {
        let dir = tempfile::tempdir().unwrap();
        let db = fixture_db();
        let (watch, mut events) = spawn(dir.path().to_owned(), Arc::clone(&db), 3).unwrap();
        // Waiting for an event, the thread holds the database.
        assert_eq!(Arc::strong_count(&db), 2);
        drop(watch);
        assert!(next(&mut events).is_none());
        let deadline = Instant::now() + PATIENCE;
        while Arc::strong_count(&db) > 1 {
            assert!(
                Instant::now() < deadline,
                "the watch thread is still running"
            );
            thread::sleep(Duration::from_millis(1));
        }

        // Dropping the receiver in the middle of a burst ends it too.
        let (_watch, events) = spawn(dir.path().to_owned(), Arc::clone(&db), 3).unwrap();
        fs::write(dir.path().join("later"), "").unwrap();
        drop(events);
        let deadline = Instant::now() + PATIENCE;
        while Arc::strong_count(&db) > 1 {
            assert!(
                Instant::now() < deadline,
                "the watch thread is still running"
            );
            thread::sleep(Duration::from_millis(1));
        }
    }

    #[test]
    fn folders_that_cannot_be_watched_are_errors() {
        let dir = tempfile::tempdir().unwrap();
        let missing = spawn(dir.path().join("missing"), fixture_db(), 1)
            .err()
            .unwrap();
        assert_eq!(missing.kind(), io::ErrorKind::NotFound);
        let file = dir.path().join("file");
        fs::write(&file, "").unwrap();
        let file = spawn(file, fixture_db(), 1).err().unwrap();
        assert_eq!(file.kind(), io::ErrorKind::NotADirectory);
    }

    /// The acceptance test of 04 FC-11: a dialog open on a folder of the disk, its folder
    /// listed and watched as the dialog does it, a file appearing in the folder, and the list
    /// following, the selection and the cursor where the user left them.
    #[test]
    fn a_file_that_appears_while_the_dialog_is_open_is_listed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path();
        for name in ["b.txt", "d.txt", "f.txt"] {
            fs::write(path.join(name), "x").unwrap();
        }
        let db = fixture_db();
        let mut request = Request::new(RequestKind::OpenFile);
        request.options.multiple = Some(true);
        request.options.current_folder = Some(FsPath::Utf8(path.to_str().unwrap().into()));
        let env = Env {
            home: path.to_owned(),
            places: Places::default(),
            mime: Arc::clone(&db),
            fs: Box::new(RealFs),
        };
        let (mut model, effects) = Model::new(&request, env, &AppMemory::default());

        // What the dialog's glue does with the first effects: the watch first, then the scan.
        let Effect::Watch {
            dir: watched,
            generation,
        } = &effects[0]
        else {
            panic!("no watch first: {effects:?}");
        };
        assert_eq!(watched, path);
        let (_watch, mut changes) = spawn(watched.clone(), Arc::clone(&db), *generation).unwrap();
        let Effect::StartScan {
            dir: listed,
            generation: scan,
        } = &effects[1]
        else {
            panic!("no scan: {effects:?}");
        };
        let cancel = Arc::new(AtomicBool::new(false));
        let mut scan = scan::spawn(listed.clone(), Arc::clone(&db), *scan, cancel);
        while let Some(event) = next(&mut scan) {
            match event {
                ScanEvent::Batch(generation, entries) => {
                    model.scan_batch(generation, entries);
                }
                ScanEvent::Done(generation, result) => {
                    model.scan_done(generation, result);
                }
            }
        }
        let rows = |model: &Model| -> Vec<String> {
            let rows = model.rows().iter();
            rows.map(|&id| model.entry(id).display.to_string())
                .collect()
        };
        assert_eq!(rows(&model), ["b.txt", "d.txt", "f.txt"]);
        // The user selects d.txt and f.txt: Down from the cursor on the first row, then
        // Shift+Down.
        let now = Instant::now();
        model.key(KeyPress::new(KeyCode::Down), now);
        model.key(KeyPress::new(KeyCode::Down).with(Mods::SHIFT), now);
        let selected = |model: &Model| -> Vec<EntryId> {
            let rows = model.rows().iter().copied();
            rows.filter(|&id| model.is_selected(id)).collect()
        };
        let before = selected(&model);
        assert_eq!(before.len(), 2);

        fs::write(path.join("a.txt"), "new").unwrap();
        match next(&mut changes) {
            Some(WatchEvent::Changed(generation, changes)) => {
                model.entries_changed(generation, changes);
            }
            other => panic!("not a change: {other:?}"),
        }
        assert_eq!(rows(&model), ["a.txt", "b.txt", "d.txt", "f.txt"]);
        assert_eq!(model.entry(model.rows()[0]).size, 3);
        // The same entries, with the same ids.
        assert_eq!(selected(&model), before);
        assert_eq!(model.cursor(), Some(before[1]));
        let accepted = model.accept();
        let Some(Effect::Finish(response)) = accepted.first() else {
            panic!("no answer: {accepted:?}");
        };
        let uris = response.results.uris.as_ref().unwrap();
        assert!(
            uris[0].ends_with("/d.txt") && uris[1].ends_with("/f.txt"),
            "{uris:?}"
        );
    }
}
