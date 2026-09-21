//! Screen capture: the protocols grim-style tools and xdg-desktop-portal-skarn capture outputs
//! and windows through (ext-foreign-toplevel-list-v1, ext-image-capture-source-v1 and
//! ext-image-copy-capture-v1).
//!
//! [`CaptureState`] owns all of it. Following the rule every subsystem keeps, it creates its
//! globals in [`CaptureState::new`] and implements their dispatch in this module, so
//! [`Skarn`](crate::state::Skarn) only holds the field.
//!
//! Who may see which global is [`policy`]'s business: the portal always captures, regular
//! clients as `[capture] clients` says, sandboxed clients, dialog clients and XWayland never.

pub mod policy;

use std::sync::Arc;

use smithay::reexports::wayland_server::DisplayHandle;
use tracing::info;

use policy::{CapturePolicy, PolicyCell};

/// All screen capture state.
#[derive(Debug)]
pub struct CaptureState {
    /// `[capture] clients`, shared with the filters of the capture globals
    /// ([`policy::CaptureGlobalData`]).
    policy: Arc<PolicyCell>,
}

impl CaptureState {
    /// Creates the capture state (and, as they are added, the capture globals) under `policy`.
    pub fn new(_dh: &DisplayHandle, policy: CapturePolicy) -> Self {
        CaptureState {
            policy: Arc::new(PolicyCell::new(policy)),
        }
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
}

#[cfg(test)]
mod tests {
    use smithay::reexports::wayland_server::Display;

    use super::*;

    #[test]
    fn set_policy_updates_the_shared_cell() {
        let display = Display::<()>::new().unwrap();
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
}
