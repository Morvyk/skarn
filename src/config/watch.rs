//! Live reload of the config file with inotify.
//!
//! The config *directory* is watched rather than the file: editors typically write a temporary
//! file and rename it over `config.toml`, which would silently drop a watch on the file itself.
//! Only `CLOSE_WRITE` and `MOVED_TO` count as a change (a file closed after writing, or a
//! finished file renamed over ours): `CREATE`/`MODIFY` fire while an editor is still writing
//! and would apply half-written files. Events for `config.toml` are debounced with a short
//! calloop timer (editors produce several events per save) and then [`Skarn::reload_config`]
//! runs: a good parse is applied, a bad one is logged and the running configuration stays.
//! A queue overflow reloads too (an event may have been lost); the directory being deleted or
//! moved stops the watch.

use std::{cell::Cell, ffi::OsStr, io, rc::Rc, time::Duration};

use inotify::{EventMask, Inotify, WatchMask};
use smithay::reexports::calloop::{
    generic::Generic,
    timer::{TimeoutAction, Timer},
    Interest, LoopHandle, Mode, PostAction, RegistrationToken,
};
use tracing::{debug, info, warn};

use crate::state::Skarn;

/// How long to wait after the last change before reloading.
const DEBOUNCE: Duration = Duration::from_millis(150);

/// Events that mean the file has complete new content.
const CHANGE_EVENTS: EventMask = EventMask::CLOSE_WRITE.union(EventMask::MOVED_TO);

/// What one inotify event means for the watcher.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WatchAction {
    /// Nothing of interest (another file, or an in-progress write of ours).
    Ignore,
    /// `config.toml` has complete new content (or events were lost): reload after the debounce.
    Reload,
    /// The watched directory is gone: stop watching.
    Stop,
}

/// Classifies an event by its mask and file name.
fn classify(mask: EventMask, name: Option<&OsStr>) -> WatchAction {
    if mask.contains(EventMask::Q_OVERFLOW) {
        WatchAction::Reload
    } else if mask.intersects(EventMask::DELETE_SELF | EventMask::MOVE_SELF) {
        WatchAction::Stop
    } else if mask.intersects(CHANGE_EVENTS) && name.map(|name| name == super::CONFIG_FILE_NAME).unwrap_or(false) {
        WatchAction::Reload
    } else {
        WatchAction::Ignore
    }
}

/// Starts watching the config directory (creating it when missing) and installs the inotify
/// fd as an event source on `handle`.
pub fn install(handle: &LoopHandle<'static, Skarn>) -> io::Result<()> {
    let dir = super::config_dir();
    std::fs::create_dir_all(&dir)
        .map_err(|err| io::Error::new(err.kind(), format!("cannot create {}: {err}", dir.display())))?;

    let inotify = Inotify::init()?;
    let mask = WatchMask::CLOSE_WRITE | WatchMask::MOVED_TO | WatchMask::DELETE_SELF | WatchMask::MOVE_SELF;
    inotify
        .watches()
        .add(&dir, mask)
        .map_err(|err| io::Error::new(err.kind(), format!("cannot watch {}: {err}", dir.display())))?;
    info!(dir = %dir.display(), "watching the config directory for changes");

    let pending: Rc<Cell<Option<RegistrationToken>>> = Rc::new(Cell::new(None));
    let timer_handle = handle.clone();
    handle
        .insert_source(Generic::new(inotify, Interest::READ, Mode::Level), move |_, inotify, _state| {
            // SAFETY: the inotify instance is only borrowed to read events; it is never dropped
            // or replaced here, so the fd registered with the loop stays valid.
            let inotify = unsafe { inotify.get_mut() };
            let mut buffer = [0u8; 4096];
            let mut changed = false;
            loop {
                let events = match inotify.read_events(&mut buffer) {
                    Ok(events) => events,
                    Err(err) if err.kind() == io::ErrorKind::WouldBlock => break,
                    Err(err) => {
                        warn!("config watch: cannot read inotify events: {err}");
                        return Ok(PostAction::Remove);
                    }
                };
                for event in events {
                    match classify(event.mask, event.name) {
                        WatchAction::Ignore => {}
                        WatchAction::Reload => {
                            debug!(?event.mask, "config file changed");
                            changed = true;
                        }
                        WatchAction::Stop => {
                            warn!("the config directory was removed or moved; live reload stops");
                            return Ok(PostAction::Remove);
                        }
                    }
                }
            }
            if changed {
                schedule_reload(&timer_handle, &pending);
            }
            Ok(PostAction::Continue)
        })
        .map_err(|err| io::Error::other(err.error))?;
    Ok(())
}

/// (Re)arms the debounce timer; a change during the delay restarts it.
fn schedule_reload(handle: &LoopHandle<'static, Skarn>, pending: &Rc<Cell<Option<RegistrationToken>>>) {
    if let Some(token) = pending.take() {
        handle.remove(token);
    }
    let slot = pending.clone();
    match handle.insert_source(Timer::from_duration(DEBOUNCE), move |_, _, state: &mut Skarn| {
        slot.set(None);
        state.reload_config();
        TimeoutAction::Drop
    }) {
        Ok(token) => pending.set(Some(token)),
        Err(err) => warn!("config watch: cannot schedule the reload: {err}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config_name() -> Option<&'static OsStr> {
        Some(OsStr::new(super::super::CONFIG_FILE_NAME))
    }

    #[test]
    fn only_complete_writes_of_the_config_file_reload() {
        assert_eq!(classify(EventMask::CLOSE_WRITE, config_name()), WatchAction::Reload);
        assert_eq!(classify(EventMask::MOVED_TO, config_name()), WatchAction::Reload);
        // Half-written files: an editor still has the file open.
        assert_eq!(classify(EventMask::CREATE, config_name()), WatchAction::Ignore);
        assert_eq!(classify(EventMask::MODIFY, config_name()), WatchAction::Ignore);
        // Other files in the directory (editor temp files, backups).
        assert_eq!(classify(EventMask::CLOSE_WRITE, Some(OsStr::new("config.toml~"))), WatchAction::Ignore);
        assert_eq!(classify(EventMask::CLOSE_WRITE, None), WatchAction::Ignore);
        // Lost events and a vanished directory.
        assert_eq!(classify(EventMask::Q_OVERFLOW, None), WatchAction::Reload);
        assert_eq!(classify(EventMask::DELETE_SELF, None), WatchAction::Stop);
        assert_eq!(classify(EventMask::MOVE_SELF, None), WatchAction::Stop);
        assert_eq!(classify(EventMask::IGNORED, None), WatchAction::Ignore);
    }
}
