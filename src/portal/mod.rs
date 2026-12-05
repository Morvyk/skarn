//! xdg-desktop-portal-skarn, from the compositor's side.
//!
//! The portal (the `portal/` crate) implements the xdg-desktop-portal backends for screen
//! sharing, screenshots, global shortcuts and file dialogs; Skarn gives it what they need. It is
//! the one privileged client: Skarn starts it itself and hands it one end of a socket pair as its
//! Wayland connection, and the role that connection was inserted with is the whole privilege
//! (see [`crate::client`]).
//!
//! [`PortalState`] owns everything portal-related. The [`supervisor`] starts the portal,
//! restarts it when it dies, decides the session environment it exports to D-Bus-activated
//! services (and puts back what it found there when Skarn exits, [`shared_env`]) and holds
//! `[general] startup` back until it is ready. The portal talks to Skarn
//! through `skarn_portal_v1` ([`protocol`]): Skarn tells it what it implements, the identities
//! of the outputs and the environment, and answers what it asks for. Applications' global
//! shortcuts are grabs Skarn keeps in [`shortcuts`]. The portal's file dialogs connect through
//! Skarn as dialog clients, whose windows go over the application's window ([`dialog`]). For
//! screenshots and colours the portal has a second global, `skarn_screenshot_manager_v1`, which
//! shows the picker for a screenshot and Skarn's colour picker ([`protocol`]), and a third,
//! `skarn_notifier_v1`, through which Skarn has the portal show desktop notifications
//! ([`notify`]). A fourth, `skarn_remote_desktop_manager_v1`, carries the input of the
//! applications the user lets control the seat ([`remote`]).

pub mod dialog;
pub mod notify;
pub mod parent;
pub mod protocol;
pub mod remote;
pub mod shared_env;
pub mod shortcuts;
pub mod supervisor;

#[cfg(test)]
mod remote_tests;
#[cfg(test)]
mod tests;

use std::{collections::HashMap, sync::OnceLock};

use skarn_protocols::portal::v1::server::skarn_portal_manager_v1::Capability;
use smithay::{
    output::Output,
    reexports::wayland_server::{backend::ObjectId, DisplayHandle},
};
use tracing::warn;

use crate::{client::DialogId, config::GeneralConfig, state::Skarn};
use dialog::DialogLink;
use notify::Notifier;
use protocol::{ColorPickerRequest, PickerRequest, ShortcutsDialogRequest};
use shortcuts::ShortcutGrabs;
use supervisor::{StartupGate, Supervisor};

/// The development switch that shows the portal protocol to regular clients too.
pub const ALLOW_UNPRIVILEGED_ENV: &str = "SKARN_ALLOW_UNPRIVILEGED_PORTAL";

/// Everything Skarn keeps for the portal.
#[derive(Debug)]
pub struct PortalState {
    /// The portal process, the session environment and the managers it goes to.
    pub supervisor: Supervisor,
    /// `[general] startup`, waiting for the portal.
    pub gate: StartupGate,
    /// Applications' global shortcuts.
    pub grabs: ShortcutGrabs,
    /// The screencast and screenshot pickers the portal created, by object.
    pickers: HashMap<ObjectId, PickerRequest>,
    /// The shortcuts dialogs the portal created, by object.
    shortcuts_dialogs: HashMap<ObjectId, ShortcutsDialogRequest>,
    /// The colour pickers the portal created, by object.
    color_pickers: HashMap<ObjectId, ColorPickerRequest>,
    /// The dialog clients the portal connected and has not let go of, by id.
    dialogs: HashMap<DialogId, DialogLink>,
    /// The last id given to a dialog client.
    last_dialog: DialogId,
    /// The portal's notifiers, which Skarn's notifications go to.
    notifier: Notifier,
    /// The remote control sessions the portal created.
    pub remote: remote::RemoteSessions,
}

impl PortalState {
    /// The portal's state before anything runs, and the `skarn_portal_manager_v1`,
    /// `skarn_screenshot_manager_v1`, `skarn_notifier_v1` and `skarn_remote_desktop_manager_v1`
    /// globals. The process is started by
    /// [`Skarn::start_portal`](crate::state::Skarn::start_portal), once the outputs and XWayland
    /// are up.
    pub fn new(dh: &DisplayHandle, config: &GeneralConfig) -> Self {
        let allow_unprivileged = allow_unprivileged_portal();
        if allow_unprivileged {
            warn!(
                "{ALLOW_UNPRIVILEGED_ENV}=1: every regular client may bind the portal protocol \
                 (a development switch, never for a real session)"
            );
        }
        protocol::create_global::<Skarn>(dh, allow_unprivileged);
        // Skarn draws the screenshot picker and the colour picker (crate::ui::color_picker).
        protocol::create_screenshot_global::<Skarn>(dh, allow_unprivileged);
        // The portal shows Skarn's notifications (the screenshot tool's, 03 §13).
        notify::create_notifier_global::<Skarn>(dh, allow_unprivileged);
        // Applications the user allows type, point and touch through the portal's RemoteDesktop.
        remote::create_remote_global(dh, allow_unprivileged);
        PortalState {
            supervisor: Supervisor::new(config),
            gate: StartupGate::default(),
            grabs: ShortcutGrabs::default(),
            pickers: HashMap::new(),
            shortcuts_dialogs: HashMap::new(),
            color_pickers: HashMap::new(),
            dialogs: HashMap::new(),
            last_dialog: 0,
            notifier: Notifier::default(),
            remote: remote::RemoteSessions::default(),
        }
    }

    /// What this Skarn implements of the portal protocol, the `capabilities` every manager gets
    /// first. It is the same for every bind while Skarn runs. A missing bit is never an error
    /// for the portal: pickers and shortcuts dialogs are cancelled and grabs rejected as
    /// `unavailable`, all-outputs sources capture nothing and dialog clients are accepted without
    /// a parent. Each feature sets its bit here once it exists.
    pub fn capabilities(&self) -> Capability {
        Capability::empty()
            // All-outputs sources capture every output (crate::capture::views).
            | Capability::AllOutputsSource
            // Skarn draws the screencast picker (crate::ui::picker).
            | Capability::Picker
            // Skarn grabs global shortcuts (shortcuts) and asks for their triggers in its own
            // dialog (crate::ui::shortcuts).
            | Capability::Shortcuts
            // Cursor sessions report the pointer over a source (crate::capture::cursor).
            | Capability::CursorSessions
            // Dialog clients' windows go over the window they were asked from (dialog).
            | Capability::DialogClients
    }

    /// A new output is up: every bound manager gets its identity.
    pub fn output_added(&mut self, output: &Output) {
        for manager in self.supervisor.managers() {
            protocol::send_identity(manager, output);
        }
    }
}

/// Whether `SKARN_ALLOW_UNPRIVILEGED_PORTAL=1` was set when Skarn started: regular clients may
/// then bind `skarn_portal_manager_v1` too, so that `xdg-desktop-portal-skarn --dev` or
/// `portal-probe` can run from a terminal. Sandboxed clients, dialog clients and XWayland never
/// can. Read once; every such bind is logged as an error.
pub fn allow_unprivileged_portal() -> bool {
    static ALLOW: OnceLock<bool> = OnceLock::new();
    *ALLOW.get_or_init(|| std::env::var_os(ALLOW_UNPRIVILEGED_ENV).is_some_and(|value| value == "1"))
}
