//! xdg-desktop-portal-skarn, from the compositor's side.
//!
//! The portal (the `portal/` crate) implements the xdg-desktop-portal backends for screen
//! sharing, global shortcuts and file dialogs; Skarn gives it what they need. It is the one
//! privileged client: Skarn starts it itself and hands it one end of a socket pair as its
//! Wayland connection, and the role that connection was inserted with is the whole privilege
//! (see [`crate::client`]).
//!
//! [`PortalState`] owns everything portal-related. The [`supervisor`] starts the portal,
//! restarts it when it dies, decides the session environment it exports to D-Bus-activated
//! services and holds `[general] startup` back until it is ready.

pub mod supervisor;

use smithay::reexports::wayland_server::DisplayHandle;

use crate::config::GeneralConfig;
use supervisor::{StartupGate, Supervisor};

/// Everything Skarn keeps for the portal.
#[derive(Debug)]
pub struct PortalState {
    /// The portal process and the session environment.
    pub supervisor: Supervisor,
    /// `[general] startup`, waiting for the portal.
    pub gate: StartupGate,
}

impl PortalState {
    /// The portal's state before anything runs: the process is started by
    /// [`Skarn::start_portal`](crate::state::Skarn::start_portal), once the outputs and XWayland
    /// are up.
    // `_dh` is where the portal protocol's manager global goes, once it exists.
    pub fn new(_dh: &DisplayHandle, config: &GeneralConfig) -> Self {
        PortalState {
            supervisor: Supervisor::new(config),
            gate: StartupGate::default(),
        }
    }
}
