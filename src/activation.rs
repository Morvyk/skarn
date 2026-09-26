//! xdg-activation-v1 and urgency (01 §12, W41, W42).
//!
//! A client that wants one of its windows (or another client's) brought forward asks for an
//! activation token and hands it to `xdg_activation_v1.activate`, possibly through another
//! process (a launcher passes one to the program it starts in `XDG_ACTIVATION_TOKEN`). Skarn
//! decides when the token is made whether it may activate at all ([`TokenGrant`]):
//!
//! * a token Skarn made for a program it spawned ([`Skarn::spawn_env`](crate::state::Skarn)) is
//!   granted: the user asked for that program, so its first window may come forward;
//! * a client's token is granted only if the client had the keyboard focus and the serial it
//!   names is no older than the keyboard's last `enter` (a click or key in the focused window,
//!   not an old event replayed), and neither Skarn's dialogs nor the lock screen are up.
//!
//! A granted token no older than [`ACTIVATION_TOKEN_TTL`] activates the window
//! ([`Skarn::activate_window`]: its workspace is shown, it is raised and focused). Anything else,
//! an ungranted or stale token, only marks the window urgent, so a background program cannot
//! steal the focus but can still ask for attention. Every token is used once, and tokens nobody
//! used are dropped after [`TOKEN_MAX_AGE`].
//!
//! Urgency is a window fact ([`crate::window::set_urgent`]). Besides refused activations it comes
//! from X11's `WM_HINTS` urgency flag ([`Skarn::x11_hints_changed`]) and from a window opening on
//! a hidden workspace (the workspaces' `assign_workspace`); the window getting the keyboard focus
//! clears it ([`Skarn::activation_focus_changed`]). A workspace is urgent while one of its members
//! is (`workspace_infos`).

use std::time::{Duration, Instant};

use smithay::{
    delegate_xdg_activation,
    desktop::Window,
    input::Seat,
    reexports::wayland_server::{protocol::wl_surface::WlSurface, DisplayHandle, Resource},
    utils::Serial,
    wayland::xdg_activation::{XdgActivationHandler, XdgActivationState, XdgActivationToken, XdgActivationTokenData},
};
use tracing::debug;

use crate::{
    hooks::WindowChange,
    state::{root_surface, KeyboardFocusTarget, Skarn},
    window as win,
    workspace::ActivationSource,
};

/// Whether a token may activate a window, decided when the token is made and kept in its
/// `XdgActivationTokenData::user_data`. A token without one (none should exist) is not granted.
#[derive(Debug)]
pub struct TokenGrant(pub bool);

/// How long a granted token activates a window: past this, the program took so long to show its
/// window that the user has moved on, and it only asks for attention.
pub const ACTIVATION_TOKEN_TTL: Duration = Duration::from_secs(10);

/// Tokens older than this are dropped, used or not.
pub const TOKEN_MAX_AGE: Duration = Duration::from_secs(60);

/// The xdg-activation global and its tokens (the Skarn field `activation`).
#[derive(Debug)]
pub struct ActivationState {
    xdg: XdgActivationState,
}

impl ActivationState {
    /// Creates the `xdg_activation_v1` global, v1, for every client: the policy is in the grant,
    /// not in who may bind it (01 §15).
    pub fn new(dh: &DisplayHandle) -> ActivationState {
        ActivationState {
            xdg: XdgActivationState::new::<Skarn>(dh),
        }
    }

    /// A new token for a program Skarn starts, granted: it goes into the program's environment
    /// ([`activation_env`]).
    pub fn child_token(&mut self) -> String {
        let (token, data) = self.xdg.create_external_token(XdgActivationTokenData::default());
        data.user_data.insert_if_missing_threadsafe(|| TokenGrant(true));
        token.to_string()
    }

    /// Drops the tokens older than [`TOKEN_MAX_AGE`] at `now`.
    pub fn prune(&mut self, now: Instant) {
        self.xdg
            .retain_tokens(|_, data| keep_token(now.saturating_duration_since(data.timestamp)));
    }

    /// Removes `token` (once used, a token is gone); `true` if it was known.
    pub fn take(&mut self, token: &XdgActivationToken) -> bool {
        self.xdg.remove_token(token)
    }

    /// Whether `token` is known and granted.
    #[cfg(test)]
    fn is_granted_token(&self, token: &str) -> Option<bool> {
        self.xdg
            .data_for_token(&XdgActivationToken::from(token.to_owned()))
            .map(is_granted)
    }
}

/// Whether the token behind `data` was granted ([`TokenGrant`]).
pub fn is_granted(data: &XdgActivationTokenData) -> bool {
    data.user_data.get::<TokenGrant>().is_some_and(|grant| grant.0)
}

/// Whether a token of `age` activates its window: granted and within [`ACTIVATION_TOKEN_TTL`].
pub fn activates(granted: bool, age: Duration) -> bool {
    granted && age <= ACTIVATION_TOKEN_TTL
}

/// Whether a token of `age` is kept ([`TOKEN_MAX_AGE`]).
pub fn keep_token(age: Duration) -> bool {
    age <= TOKEN_MAX_AGE
}

/// What the grant of a client's token depends on, gathered when the token is made.
#[derive(Clone, Copy, Debug, Default)]
pub struct GrantFacts {
    /// The token's client is the client of the keyboard focus (a window's, a popup's or a layer
    /// surface's).
    pub focused_client: bool,
    /// The serial the token names, if it names one of Skarn's seat.
    pub serial: Option<Serial>,
    /// The serial of the keyboard's last `enter`, if it ever entered a surface.
    pub last_enter: Option<Serial>,
    /// One of Skarn's dialogs is up.
    pub dialogs_up: bool,
    /// The session is locked.
    pub locked: bool,
}

/// Whether a client's token is granted (01 §12.2): its client has the keyboard focus, it names a
/// serial of Skarn's seat no older than the keyboard's last `enter`, and neither Skarn's dialogs
/// nor the lock are up.
pub fn grants(facts: &GrantFacts) -> bool {
    let recent = match (facts.serial, facts.last_enter) {
        (Some(serial), Some(enter)) => serial.is_no_older_than(&enter),
        _ => false,
    };
    facts.focused_client && recent && !facts.dialogs_up && !facts.locked
}

/// The environment that hands `token` to a program Skarn starts: `XDG_ACTIVATION_TOKEN`, which
/// Wayland toolkits read, and `DESKTOP_STARTUP_ID`, the startup-notification name some still
/// read (and X11 toolkits pass on).
pub fn activation_env(token: &str) -> [(&'static str, String); 2] {
    [
        ("XDG_ACTIVATION_TOKEN", token.to_owned()),
        ("DESKTOP_STARTUP_ID", token.to_owned()),
    ]
}

impl Skarn {
    /// The grant of a token a client made with `data` ([`grants`]).
    fn token_grant(&self, data: &XdgActivationTokenData) -> bool {
        let keyboard = self.seat.get_keyboard();
        let focus_client = keyboard
            .as_ref()
            .and_then(|keyboard| keyboard.current_focus())
            .and_then(|focus| focus.surface())
            .and_then(|surface| surface.client())
            .map(|client| client.id());
        let facts = GrantFacts {
            focused_client: data.client_id.is_some() && data.client_id == focus_client,
            serial: data
                .serial
                .as_ref()
                .filter(|(_, seat)| Seat::<Skarn>::from_resource(seat).is_some_and(|seat| seat == self.seat))
                .map(|(serial, _)| *serial),
            last_enter: keyboard.as_ref().and_then(|keyboard| keyboard.last_enter()),
            dialogs_up: self.ui.is_modal(),
            locked: self.is_locked(),
        };
        grants(&facts)
    }

    /// Whether `window` holds the keyboard focus itself.
    fn has_keyboard_focus(&self, window: &Window) -> bool {
        self.seat
            .get_keyboard()
            .and_then(|keyboard| keyboard.current_focus())
            .is_some_and(|focus| focus.same_window(window))
    }

    /// Marks `window` urgent unless it holds the keyboard focus, reporting a change.
    fn mark_urgent(&mut self, window: &Window) {
        if !self.has_keyboard_focus(window) && win::set_urgent(window, true) {
            self.on_window_changed(window, WindowChange::URGENT);
        }
    }

    /// The keyboard focus moved to `focus` (the `on_focus_changed` hook): the window that has it,
    /// or whose popup has it, asks for attention no more.
    pub(crate) fn activation_focus_changed(&mut self, focus: Option<&KeyboardFocusTarget>) {
        let window = match focus {
            Some(KeyboardFocusTarget::Window(window)) => Some(window.clone()),
            Some(KeyboardFocusTarget::Popup(popup)) => self.window_for_surface_tree(popup.wl_surface()),
            Some(KeyboardFocusTarget::Layer(_) | KeyboardFocusTarget::Lock(_)) | None => None,
        };
        if let Some(window) = window {
            if win::set_urgent(&window, false) {
                self.on_window_changed(&window, WindowChange::URGENT);
            }
        }
    }

    /// An X11 window's `WM_HINTS` changed (or it was just mapped): its urgency flag is followed.
    /// Only a change of the flag counts, so that hints changing for another reason (an icon) do
    /// not clear an urgency that came from elsewhere. A window that sets the flag while it has
    /// the keyboard focus is not marked; one that clears it asks for attention no more.
    pub(crate) fn x11_hints_changed(&mut self, window: &Window) {
        let hint = window
            .x11_surface()
            .and_then(|surface| surface.hints())
            .is_some_and(|hints| hints.urgent);
        if !win::set_x11_urgency_hint(window, hint) {
            return;
        }
        if hint {
            debug!(title = win::title(window), "x11 window sets its urgency hint");
            self.mark_urgent(window);
        } else if win::set_urgent(window, false) {
            self.on_window_changed(window, WindowChange::URGENT);
        }
    }
}

impl XdgActivationHandler for Skarn {
    fn activation_state(&mut self) -> &mut XdgActivationState {
        &mut self.activation.xdg
    }

    /// Every token is kept, granted or not, so that an ungranted one still marks its window
    /// urgent when it is used.
    fn token_created(&mut self, _token: XdgActivationToken, data: XdgActivationTokenData) -> bool {
        self.activation.prune(Instant::now());
        let granted = self.token_grant(&data);
        data.user_data.insert_if_missing_threadsafe(|| TokenGrant(granted));
        debug!(granted, app_id = ?data.app_id, "activation token created");
        true
    }

    fn request_activation(&mut self, token: XdgActivationToken, data: XdgActivationTokenData, surface: WlSurface) {
        self.activation.take(&token);
        self.activation.prune(Instant::now());
        // Layer surfaces, popups' parents that are not windows and unknown surfaces are ignored.
        let Some(window) = self.window_for_surface(&root_surface(&surface)) else {
            debug!(surface = ?surface.id(), "activation of a surface that is not a window");
            return;
        };
        if win::is_override_redirect(&window) {
            return;
        }
        if activates(is_granted(&data), data.timestamp.elapsed()) {
            self.activate_window(&window, ActivationSource::Protocol);
        } else {
            debug!(title = win::title(&window), "activation refused, the window is urgent");
            self.mark_urgent(&window);
        }
    }
}

delegate_xdg_activation!(Skarn);

#[cfg(test)]
mod tests {
    use std::{
        sync::Arc,
        time::{Duration, Instant},
    };

    use smithay::{
        desktop::Window,
        reexports::wayland_server::{Display, Resource},
        utils::{Serial, SERIAL_COUNTER},
        wayland::{
            seat::WaylandFocus,
            xdg_activation::{XdgActivationHandler, XdgActivationToken, XdgActivationTokenData},
        },
    };

    use super::*;
    use crate::{
        input::seat_tests::{App, Harness},
        ipc::actions::{ActionContext, ActionStart},
    };

    /*
     * The rules
     */

    fn serial(n: u32) -> Serial {
        Serial::from(n)
    }

    #[test]
    fn the_grant_rule_table() {
        let granted = GrantFacts {
            focused_client: true,
            serial: Some(serial(10)),
            last_enter: Some(serial(10)),
            dialogs_up: false,
            locked: false,
        };
        assert!(grants(&granted), "the focused client, a serial of the current enter");
        assert!(grants(&GrantFacts {
            serial: Some(serial(12)),
            ..granted
        }));

        // Every row that fails one condition.
        let refused = [
            (
                "another client",
                GrantFacts {
                    focused_client: false,
                    ..granted
                },
            ),
            (
                "no serial",
                GrantFacts {
                    serial: None,
                    ..granted
                },
            ),
            (
                "a serial from before the enter",
                GrantFacts {
                    serial: Some(serial(9)),
                    ..granted
                },
            ),
            (
                "no enter ever",
                GrantFacts {
                    last_enter: None,
                    ..granted
                },
            ),
            (
                "a dialog is up",
                GrantFacts {
                    dialogs_up: true,
                    ..granted
                },
            ),
            (
                "locked",
                GrantFacts {
                    locked: true,
                    ..granted
                },
            ),
        ];
        for (why, facts) in refused {
            assert!(!grants(&facts), "{why}");
        }
        assert!(!grants(&GrantFacts::default()));
    }

    #[test]
    fn a_granted_token_activates_only_within_its_ttl() {
        assert!(activates(true, Duration::ZERO));
        assert!(activates(true, ACTIVATION_TOKEN_TTL));
        assert!(!activates(true, ACTIVATION_TOKEN_TTL + Duration::from_millis(1)));
        assert!(!activates(false, Duration::ZERO), "an ungranted token never activates");
    }

    #[test]
    fn children_get_the_token_under_both_names() {
        let env = activation_env("abc");
        assert_eq!(
            env,
            [
                ("XDG_ACTIVATION_TOKEN", "abc".to_owned()),
                ("DESKTOP_STARTUP_ID", "abc".to_owned())
            ]
        );
    }

    /*
     * The token store, without a compositor
     */

    fn store() -> (Display<Skarn>, ActivationState) {
        let display = Display::<Skarn>::new().expect("a display");
        let state = ActivationState::new(&display.handle());
        (display, state)
    }

    #[test]
    fn child_tokens_are_granted_and_used_once() {
        let (_display, mut state) = store();
        let token = state.child_token();
        assert_eq!(state.is_granted_token(&token), Some(true));
        let token = XdgActivationToken::from(token);
        assert!(state.take(&token));
        assert!(!state.take(&token), "a token is used once");
        assert_eq!(state.is_granted_token(&token), None);
    }

    #[test]
    fn old_tokens_are_pruned() {
        let (_display, mut state) = store();
        let now = Instant::now();
        let first = state.child_token();
        let second = state.child_token();
        // Half their lifetime on, both are kept; an hour on, both are gone.
        state.prune(now + TOKEN_MAX_AGE / 2);
        assert!(state.is_granted_token(&first).is_some() && state.is_granted_token(&second).is_some());
        state.prune(now + Duration::from_secs(3600));
        assert_eq!(state.is_granted_token(&first), None);
        assert_eq!(state.is_granted_token(&second), None);
        assert!(keep_token(TOKEN_MAX_AGE));
        assert!(!keep_token(TOKEN_MAX_AGE + Duration::from_millis(1)));
    }

    /*
     * On a whole compositor (`crate::input::seat_tests`'s harness)
     */

    /// Opens a window of `app` and returns the compositor's window for it.
    fn open(harness: &mut Harness, app: &mut App) -> Window {
        let toplevel = app.window(harness, 300, 200);
        let id = wayland_client::Proxy::id(&toplevel.surface).protocol_id();
        harness
            .state
            .managed_windows()
            .find(|window| {
                window
                    .wl_surface()
                    .is_some_and(|surface| surface.id().protocol_id() == id)
            })
            .cloned()
            .expect("the window is managed")
    }

    fn run(harness: &mut Harness, action: &str) {
        let action: skarn_ipc::Action = action.parse().expect("a valid action");
        match harness.state.run_action(&action, &ActionContext::bind()) {
            ActionStart::Done(Ok(_)) => {}
            ActionStart::Done(Err(err)) => panic!("{action:?} failed: {}", err.code.as_str()),
            ActionStart::Pending(_) => panic!("{action:?} answers at once"),
        }
    }

    /// A token made by the client of `requester` with `serial` on its `wl_seat`, as Smithay's
    /// dispatch makes one (the handler first, then the store).
    fn client_token(harness: &mut Harness, requester: &Window, serial: Serial) -> XdgActivationToken {
        let surface = requester.wl_surface().expect("a Wayland window").into_owned();
        let client = surface.client().expect("a live client");
        let wl_seat = harness
            .state
            .seat
            .client_seats(&client)
            .pop()
            .expect("the client bound wl_seat");
        let data = XdgActivationTokenData {
            client_id: Some(client.id()),
            serial: Some((serial, wl_seat)),
            surface: Some(surface),
            ..XdgActivationTokenData::default()
        };
        let (token, stored) = harness.state.activation_state().create_external_token(data.clone());
        let token = token.clone();
        assert!(Arc::ptr_eq(&stored.user_data, &data.user_data));
        assert!(harness.state.token_created(token.clone(), data));
        token
    }

    fn activate(harness: &mut Harness, token: &XdgActivationToken, target: &Window) {
        let data = harness
            .state
            .activation_state()
            .data_for_token(token)
            .cloned()
            .expect("a known token");
        let surface = target.wl_surface().expect("a Wayland window").into_owned();
        harness.state.request_activation(token.clone(), data, surface);
    }

    fn focused(harness: &Harness) -> Option<Window> {
        match harness.state.seat.get_keyboard()?.current_focus()? {
            KeyboardFocusTarget::Window(window) => Some(window),
            _ => None,
        }
    }

    fn workspace_urgent(harness: &Harness, reference: &str) -> bool {
        harness
            .state
            .workspace_infos()
            .into_iter()
            .find(|info| info.reference == reference)
            .expect("the workspace exists")
            .urgent
    }

    /// Workspace 1 holds `background` (hidden), workspace 2 `front` (shown and focused), each of
    /// its own client.
    fn background_and_front() -> Option<(Harness, App, App, Window, Window)> {
        let mut harness = Harness::new()?;
        harness.add_output("A", (1920, 1080), (0, 0));
        let mut back_app = harness.connect();
        let background = open(&mut harness, &mut back_app);
        run(&mut harness, r#"{"focus-workspace": 2}"#);
        let mut front_app = harness.connect();
        let front = open(&mut harness, &mut front_app);
        assert!(!harness
            .state
            .workspaces
            .set
            .is_visible(harness.state.workspaces.set.workspace_of(&background).unwrap()));
        assert_eq!(focused(&harness).as_ref(), Some(&front));
        Some((harness, back_app, front_app, background, front))
    }

    #[test]
    fn a_granted_token_pulls_a_hidden_window_forward() {
        let Some((mut harness, _back, _front_app, background, front)) = background_and_front() else {
            return;
        };
        // A click in the focused window: a serial after its enter.
        let token = client_token(&mut harness, &front, SERIAL_COUNTER.next_serial());
        assert_eq!(harness.state.activation.is_granted_token(&token), Some(true));
        activate(&mut harness, &token, &background);

        let set = &harness.state.workspaces.set;
        assert!(
            set.is_visible(set.workspace_of(&background).unwrap()),
            "its workspace is shown"
        );
        assert_eq!(focused(&harness).as_ref(), Some(&background), "and it has the focus");
        assert!(!win::is_urgent(&background));
        assert_eq!(harness.state.activation.is_granted_token(&token), None, "used once");
    }

    #[test]
    fn without_a_grant_the_window_and_its_workspace_become_urgent_until_focused() {
        let Some((mut harness, _back, _front_app, background, front)) = background_and_front() else {
            return;
        };
        // An old serial, from before the keyboard entered the focused window.
        let token = client_token(&mut harness, &front, Serial::from(0));
        assert_eq!(harness.state.activation.is_granted_token(&token), Some(false));
        activate(&mut harness, &token, &background);

        assert_eq!(focused(&harness).as_ref(), Some(&front), "the focus stays");
        assert!(win::is_urgent(&background));
        assert!(workspace_urgent(&harness, "1"));
        assert!(!workspace_urgent(&harness, "2"));

        // A token of a client without the focus is refused as well; the focused window itself is
        // never marked.
        let token = client_token(&mut harness, &background, SERIAL_COUNTER.next_serial());
        assert_eq!(harness.state.activation.is_granted_token(&token), Some(false));
        activate(&mut harness, &token, &front);
        assert!(!win::is_urgent(&front));

        // Focusing it clears both.
        run(&mut harness, r#"{"focus-workspace": 1}"#);
        assert_eq!(focused(&harness).as_ref(), Some(&background));
        assert!(!win::is_urgent(&background));
        assert!(!workspace_urgent(&harness, "1"));
    }

    #[test]
    fn only_spawned_children_get_a_token() {
        let Some(mut harness) = Harness::new() else {
            return;
        };
        let names = |env: &[(&str, String)]| {
            env.iter()
                .filter(|(name, _)| *name == "XDG_ACTIVATION_TOKEN" || *name == "DESKTOP_STARTUP_ID")
                .map(|(_, value)| value.clone())
                .collect::<Vec<_>>()
        };
        assert!(
            names(&harness.state.child_env()).is_empty(),
            "the portal's environment has none"
        );
        let env = harness.state.spawn_env();
        let tokens = names(&env);
        assert_eq!(tokens.len(), 2);
        assert_eq!(tokens[0], tokens[1], "both names carry the same token");
        assert_eq!(harness.state.activation.is_granted_token(&tokens[0]), Some(true));
        let other = names(&harness.state.spawn_env());
        assert_ne!(other[0], tokens[0], "every child gets its own");
    }
}
