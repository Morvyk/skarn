//! What the IPC keeps about a window, and about a layer surface, in its user data (02 §19.4).
//!
//! Most of a window object is read from the window as it is when it is built: its title and
//! state from the client, its facts from [`crate::window`] (urgency, focus stamp, idle
//! inhibition, contract A12), its identifier and `created_seq` from the toplevel list. What
//! only the IPC remembers lives here, in [`IpcWindowData`]: the title and app id the window had
//! when it was listed, its tags, its icon descriptor (S1.IPC.13) and the X-Resource pid of an
//! X11 window. Kept in the window's user data, it lives exactly as long as the window.
//!
//! Layer surfaces have no identifier of their own on the wire, so the IPC gives each one a
//! session-unique number the first time it describes it ([`layer_id`]).

use std::{
    cell::RefCell,
    collections::BTreeSet,
    sync::atomic::{AtomicU64, Ordering},
};

use skarn_ipc::{model::WindowIcon, LayerId};
use smithay::desktop::{LayerSurface, Window};

/// The IPC's own record of a window.
#[derive(Debug, Default)]
pub struct IpcWindowData {
    inner: RefCell<Inner>,
}

#[derive(Debug, Default)]
struct Inner {
    /// The title and app id when the window was listed, clipped like the list's (contract A13).
    /// `None` until then.
    initial: Option<(String, String)>,
    /// `tag-window` tags: sorted and unique.
    tags: BTreeSet<String>,
    /// The icon descriptor (S1.IPC.13 fills it; until then every window has none).
    icon: WindowIcon,
    /// The X-Resource pid of an X11 window's client, once the X11 helper answered.
    x11_pid: Option<u32>,
    /// `/proc/<pid>/comm` of that process.
    x11_program: Option<String>,
}

impl IpcWindowData {
    /// The record of `window`, created empty the first time it is asked for.
    pub fn of(window: &Window) -> &IpcWindowData {
        window.user_data().insert_if_missing(IpcWindowData::default);
        window
            .user_data()
            .get::<IpcWindowData>()
            .expect("the IPC's window data was inserted above")
    }

    /// Records the title and app id the window has when it is listed. Later calls change nothing:
    /// the first listing is the one Hyprland's `initialTitle`/`initialClass` mean.
    pub fn set_initial(&self, title: String, app_id: String) {
        let mut inner = self.inner.borrow_mut();
        if inner.initial.is_none() {
            inner.initial = Some((title, app_id));
        }
    }

    /// The title and app id the window was listed with, if it has been.
    pub fn initial(&self) -> Option<(String, String)> {
        self.inner.borrow().initial.clone()
    }

    /// The window's tags, sorted.
    pub fn tags(&self) -> Vec<String> {
        self.inner.borrow().tags.iter().cloned().collect()
    }

    /// Adds (`on`) or removes a tag; `true` when that changed the set.
    #[allow(dead_code)] // Called by `tag-window` (S1.IPC.6).
    pub fn set_tag(&self, tag: &str, on: bool) -> bool {
        let mut inner = self.inner.borrow_mut();
        if on {
            inner.tags.insert(tag.to_owned())
        } else {
            inner.tags.remove(tag)
        }
    }

    /// The icon descriptor.
    pub fn icon(&self) -> WindowIcon {
        self.inner.borrow().icon.clone()
    }

    /// Replaces the icon descriptor; `true` when it changed.
    #[allow(dead_code)] // Called by the icon service (S1.IPC.13).
    pub fn set_icon(&self, icon: WindowIcon) -> bool {
        let mut inner = self.inner.borrow_mut();
        if inner.icon == icon {
            return false;
        }
        inner.icon = icon;
        true
    }

    /// The X-Resource pid of an X11 window's client and its program name, once known.
    pub fn x11_pid(&self) -> (Option<u32>, Option<String>) {
        let inner = self.inner.borrow();
        (inner.x11_pid, inner.x11_program.clone())
    }

    /// Records the X-Resource pid of an X11 window's client; `true` when it changed.
    pub fn set_x11_pid(&self, pid: u32, program: Option<String>) -> bool {
        let mut inner = self.inner.borrow_mut();
        if inner.x11_pid == Some(pid) && inner.x11_program == program {
            return false;
        }
        inner.x11_pid = Some(pid);
        inner.x11_program = program;
        true
    }
}

/// A layer surface's IPC id, in its user data.
#[derive(Debug)]
struct LayerIdCell(LayerId);

/// The last layer id handed out. Atomic only because a static must be `Sync`: the main thread
/// is the only caller (tests excepted, which still get distinct ids).
static LAST_LAYER_ID: AtomicU64 = AtomicU64::new(0);

/// The IPC id of `layer`: 1 for the first layer surface the IPC described, larger for every
/// later one, never reused while Skarn runs.
pub fn layer_id(layer: &LayerSurface) -> LayerId {
    layer
        .user_data()
        .insert_if_missing(|| LayerIdCell(LAST_LAYER_ID.fetch_add(1, Ordering::Relaxed) + 1));
    layer
        .user_data()
        .get::<LayerIdCell>()
        .expect("the layer id was inserted above")
        .0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_first_listing_is_kept_and_tags_stay_sorted() {
        let data = IpcWindowData::default();
        assert_eq!(data.initial(), None);
        data.set_initial("Loading…".into(), "firefox".into());
        data.set_initial("Mozilla Firefox".into(), "firefox".into());
        assert_eq!(data.initial(), Some(("Loading…".into(), "firefox".into())));

        assert!(data.set_tag("work", true));
        assert!(data.set_tag("chat", true));
        assert!(!data.set_tag("work", true), "a tag is only there once");
        assert_eq!(data.tags(), ["chat", "work"]);
        assert!(data.set_tag("chat", false));
        assert!(!data.set_tag("chat", false));
        assert_eq!(data.tags(), ["work"]);

        assert!(data.set_x11_pid(42, Some("wine".into())));
        assert!(!data.set_x11_pid(42, Some("wine".into())));
        assert_eq!(data.x11_pid(), (Some(42), Some("wine".into())));
    }
}
