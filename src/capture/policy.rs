//! Who may capture the screen, and who may list the windows.
//!
//! Every client falls into one [`ClientClass`], derived from its [`ClientRole`] alone:
//!
//! | Class       | Role            | Capture globals                  | Toplevel list |
//! |-------------|-----------------|----------------------------------|---------------|
//! | `Portal`    | `Portal`        | always                           | yes           |
//! | `Regular`   | `Regular`       | with `clients = "unsandboxed"`   | yes           |
//! | `Dialog`    | `PortalDialog`  | never                            | yes           |
//! | `Sandboxed` | `Sandboxed`     | never                            | no            |
//! | `Denied`    | none (XWayland) | never                            | no            |
//! | `Denied`    | `Typist`        | never                            | no            |
//!
//! The capture globals are ext-image-copy-capture-v1, the two capture source managers and
//! hyprland-toplevel-export-v1 (window previews, [`crate::capture::export`]); the toplevel list
//! is ext-foreign-toplevel-list-v1, a taskbar protocol that only carries titles and app ids.
//! Sandboxed applications always go through the portal and its picker, and
//! a dialog client (the file chooser) has no business capturing although it may see the
//! window list like any regular client. XWayland has no role: X11 clients can read each other's
//! windows anyway, but they get nothing more from Skarn. Skarn's own typist (02 §13.6) only
//! types: it sees its virtual keyboard's manager ([`may_use_typist_keyboard`]) and nothing that
//! reads the screen or the windows.
//!
//! `[capture] clients` ([`CapturePolicy`]) only decides about regular clients. The default,
//! `"unsandboxed"`, lets the tools users of a wlroots-style compositor expect (grim,
//! wl-screenrec, OBS's wlrobs) capture directly: an unsandboxed process can already read the
//! user's files and ptrace its siblings. `"portal"` is the GNOME-style alternative where every
//! capture goes through the picker.
//!
//! The policy lives in a [`PolicyCell`] shared by the filters of the capture globals
//! ([`CaptureGlobalData`]), so a config reload changes what new binds may see at once without
//! recreating a global.

use std::sync::{
    atomic::{AtomicU8, Ordering},
    Arc,
};

use serde::{Deserialize, Serialize};
use smithay::reexports::wayland_server::Client;

use crate::client::{client_role, ClientRole};

/// `[capture] clients`: which clients may use the capture globals without the portal.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum CapturePolicy {
    /// Every client that did not connect through a security context (and the portal).
    #[default]
    Unsandboxed,
    /// Only xdg-desktop-portal-skarn.
    Portal,
}

impl CapturePolicy {
    /// The config spelling, for the log.
    pub fn as_str(&self) -> &'static str {
        match self {
            CapturePolicy::Unsandboxed => "unsandboxed",
            CapturePolicy::Portal => "portal",
        }
    }
}

/// What the capture policy knows about a client.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClientClass {
    /// xdg-desktop-portal-skarn.
    Portal,
    /// A client of the display socket.
    Regular,
    /// A dialog the portal runs (the file chooser).
    Dialog,
    /// A client of a security-context listener.
    Sandboxed,
    /// XWayland, or a client without Skarn's client data.
    Denied,
}

impl ClientClass {
    /// The class of a client with `role` (`None`: no [`crate::client::ClientState`]).
    pub fn of(role: Option<&ClientRole>) -> ClientClass {
        match role {
            Some(ClientRole::Portal) => ClientClass::Portal,
            Some(ClientRole::Regular) => ClientClass::Regular,
            Some(ClientRole::PortalDialog { .. }) => ClientClass::Dialog,
            Some(ClientRole::Sandboxed(_)) => ClientClass::Sandboxed,
            Some(ClientRole::Typist) | None => ClientClass::Denied,
        }
    }
}

/// The class of `client`.
pub fn client_class(client: &Client) -> ClientClass {
    ClientClass::of(client_role(client))
}

/// Whether a client of `class` may see the capture globals (ext-image-copy-capture-v1, the
/// capture source managers and hyprland-toplevel-export-v1) under `policy`. A panel's window
/// previews are a capture like any other: under `clients = "portal"` a panel has none.
pub fn may_capture(class: ClientClass, policy: CapturePolicy) -> bool {
    match class {
        ClientClass::Portal => true,
        ClientClass::Regular => policy == CapturePolicy::Unsandboxed,
        ClientClass::Dialog | ClientClass::Sandboxed | ClientClass::Denied => false,
    }
}

/// Whether a client of `class` may see ext-foreign-toplevel-list-v1.
pub fn may_list_toplevels(class: ClientClass) -> bool {
    matches!(class, ClientClass::Portal | ClientClass::Regular | ClientClass::Dialog)
}

/// Whether a client of `class` may see the globals that control other clients' windows and the
/// workspaces (ext-workspace, wlr-foreign-toplevel-management, wlr-output-power-management): a
/// bar or a dock is an unsandboxed tool of the user's session, and nothing else needs them.
pub fn may_manage_windows(class: ClientClass) -> bool {
    class == ClientClass::Regular
}

/// Whether a client of `class` may see ext- and wlr-data-control, which read and set every
/// selection in the background: clipboard managers are unsandboxed tools of the user's session,
/// and nothing else needs them.
pub fn may_control_selection(class: ClientClass) -> bool {
    class == ClientClass::Regular
}

/// Whether a client of `class` may see wlr-output-power-management, which turns the screens
/// off: idle daemons and `wlopm` are unsandboxed tools of the user's session.
pub fn may_control_output_power(class: ClientClass) -> bool {
    class == ClientClass::Regular
}

/// Whether a client of `class` may see wlr-gamma-control, which changes what the whole display
/// shows: gammastep and its like are unsandboxed tools of the user's session.
pub fn may_control_gamma(class: ClientClass) -> bool {
    class == ClientClass::Regular
}

/// Whether a client of `class` may see ext-session-lock, which takes the screens and the input
/// from every other client: a locker is an unsandboxed tool of the user's session, and nothing
/// else needs it.
pub fn may_lock(class: ClientClass) -> bool {
    class == ClientClass::Regular
}

/// Whether `client` may see the virtual keyboard manager Skarn offers its typist: the typist
/// only. This global exists whatever `[input] virtual_devices` says, because `type` and
/// `send-keys` are the IPC's, not a client's (02 §13.7).
pub fn may_use_typist_keyboard(client: &Client) -> bool {
    matches!(client_role(client), Some(ClientRole::Typist))
}

/// The current [`CapturePolicy`], shared between [`crate::capture::CaptureState`] and the
/// capture globals' filters. Atomic because global data must be `Send + Sync`; everything runs
/// on the main thread, so relaxed ordering is enough.
#[derive(Debug)]
pub struct PolicyCell(AtomicU8);

impl PolicyCell {
    const UNSANDBOXED: u8 = 0;
    const PORTAL: u8 = 1;

    /// A cell holding `policy`.
    pub fn new(policy: CapturePolicy) -> Self {
        PolicyCell(AtomicU8::new(Self::encode(policy)))
    }

    /// The current policy.
    pub fn get(&self) -> CapturePolicy {
        match self.0.load(Ordering::Relaxed) {
            Self::UNSANDBOXED => CapturePolicy::Unsandboxed,
            // Only the two values above are ever stored; anything else fails closed.
            _ => CapturePolicy::Portal,
        }
    }

    /// Replaces the policy.
    pub fn set(&self, policy: CapturePolicy) {
        self.0.store(Self::encode(policy), Ordering::Relaxed);
    }

    fn encode(policy: CapturePolicy) -> u8 {
        match policy {
            CapturePolicy::Unsandboxed => Self::UNSANDBOXED,
            CapturePolicy::Portal => Self::PORTAL,
        }
    }
}

/// Global data of every capture global: its `GlobalDispatch::can_view` is
/// [`CaptureGlobalData::can_view`]. wayland-server neither announces a global to a client that
/// cannot view it nor lets that client bind it.
#[derive(Debug, Clone)]
pub struct CaptureGlobalData {
    /// The policy of [`crate::capture::CaptureState`].
    pub policy: Arc<PolicyCell>,
}

impl CaptureGlobalData {
    /// Whether `client` may see the global under the current policy.
    pub fn can_view(&self, client: &Client) -> bool {
        may_capture(client_class(client), self.policy.get())
    }
}

#[cfg(test)]
mod tests {
    use smithay::{reexports::wayland_server::Display, wayland::security_context::SecurityContext};

    use super::*;
    use crate::client::{test_client, ClientState, ForeignClientData};

    const CLASSES: [ClientClass; 5] = [
        ClientClass::Portal,
        ClientClass::Regular,
        ClientClass::Dialog,
        ClientClass::Sandboxed,
        ClientClass::Denied,
    ];

    #[test]
    fn capture_follows_the_class_and_the_policy() {
        for policy in [CapturePolicy::Unsandboxed, CapturePolicy::Portal] {
            assert!(may_capture(ClientClass::Portal, policy), "the portal always captures");
            assert!(!may_capture(ClientClass::Dialog, policy), "the file chooser never captures");
            assert!(!may_capture(ClientClass::Sandboxed, policy));
            assert!(!may_capture(ClientClass::Denied, policy));
        }
        assert!(may_capture(ClientClass::Regular, CapturePolicy::Unsandboxed));
        assert!(!may_capture(ClientClass::Regular, CapturePolicy::Portal));
    }

    #[test]
    fn dialogs_list_toplevels_but_sandboxes_and_xwayland_do_not() {
        let listing: Vec<ClientClass> = CLASSES.into_iter().filter(|class| may_list_toplevels(*class)).collect();
        assert_eq!(listing, [ClientClass::Portal, ClientClass::Regular, ClientClass::Dialog]);
    }

    #[test]
    fn only_regular_clients_control_selections() {
        let controlling: Vec<ClientClass> = CLASSES.into_iter().filter(|class| may_control_selection(*class)).collect();
        assert_eq!(controlling, [ClientClass::Regular]);
    }

    #[test]
    fn only_regular_clients_manage_windows() {
        let managing: Vec<ClientClass> = CLASSES.into_iter().filter(|class| may_manage_windows(*class)).collect();
        assert_eq!(managing, [ClientClass::Regular]);
    }

    #[test]
    fn roles_map_to_classes() {
        let display = Display::<()>::new().unwrap();
        let (regular, _a) = test_client(&display, ClientState::default());
        let (portal, _b) = test_client(&display, ClientState::with_role(ClientRole::Portal));
        let (dialog, _c) = test_client(&display, ClientState::with_role(ClientRole::PortalDialog { dialog: 1 }));
        let sandbox_role = ClientRole::Sandboxed(SecurityContext {
            sandbox_engine: Some("org.flatpak".into()),
            app_id: Some("org.example.App".into()),
            instance_id: None,
            creator_client_id: regular.id(),
        });
        let (sandboxed, _d) = test_client(&display, ClientState::with_role(sandbox_role));
        let (xwayland, _e) = test_client(&display, ForeignClientData);
        let (typist, _f) = test_client(&display, ClientState::with_role(ClientRole::Typist));

        assert_eq!(client_class(&regular), ClientClass::Regular);
        assert_eq!(client_class(&portal), ClientClass::Portal);
        assert_eq!(client_class(&dialog), ClientClass::Dialog);
        assert_eq!(client_class(&sandboxed), ClientClass::Sandboxed);
        assert_eq!(client_class(&xwayland), ClientClass::Denied);
        assert_eq!(client_class(&typist), ClientClass::Denied, "the typist neither captures nor lists");

        assert!(may_use_typist_keyboard(&typist));
        for other in [&regular, &portal, &dialog, &sandboxed, &xwayland] {
            assert!(!may_use_typist_keyboard(other));
        }
    }

    #[test]
    fn global_filters_follow_the_shared_policy() {
        let display = Display::<()>::new().unwrap();
        let (regular, _a) = test_client(&display, ClientState::default());
        let (portal, _b) = test_client(&display, ClientState::with_role(ClientRole::Portal));
        let (dialog, _c) = test_client(&display, ClientState::with_role(ClientRole::PortalDialog { dialog: 2 }));

        let policy = Arc::new(PolicyCell::new(CapturePolicy::default()));
        let data = CaptureGlobalData { policy: policy.clone() };
        assert!(data.can_view(&regular) && data.can_view(&portal) && !data.can_view(&dialog));

        // A reload to "portal" hides the globals from regular clients at once.
        policy.set(CapturePolicy::Portal);
        assert!(!data.can_view(&regular) && data.can_view(&portal) && !data.can_view(&dialog));
        policy.set(CapturePolicy::Unsandboxed);
        assert!(data.can_view(&regular));
    }

    #[test]
    fn policy_cell_round_trips_and_fails_closed() {
        let cell = PolicyCell::new(CapturePolicy::Portal);
        assert_eq!(cell.get(), CapturePolicy::Portal);
        cell.set(CapturePolicy::Unsandboxed);
        assert_eq!(cell.get(), CapturePolicy::Unsandboxed);
        cell.0.store(0xff, Ordering::Relaxed);
        assert_eq!(cell.get(), CapturePolicy::Portal);
    }

    #[test]
    fn policy_spellings() {
        assert_eq!(CapturePolicy::default(), CapturePolicy::Unsandboxed);
        assert_eq!(CapturePolicy::Unsandboxed.as_str(), "unsandboxed");
        assert_eq!(CapturePolicy::Portal.as_str(), "portal");
    }
}
