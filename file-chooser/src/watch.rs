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
//! entries, and the folder itself deleted, moved, replaced or unmounted.
//!
//! A watch follows the folder at a path rather than the folder that was there first. When that
//! folder goes (`rm -rf build && mkdir build`, `mv dist dist.old && mv dist.new dist`, a rename
//! over it), the watch lets go of it, so a folder moved away is heard of no more, watches the
//! folder the path names now in its place, and reports a rescan: the dialog lists what is there,
//! or says the folder is gone. When the path names no folder, the watch waits for one: it watches
//! the nearest folder up the path that is there for the next one down to be made or moved in,
//! and reports another rescan once the folder is back and watched. The user never has to press
//! F5 for a folder that went and came back.
//!
//! The dialog starts a watch for each folder it opens, and drops the one before, which ends its
//! thread, as ending the dialog does.

use std::collections::HashSet;
use std::ffi::{CStr, OsStr, OsString};
use std::io;
use std::mem::MaybeUninit;
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use iced::futures::channel::mpsc;
use rustix::event::{eventfd, EventfdFlags, PollFd, PollFlags, Timespec};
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

/// What a watch waiting for its folder hears of in the nearest folder up the path: entries made
/// or moved in, one of which may be the next folder down, and that folder itself deleted or
/// moved, which sends the wait further up. Its end and unmounting come unasked.
const AWAITED: WatchFlags = WatchFlags::CREATE
    .union(WatchFlags::MOVED_TO)
    .union(WatchFlags::DELETE_SELF)
    .union(WatchFlags::MOVE_SELF)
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
    /// An eventfd that wakes the thread wherever it waits, to see `stop`.
    wake: Arc<OwnedFd>,
    stop: Arc<AtomicBool>,
}

impl Drop for Watch {
    /// Stops the watch: its thread sends nothing more and ends. The thread waits on the inotify
    /// instance of the folder, or of the folder up the path it waits in, which it changes as the
    /// folder comes and goes: the eventfd it waits on too wakes it from either.
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        let _ = rustix::io::write(&*self.wake, &1u64.to_ne_bytes());
    }
}

/// Watches `dir` from now on, on a new thread, and reports its changes as [`WatchEvent`]s
/// numbered `generation`, the changed entries read with `mime`, until the [`Watch`] or the
/// receiver is dropped. The folder is watched when this returns, so that no change after the
/// scan the dialog starts next goes unheard. A path that names no folder, now or later, is
/// waited on (see the module's documentation).
///
/// Fails when the folder cannot be watched: it is unreadable, which its scan tells the user, or
/// the user's inotify instances or watches are used up (`fs.inotify.max_user_*`), when the list
/// does without.
pub fn spawn(
    dir: PathBuf,
    mime: Arc<MimeDb>,
    generation: u64,
) -> io::Result<(Watch, mpsc::UnboundedReceiver<WatchEvent>)> {
    let folder = match watch_folder(&dir) {
        Ok(inotify) => Some(inotify),
        Err(err) if names_no_folder(err) => None,
        Err(err) => return Err(err.into()),
    };
    let wake = Arc::new(eventfd(0, EventfdFlags::CLOEXEC | EventfdFlags::NONBLOCK)?);
    let stop = Arc::new(AtomicBool::new(false));
    let (events, receiver) = mpsc::unbounded();
    let watcher = Watcher {
        dir,
        mime,
        generation,
        wake: Arc::clone(&wake),
        stop: Arc::clone(&stop),
        events,
    };
    thread::Builder::new()
        .name("watch".into())
        .spawn(move || watcher.run(folder))?;
    Ok((Watch { wake, stop }, receiver))
}

/// A new inotify instance that watches the folder `dir`. Each folder the watch follows gets an
/// instance of its own: letting go of one closes its instance, which removes its watch (on a
/// folder moved away, it would go on hearing of that folder) and drops the events it queued.
fn watch_folder(dir: &Path) -> rustix::io::Result<OwnedFd> {
    let inotify = inotify::init(CreateFlags::CLOEXEC | CreateFlags::NONBLOCK)?;
    inotify::add_watch(&inotify, dir, WATCHED)?;
    Ok(inotify)
}

/// A new inotify instance that watches the nearest folder up the path of `dir` that is there,
/// for the next one down to come ([`AWAITED`]), and the path of that next one. Fails when a
/// folder on the way cannot be watched, as [`watch_folder`] does.
fn watch_nearest(dir: &Path) -> rustix::io::Result<(OwnedFd, &Path)> {
    let inotify = inotify::init(CreateFlags::CLOEXEC | CreateFlags::NONBLOCK)?;
    let mut next = dir;
    for up in dir.ancestors().skip(1) {
        match inotify::add_watch(&inotify, up, AWAITED) {
            Ok(_) => return Ok((inotify, next)),
            Err(err) if names_no_folder(err) => next = up,
            Err(err) => return Err(err),
        }
    }
    // The root is always there: only a relative path gets here.
    Err(Errno::NOENT)
}

/// Whether a watch failed with `err` because its path names no folder, for now: nothing is
/// there, or a file is there or on the way.
fn names_no_folder(err: Errno) -> bool {
    matches!(err, Errno::NOENT | Errno::NOTDIR)
}

/// The folder watch's thread: its state.
struct Watcher {
    dir: PathBuf,
    mime: Arc<MimeDb>,
    generation: u64,
    wake: Arc<OwnedFd>,
    stop: Arc<AtomicBool>,
    events: mpsc::UnboundedSender<WatchEvent>,
}

impl Watcher {
    /// Follows the folder at the path: `folder`, the inotify instance that watches it when it
    /// is there, until its watch ends; then the folder the path names next, waited for while
    /// there is none. Ends when the watch is to stop, or the path cannot be watched any more.
    fn run(self, mut folder: Option<OwnedFd>) {
        let mut buffer = vec![MaybeUninit::uninit(); BUFFER_LEN];
        loop {
            let inotify = match folder.take() {
                Some(inotify) => inotify,
                None => match self.await_folder(&mut buffer) {
                    // Back, and watched before the dialog lists it.
                    Some(inotify) if self.send(WatchEvent::Rescan(self.generation)) => {
                        debug!(dir = %self.dir.display(), "folder back: to be listed again");
                        inotify
                    }
                    Some(_) => break,
                    // The path cannot be waited on (a folder on it unreadable, say): the dialog
                    // lists what it names now once, which may say why, and follows it no more.
                    None => {
                        self.send(WatchEvent::Rescan(self.generation));
                        break;
                    }
                },
            };
            if !self.follow(&inotify, &mut buffer) {
                break;
            }
            // The folder went: the folder the path names now, if any, is watched in its place
            // before the dialog lists it.
            drop(inotify);
            let next = watch_folder(&self.dir);
            debug!(dir = %self.dir.display(), "folder gone: to be listed again");
            if !self.send(WatchEvent::Rescan(self.generation)) {
                break;
            }
            folder = match next {
                Ok(inotify) => Some(inotify),
                Err(err) if names_no_folder(err) => None,
                Err(err) => {
                    debug!(dir = %self.dir.display(), "cannot watch the folder again: {err}");
                    break;
                }
            };
        }
        debug!(dir = %self.dir.display(), "folder no longer watched");
    }

    /// Whether the watch is to stop: it was dropped, or nobody listens any more.
    fn stopped(&self) -> bool {
        self.stop.load(Ordering::Relaxed) || self.events.is_closed()
    }

    /// Sends `event`. False when the watch is to stop.
    fn send(&self, event: WatchEvent) -> bool {
        !self.stopped() && self.events.unbounded_send(event).is_ok()
    }

    /// Reports the changes to the folder `inotify` watches, until its watch ends: true then.
    /// False when the watch is to stop, or inotify failed.
    fn follow(&self, inotify: &OwnedFd, buffer: &mut [MaybeUninit<u8>]) -> bool {
        let mut reader = inotify::Reader::new(inotify.as_fd(), buffer);
        // What the scan reads too: the names of other entries it hides.
        let mut hidden = scan::read_hidden_file(&self.dir);
        while let Some(burst) = self.gather(inotify.as_fd(), &mut reader) {
            if burst.ended {
                return true;
            }
            if !self.report(burst, &mut hidden) {
                return false;
            }
        }
        false
    }

    /// Waits until the path names a folder again, and returns the new inotify instance that
    /// watches it. Meanwhile the nearest folder up the path that is there is watched for the
    /// next one down; when that one comes, or the folder watched goes too, the path is looked
    /// at again. `None` when the watch is to stop, or a folder on the way cannot be watched.
    fn await_folder(&self, buffer: &mut [MaybeUninit<u8>]) -> Option<OwnedFd> {
        loop {
            if self.stopped() {
                return None;
            }
            let nearest = match watch_folder(&self.dir) {
                Ok(inotify) => return Some(inotify),
                Err(err) if names_no_folder(err) => watch_nearest(&self.dir),
                Err(err) => Err(err),
            };
            let (inotify, next) = match nearest {
                Ok(nearest) => nearest,
                Err(err) => {
                    debug!(dir = %self.dir.display(), "cannot wait for the folder: {err}");
                    return None;
                }
            };
            // The next folder down may have come before the one above it was watched, which
            // then heard nothing of it.
            if !next.is_dir() && !self.await_next(&inotify, next, buffer) {
                return None;
            }
        }
    }

    /// Waits until `inotify`, which watches the folder `next` is to come in, hears of an entry
    /// of `next`'s name made or moved in, or of the folder watched going too. False when the
    /// watch is to stop, or inotify failed.
    fn await_next(&self, inotify: &OwnedFd, next: &Path, buffer: &mut [MaybeUninit<u8>]) -> bool {
        let mut reader = inotify::Reader::new(inotify.as_fd(), buffer);
        loop {
            if let Err(err) = wait(inotify.as_fd(), self.wake.as_fd(), None) {
                warn!(dir = %self.dir.display(), "cannot wait for the folder: {err}");
                return false;
            }
            if self.stopped() {
                return false;
            }
            loop {
                match reader.next() {
                    // The events without a name are about the folder watched itself: gone,
                    // unmounted, or its events dropped.
                    Ok(event) => {
                        let name = event.file_name();
                        let name = name.map(|name| OsStr::from_bytes(name.to_bytes()));
                        if name.is_none() || name == next.file_name() {
                            return true;
                        }
                    }
                    Err(Errno::AGAIN) => break,
                    Err(Errno::INTR) => {}
                    Err(err) => {
                        warn!(dir = %self.dir.display(), "cannot read the path's changes: {err}");
                        return false;
                    }
                }
            }
        }
    }

    /// Waits for the next burst of changes to the folder `inotify` watches and gathers it:
    /// whatever happens in the [`DEBOUNCE`] after the first event, or up to the event that
    /// ended the watch. `None` when the watch is to stop, or inotify failed.
    fn gather(
        &self,
        inotify: BorrowedFd<'_>,
        reader: &mut inotify::Reader<'_, BorrowedFd<'_>>,
    ) -> Option<Burst> {
        let mut burst = Burst::default();
        let mut deadline: Option<Instant> = None;
        loop {
            let timeout =
                deadline.map(|deadline| deadline.saturating_duration_since(Instant::now()));
            if let Err(err) = wait(inotify, self.wake.as_fd(), timeout) {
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
    /// is to stop: it was dropped, or nobody listens any more.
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
        self.events.unbounded_send(event).is_ok()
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

/// Waits until `inotify` has events to read, `wake` wakes the thread to stop, or `timeout` has
/// passed (`None`: for ever). A signal ends the wait early.
fn wait(
    inotify: BorrowedFd<'_>,
    wake: BorrowedFd<'_>,
    timeout: Option<Duration>,
) -> rustix::io::Result<()> {
    let timeout = timeout
        .map(Timespec::try_from)
        .transpose()
        .map_err(|_| Errno::INVAL)?;
    let mut fds = [
        PollFd::from_borrowed_fd(inotify, PollFlags::IN),
        PollFd::from_borrowed_fd(wake, PollFlags::IN),
    ];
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
    /// The folder's watch has ended: the folder is gone from the path, and nothing more will be
    /// heard of it there.
    ended: bool,
}

impl Burst {
    /// Whether nothing worth a report happened.
    fn is_empty(&self) -> bool {
        !self.rescan && self.names.is_empty()
    }

    /// Adds an event of `mask` about the entry called `name`, or about the folder itself.
    ///
    /// The folder deleted or unmounted ends its watch (the kernel removes it, `IN_IGNORED`), and
    /// so does the folder moved: the kernel's watch follows it, away from the path the dialog
    /// shows. Either way the path now names another folder, or none, which the watch follows
    /// instead. Events about the folder that end nothing (its own time or mode changed) tell
    /// nothing about its entries.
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
    use std::os::unix::fs::PermissionsExt;
    use std::path::Path;

    use iced::futures::channel::mpsc::TryRecvError;
    use skarn_file_chooser::ipc::{FsPath, Request, RequestKind};

    use crate::model::entry::{EntryFlags, EntryId, Kind};
    use crate::model::fsprobe::RealFs;
    use crate::model::keys::{KeyCode, KeyPress, Mods};
    use crate::model::{Effect, Env, Model, ScanState};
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

    /// Asserts that the next event of `events` is a rescan.
    fn rescan(events: &mut mpsc::UnboundedReceiver<WatchEvent>) {
        let event = next(events);
        assert!(matches!(event, Some(WatchEvent::Rescan(3))), "{event:?}");
    }

    /// The names the next report of `events` holds, sorted.
    fn names(events: &mut mpsc::UnboundedReceiver<WatchEvent>) -> Vec<String> {
        let name = |change: &Change| name_of(change).to_str().unwrap().to_owned();
        report(events).iter().map(name).collect()
    }

    /// The folder deleted, then made again (`rm -rf build && mkdir build`): a rescan for each,
    /// and the watch follows the new folder.
    #[test]
    fn a_deleted_folder_is_followed_again_when_it_is_made_again() {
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
        fs::create_dir(&folder).unwrap();
        rescan(&mut events);
        fs::write(folder.join("new"), "").unwrap();
        assert_eq!(names(&mut events), ["new"]);
    }

    /// The folder moved away, then another moved to its path (`mv dist dist.old`, `mv dist.new
    /// dist`): the watch lets go of the folder moved away and follows the one at the path.
    #[test]
    fn a_moved_folder_is_left_for_the_one_at_its_path() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("dist");
        let (old, new) = (dir.path().join("dist.old"), dir.path().join("dist.new"));
        fs::create_dir(&folder).unwrap();
        fs::create_dir(&new).unwrap();
        let (_watch, mut events) = watch(&folder);
        fs::rename(&folder, &old).unwrap();
        rescan(&mut events);
        fs::rename(&new, &folder).unwrap();
        rescan(&mut events);
        fs::write(old.join("stale"), "").unwrap();
        fs::write(folder.join("fresh"), "").unwrap();
        assert_eq!(names(&mut events), ["fresh"]);
    }

    /// A folder replaced by another in one step (a rename over it): one rescan, and the watch
    /// follows the new folder at once.
    #[test]
    fn a_replaced_folder_is_followed_at_once() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("folder");
        let new = dir.path().join("new");
        fs::create_dir(&folder).unwrap();
        fs::create_dir(&new).unwrap();
        fs::write(new.join("inside"), "").unwrap();
        let (_watch, mut events) = watch(&folder);
        fs::rename(&new, &folder).unwrap();
        rescan(&mut events);
        fs::write(folder.join("fresh"), "").unwrap();
        assert_eq!(names(&mut events), ["fresh"]);
    }

    /// A folder that is not there is waited for, however much of its path is missing, or is
    /// a file for now.
    #[test]
    fn a_missing_folder_is_waited_for() {
        let dir = tempfile::tempdir().unwrap();
        let (a, b) = (dir.path().join("a"), dir.path().join("a/b"));
        let folder = b.join("c");
        let (_watch, mut events) = watch(&folder);
        fs::create_dir(&a).unwrap();
        fs::write(&b, "").unwrap();
        fs::remove_file(&b).unwrap();
        fs::create_dir_all(&folder).unwrap();
        rescan(&mut events);
        fs::write(folder.join("x"), "").unwrap();
        assert_eq!(names(&mut events), ["x"]);
    }

    /// The folder goes, and the one it was in cannot be read, so the watch cannot wait there:
    /// the dialog lists the path once more, to say what it can, and the watch ends.
    #[test]
    fn a_folder_that_cannot_be_waited_for_is_listed_once_more() {
        let dir = tempfile::tempdir().unwrap();
        let parent = dir.path().join("parent");
        let folder = parent.join("folder");
        fs::create_dir_all(&folder).unwrap();
        let (_watch, mut events) = watch(&folder);
        // Searchable, so its folder stays watched, but not readable, so it cannot be.
        fs::set_permissions(&parent, fs::Permissions::from_mode(0o300)).unwrap();
        if fs::read_dir(&parent).is_ok() {
            fs::set_permissions(&parent, fs::Permissions::from_mode(0o755)).unwrap();
            eprintln!("running with permission overrides (root?): chmod 300 tested nothing");
            return;
        }
        fs::remove_dir(&folder).unwrap();
        let (gone, gave_up, ended) = (next(&mut events), next(&mut events), next(&mut events));
        fs::set_permissions(&parent, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(matches!(gone, Some(WatchEvent::Rescan(3))), "{gone:?}");
        assert!(
            matches!(gave_up, Some(WatchEvent::Rescan(3))),
            "{gave_up:?}"
        );
        assert!(ended.is_none(), "{ended:?}");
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
        let locked = dir.path().join("locked");
        fs::create_dir(&locked).unwrap();
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();
        let spawned = spawn(locked.clone(), fixture_db(), 1);
        let privileged = fs::read_dir(&locked).is_ok();
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o755)).unwrap();
        if privileged {
            eprintln!("running with permission overrides (root?): chmod 000 tested nothing");
            return;
        }
        let err = spawned.err().expect("an unreadable folder watched");
        assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);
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

    /// Runs the scans `effects` start, and those their ends start, as the dialog's glue does,
    /// handing what they send to `model`.
    fn list(model: &mut Model, db: &Arc<MimeDb>, mut effects: Vec<Effect>) {
        while !effects.is_empty() {
            let mut after = Vec::new();
            for effect in effects {
                let Effect::StartScan { dir, generation } = effect else {
                    continue;
                };
                let cancel = Arc::new(AtomicBool::new(false));
                let mut scan = scan::spawn(dir, Arc::clone(db), generation, cancel);
                while let Some(event) = next(&mut scan) {
                    after.extend(match event {
                        ScanEvent::Batch(generation, entries) => {
                            model.scan_batch(generation, entries)
                        }
                        ScanEvent::Done(generation, result) => model.scan_done(generation, result),
                    });
                }
            }
            effects = after;
        }
    }

    /// Hands the next report of `reports` to `model`, and runs the scans it starts.
    fn hand_on(
        model: &mut Model,
        db: &Arc<MimeDb>,
        reports: &mut mpsc::UnboundedReceiver<WatchEvent>,
    ) {
        let effects = match next(reports) {
            Some(WatchEvent::Changed(generation, changes)) => {
                model.entries_changed(generation, changes)
            }
            Some(WatchEvent::Rescan(generation)) => model.folder_changed(generation),
            None => panic!("the watch ended"),
        };
        list(model, db, effects);
    }

    /// A dialog open on a folder a build deletes and makes again (`rm -rf build && mkdir
    /// build`, then the build's files): the list says the folder is gone, then shows the new
    /// one and what is written into it, with no F5.
    #[test]
    fn a_folder_made_again_while_the_dialog_is_open_is_listed_again() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("build");
        fs::create_dir(&folder).unwrap();
        fs::write(folder.join("old.o"), "").unwrap();
        let db = fixture_db();
        let mut request = Request::new(RequestKind::OpenFile);
        request.options.current_folder = Some(FsPath::Utf8(folder.to_str().unwrap().into()));
        let env = Env {
            home: dir.path().to_owned(),
            places: Places::default(),
            mime: Arc::clone(&db),
            fs: Box::new(RealFs),
        };
        let (mut model, effects) = Model::new(&request, env, &AppMemory::default());
        let Effect::Watch { dir, generation } = &effects[0] else {
            panic!("no watch first: {effects:?}");
        };
        let (_watch, mut reports) = spawn(dir.clone(), Arc::clone(&db), *generation).unwrap();
        list(&mut model, &db, effects);
        let rows = |model: &Model| -> Vec<String> {
            let rows = model.rows().iter();
            rows.map(|&id| model.entry(id).display.to_string())
                .collect()
        };
        assert_eq!(rows(&model), ["old.o"]);

        fs::remove_dir_all(&folder).unwrap();
        while model.list_message().as_deref() != Some("This folder no longer exists") {
            hand_on(&mut model, &db, &mut reports);
        }
        fs::create_dir(&folder).unwrap();
        fs::write(folder.join("new.o"), "").unwrap();
        while rows(&model) != ["new.o"] {
            hand_on(&mut model, &db, &mut reports);
        }
        assert_eq!(model.scan_state(), &ScanState::Ready);
        assert_eq!(model.list_message(), None);
        // And the list goes on following the folder.
        fs::write(folder.join("next.o"), "").unwrap();
        while rows(&model) != ["new.o", "next.o"] {
            hand_on(&mut model, &db, &mut reports);
        }
    }
}
