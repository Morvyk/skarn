//! Live reload of the config file with inotify.
//!
//! The config *directory* is watched rather than the file: editors typically write a temporary
//! file and rename it over `config.toml`, which would silently drop a watch on the file itself.
//! Events for `config.toml` are debounced with a short calloop timer (editors produce several
//! events per save) and then [`Skarn::reload_config`] runs: a good parse is applied, a bad one
//! is logged and the running configuration stays.

use std::{cell::Cell, io, rc::Rc, time::Duration};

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

/// Events that mean the file may have new content.
const CHANGE_EVENTS: EventMask = EventMask::CREATE
    .union(EventMask::MODIFY)
    .union(EventMask::CLOSE_WRITE)
    .union(EventMask::MOVED_TO);

/// Starts watching the config directory (creating it when missing) and installs the inotify
/// fd as an event source on `handle`.
pub fn install(handle: &LoopHandle<'static, Skarn>) -> io::Result<()> {
    let dir = super::config_dir();
    std::fs::create_dir_all(&dir)
        .map_err(|err| io::Error::new(err.kind(), format!("cannot create {}: {err}", dir.display())))?;

    let inotify = Inotify::init()?;
    let mask = WatchMask::CREATE
        | WatchMask::MODIFY
        | WatchMask::CLOSE_WRITE
        | WatchMask::MOVED_TO
        | WatchMask::DELETE_SELF
        | WatchMask::MOVE_SELF;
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
                    if event.mask.contains(EventMask::Q_OVERFLOW) {
                        changed = true;
                    } else if event.mask.intersects(EventMask::DELETE_SELF | EventMask::MOVE_SELF) {
                        warn!("the config directory was removed or moved; live reload stops");
                        return Ok(PostAction::Remove);
                    } else if event.mask.intersects(CHANGE_EVENTS)
                        && event.name.map(|name| name == super::CONFIG_FILE_NAME).unwrap_or(false)
                    {
                        debug!(?event.mask, "config file changed");
                        changed = true;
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
