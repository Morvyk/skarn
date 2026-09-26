//! ext-session-lock-v1: the session lock.
//!
//! For now only the queries the rest of Skarn reads, answering as a session that never locks
//! does: the IPC's `SessionState.locked` and `Focus.keyboard`, the screenshots' `locked` error.
//! They exist before the lock itself so that their readers do not wait for it; the lock
//! (S1.WM.13) replaces their bodies and adds the protocol, the state machine and what the rest of
//! Skarn does while the session is locked.

// Read by the IPC and the screenshots, which come after this; the lock fills them in (WM.13).
#![allow(dead_code)]

use smithay::{backend::renderer::Color32F, output::Output, reexports::wayland_server::protocol::wl_surface::WlSurface};

use crate::state::Skarn;

/// What an output shows while the session is locked: the locker's surface for it once that has
/// a buffer, over a solid colour. Kept in every output's user data while locked.
#[derive(Clone, Debug)]
pub struct LockView {
    /// The output's lock surface, once it has a buffer.
    pub surface: Option<WlSurface>,
    /// The colour the output is cleared to (`[lock] color`): all it shows until the locker
    /// draws, and for as long as no locker is left.
    pub color: Color32F,
    /// Which lock this view belongs to: one number per locking.
    pub generation: u64,
}

/// What `output` shows in place of the session while the session is locked; `None` when it is
/// not. Placeholder until WM.13: never locked.
pub fn lock_view(_output: &Output) -> Option<LockView> {
    None
}

impl Skarn {
    /// Whether the session is locked: from the moment a locker asks and the screens are blanked
    /// until it unlocks. Placeholder until WM.13: never locked.
    pub fn is_locked(&self) -> bool {
        false
    }
}

#[cfg(test)]
mod tests {
    use smithay::output::{PhysicalProperties, Subpixel};

    use super::*;

    #[test]
    fn until_the_lock_lands_no_output_is_locked() {
        let physical = PhysicalProperties {
            size: (600, 340).into(),
            subpixel: Subpixel::Unknown,
            make: "Skarn".into(),
            model: "Test".into(),
        };
        assert!(lock_view(&Output::new("DP-1".into(), physical)).is_none());
    }
}
