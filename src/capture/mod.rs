//! Screen capture: the protocols grim-style tools and xdg-desktop-portal-skarn capture outputs
//! and windows through (ext-foreign-toplevel-list-v1, ext-image-capture-source-v1 and
//! ext-image-copy-capture-v1).
//!
//! [`CaptureState`] owns all of it. Following the rule every subsystem keeps, it creates its
//! globals in [`CaptureState::new`] and implements their dispatch in this module, so
//! [`Skarn`] only holds the field.
//!
//! Who may see which global is [`policy`]'s business: the portal always captures, regular
//! clients as `[capture] clients` says, sandboxed clients, dialog clients and XWayland never.
//! The window list ([`toplevels`]) is shown to every client but sandboxed ones and XWayland.
//! What a capture shows is named by a capture source ([`source`]): an output, a window of that
//! list, or every output at once for the portal.
//!
//! # The capture pass
//!
//! Work that does not belong to one output's repaint runs in [`Skarn::capture_refresh`], once
//! per main-loop turn after the space and the focus were refreshed. Today that is syncing the
//! toplevel list; window and workspace captures, cursor sessions and thumbnails join it later.
//! Event sites only mark what changed, so a burst of events costs one pass, and an idle pass
//! returns at once.

pub mod policy;
pub mod source;
pub mod toplevels;

use std::sync::Arc;

use smithay::{desktop::Window, reexports::wayland_server::DisplayHandle};
use tracing::info;

use crate::state::Skarn;
use policy::{CapturePolicy, PolicyCell};
use toplevels::{ToplevelInfo, ToplevelTracker, ToplevelWindow};

// What `skarn_portal_manager_v1.create_workspace_source` calls; the portal protocol does not
// exist yet.
#[cfg_attr(not(test), allow(unused_imports))]
pub use source::{init_source, CaptureSource};

/// All screen capture state.
#[derive(Debug)]
pub struct CaptureState {
    /// `[capture] clients`, shared with the filters of the capture globals
    /// ([`policy::CaptureGlobalData`]).
    policy: Arc<PolicyCell>,
    /// ext-foreign-toplevel-list-v1 and the windows it lists.
    toplevels: ToplevelTracker,
}

impl CaptureState {
    /// Creates the capture state and its globals under `policy`.
    pub fn new(dh: &DisplayHandle, policy: CapturePolicy) -> Self {
        let policy = Arc::new(PolicyCell::new(policy));
        let toplevels = ToplevelTracker::new(dh);
        source::create_globals::<Skarn>(dh, &policy);
        CaptureState { policy, toplevels }
    }

    /// The current `[capture] clients` policy.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn policy(&self) -> CapturePolicy {
        self.policy.get()
    }

    /// Applies `[capture] clients` (at startup and on every config reload). The globals ask
    /// the shared cell on every announcement and bind, so new binds follow the policy at once.
    pub fn set_policy(&mut self, policy: CapturePolicy) {
        if self.policy.get() == policy {
            return;
        }
        self.policy.set(policy);
        info!(clients = policy.as_str(), "screen capture policy set");
    }

    /// Every listed toplevel, in the order they were listed (the picker sorts for itself).
    // Read by the picker, which does not exist yet.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn toplevels(&self) -> impl Iterator<Item = ToplevelInfo<'_>> + '_ {
        self.toplevels.iter()
    }

    /// The listed toplevel with `identifier` (as the list sent it to clients).
    // Read by capture sessions and the portal protocol, which do not exist yet.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn toplevel(&self, identifier: &str) -> Option<ToplevelInfo<'_>> {
        self.toplevels.get(identifier)
    }

    /// Something about the windows changed (one was mapped or closed, a title or app id
    /// changed): the toplevel list is synced in the next capture pass.
    pub fn toplevels_changed(&mut self) {
        self.toplevels.mark_dirty();
    }

    /// The root surface of `window` committed. Marks the list dirty only when the commit may
    /// have changed whether the window is listed (its first buffer, or a null buffer that
    /// unmapped it), so the commits of a window that draws do not cost a sync each.
    pub fn toplevel_committed(&mut self, window: &Window) {
        if self.toplevels.contains(window) != window.listing().listed() {
            self.toplevels.mark_dirty();
        }
    }
}

impl Skarn {
    /// The capture pass, run once per main-loop turn after `refresh_focus` (see the module
    /// documentation). Returns at once when nothing changed.
    pub fn capture_refresh(&mut self) {
        if self.capture.toplevels.is_dirty() {
            let windows = self
                .space
                .elements()
                .chain(self.minimized.iter().map(|minimized| &minimized.window));
            self.capture.toplevels.sync(windows);
        }
    }
}

#[cfg(test)]
mod tests {
    use smithay::reexports::wayland_server::Display;

    use super::*;

    #[test]
    fn set_policy_updates_the_shared_cell() {
        let display = Display::<Skarn>::new().unwrap();
        let mut capture = CaptureState::new(&display.handle(), CapturePolicy::default());
        let shared = capture.policy.clone();
        assert_eq!(capture.policy(), CapturePolicy::Unsandboxed);
        capture.set_policy(CapturePolicy::Portal);
        assert_eq!(capture.policy(), CapturePolicy::Portal);
        assert_eq!(shared.get(), CapturePolicy::Portal, "the globals see the new policy");
        // Idempotent: applying the same config again changes nothing.
        capture.set_policy(CapturePolicy::Portal);
        assert_eq!(shared.get(), CapturePolicy::Portal);
    }

    #[test]
    fn toplevel_changes_wait_for_the_capture_pass() {
        let display = Display::<Skarn>::new().unwrap();
        let mut capture = CaptureState::new(&display.handle(), CapturePolicy::default());
        assert!(!capture.toplevels.is_dirty());
        capture.toplevels_changed();
        assert!(capture.toplevels.is_dirty(), "synced by the next capture pass");
        capture.toplevels.sync(std::iter::empty());
        assert!(!capture.toplevels.is_dirty());
        assert!(capture.toplevels().next().is_none());
        assert!(capture.toplevel("0123456789abcdefghijABCDEFGHIJ01").is_none());
    }
}
