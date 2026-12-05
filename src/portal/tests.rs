//! `skarn_portal_v1` as the portal sees it, in one process.
//!
//! [`TestState`] is a compositor with nothing but what the manager reads: outputs carrying their
//! identities, the sizes of listed windows, a session environment, and the real [`PortalState`]
//! (its supervisor stays `Idle`: no process is started). Clients are wayland-client connections
//! over socket pairs, inserted with the [`ClientState`] (and so the role) a real client would
//! have; both ends run on the test thread and take turns until the answer to a
//! `wl_display.sync` arrives, as in the capture harness (`src/capture/tests.rs`).
//!
//! What is covered: who sees the manager and the screenshot manager (per role, with and without
//! the development switch),
//! what a bind gets and in which order, the identities of outputs that appear later, export
//! batches, `ready` and the startup gate, screencast pickers from their configuration to every
//! answer and every reason to cancel, global shortcut grabs from their registration to every
//! key and every way to let go of them, shortcuts dialogs in both modes from their rows to every
//! answer and every reason to cancel, with their checks and errors, the all-outputs source, dialog
//! clients (the sockets they come from, what they see, the parent they get, `parent_closed` and
//! the end of the link), window sizes, screenshot pickers (one source, nothing remembered),
//! colour pickers from a click to its answer and every reason to cancel, and what becomes of a
//! string that is too long.
//!
//! The parents of dialog clients are real windows: toplevels of an application's connection
//! (xdg-shell), which a test names with a `parent_window` of its choosing, as
//! `Skarn::resolve_parent_window` would resolve it. Closing one tells the portal state what
//! `Skarn::on_window_closed` tells it.
//!
//! The pickers, shortcuts dialogs and colour pickers are real ([`ScreencastPicker`],
//! [`ShortcutsDialog`], [`ColorPicker`]), shown by a real modal manager ([`Ui`]) without a seat,
//! and operated with keys and clicks on a made-up clock, as the portal's `portal-probe` operates
//! them on a running Skarn with a keyboard and a mouse. Keys for
//! global shortcuts, and the chords assigned in shortcuts dialogs, go through the real keyboard
//! filter ([`KeyFilter`]) first, as Skarn's keyboard handling sends them.

use std::{
    collections::HashMap,
    fmt::Debug,
    os::{
        fd::{AsFd, OwnedFd},
        unix::net::{UnixDatagram, UnixStream},
    },
    sync::Arc,
    time::Duration,
};

use skarn_protocols::portal::v1::client::{
    skarn_color_picker_v1::{self, SkarnColorPickerV1},
    skarn_notifier_v1::{self, SkarnNotifierV1},
    skarn_portal_dialog_v1::{self, SkarnPortalDialogV1},
    skarn_portal_manager_v1::{self, DialogFlags, SkarnPortalManagerV1},
    skarn_screencast_picker_v1::{self, PersistMode, SkarnScreencastPickerV1, SourceType},
    skarn_screenshot_manager_v1::SkarnScreenshotManagerV1,
    skarn_shortcut_v1::{self, SkarnShortcutV1},
    skarn_shortcuts_dialog_v1::{self, Mode, RowFlags, SkarnShortcutsDialogV1},
};
use skarn_protocols::portal::v1::server::{
    skarn_screencast_picker_v1::{PersistMode as ServerPersistMode, SourceType as ServerSourceType},
    skarn_shortcuts_dialog_v1::{CancelReason as ServerCancelReason, Mode as ServerMode},
};
use smithay::{
    backend::input::ButtonState,
    desktop::Window,
    input::{
        keyboard::{Keycode, Keysym, ModifiersState},
        SeatHandler, SeatState,
    },
    output::{Mode as OutputMode, Output, PhysicalProperties, Subpixel},
    reexports::{
        wayland_protocols::ext::image_capture_source::v1::server::ext_image_capture_source_v1::ExtImageCaptureSourceV1 as ServerSource,
        wayland_server::{
            backend::{ClientData, ObjectId},
            protocol::{wl_seat, wl_surface::WlSurface as ServerSurface},
            Client, Display,
        },
    },
    utils::{IsAlive, Logical, Point, Rectangle, Serial, Size},
    wayland::{
        compositor::{CompositorClientState, CompositorHandler, CompositorState},
        security_context::SecurityContext,
        shell::xdg::{PopupSurface, PositionerState, ToplevelSurface, XdgShellHandler, XdgShellState},
    },
};
use wayland_client::{
    backend::protocol::ProtocolError,
    delegate_noop,
    protocol::{wl_callback::WlCallback, wl_compositor::WlCompositor, wl_registry::WlRegistry, wl_surface::WlSurface},
    Connection, DispatchError, EventQueue, Proxy, QueueHandle, WEnum,
};
use wayland_protocols::{
    ext::image_capture_source::v1::client::ext_image_capture_source_v1::ExtImageCaptureSourceV1,
    xdg::shell::client::{xdg_surface::XdgSurface, xdg_toplevel::XdgToplevel, xdg_wm_base::XdgWmBase},
};

use super::{
    notify::{self, Notification, NotifyActions, NotifyUnavailable, Urgency},
    protocol::{self, PortalHandler, MAX_GRABS, MAX_ROWS, MAX_STRING},
    supervisor::apply_env_config,
    PortalState,
};
use crate::{
    backend::scanner::OutputIdentity,
    capture::{
        policy::{CapturePolicy, PolicyCell},
        toplevels::MAX_TEXT,
        CaptureSource,
    },
    client::{test_client, ClientRole, ClientState, DialogId, ForeignClientData},
    config::{default_binds, parse_chord, parse_keybind, Action, Command, GeneralConfig, Keybind},
    input::{KeyAction, KeyFilter},
    state::Skarn,
    ui::{
        color_picker::{self, ColorPicker},
        kit::widget_id,
        output_logical,
        picker::{AppInfo, OutputEntry, PickerPurpose, PickerSpec, ScreencastPicker, WindowEntry, MAX_PRESELECTS},
        shortcuts::{taken, RowSpec, ShortcutsDialog, ShortcutsSpec},
        Cancel, Modal, ModalOwner, Outcome, PickerOutcome, PointerSpot, RepeatInfo, ShortcutsOutcome, SourceKey, Ui,
        UiKey, MAX_MODALS,
    },
};

const MANAGER: &str = "skarn_portal_manager_v1";
const SCREENSHOTS: &str = "skarn_screenshot_manager_v1";
const NOTIFIER: &str = "skarn_notifier_v1";
/// A window the compositor lists: identifier, client area width and height.
const WINDOW: (&str, i32, i32) = ("f3a9c0de5b7a4e1f8d2c6b9a0e4f7d13", 1280, 800);

/*
 * The compositor
 */

/// A compositor with outputs, windows and an environment, and the portal state under test.
struct TestState {
    portal: PortalState,
    outputs: Vec<Output>,
    /// The listed windows' client area sizes, by identifier.
    windows: HashMap<String, Size<i32, Logical>>,
    /// The session environment as a bind rebuilds it.
    env: Vec<(&'static str, String)>,
    /// How often the environment was rebuilt.
    refreshes: usize,
    /// The startup commands the gate let through.
    started: Vec<String>,
    /// The modal manager showing the pickers, on the first output.
    ui: Ui,
    /// The made-up time.
    now: Duration,
    /// The pickers shown, and how they were configured.
    pickers: Vec<(ObjectId, PickerSpec)>,
    /// The shortcuts dialogs shown, and how they were described.
    shortcuts: Vec<(ObjectId, ShortcutsSpec)>,
    /// The colour pickers shown, and the window each was asked from.
    color_pickers: Vec<(ObjectId, String)>,
    /// The shown pickers, shortcuts dialogs and colour pickers destroyed before they were
    /// answered.
    gone: Vec<ObjectId>,
    /// Skarn's key bindings, which global shortcuts never take.
    binds: Vec<Keybind>,
    /// The keys whose releases the keyboard filter swallows for Skarn.
    suppressed: Vec<Keycode>,
    /// `wl_compositor`, xdg-shell and a seat state for it: the applications' windows.
    compositor: CompositorState,
    xdg_shell: XdgShellState,
    seat_state: SeatState<TestState>,
    /// The toplevels clients created that no test made a window of yet.
    new_toplevels: Vec<ToplevelSurface>,
    /// The windows dialog clients may go over, by the `parent_window` that names them.
    parents: HashMap<String, Window>,
    /// The dialog clients whose parent closed, in the order they were told.
    parents_closed: Vec<DialogId>,
    /// The dialog clients whose link ended.
    dialogs_gone: Vec<DialogId>,
}

impl TestState {
    /// What `Skarn::ui_apply` does with the dialogs: the next one shown on the first output,
    /// the answers sent. A session that starts lets go of the global shortcuts held down, as
    /// `Skarn::ui_start_session` does.
    fn apply_ui(&mut self) {
        let host = self.outputs.first().cloned();
        let modal = self.ui.is_modal();
        for (owner, outcome) in self.ui.apply_detached(host.as_ref(), self.now) {
            match (owner, outcome) {
                (ModalOwner::Picker(picker), Outcome::Picker(outcome)) => {
                    protocol::answer_picker(&mut self.portal, &picker, outcome);
                }
                (ModalOwner::Shortcuts(dialog), Outcome::Shortcuts(outcome)) => {
                    protocol::answer_shortcuts(&mut self.portal, &dialog, outcome);
                }
                (ModalOwner::ColorPicker(picker), Outcome::ColorPicker(outcome)) => {
                    protocol::answer_color_picker(&mut self.portal, &picker, outcome);
                }
                (owner, outcome) => panic!("{owner:?} was answered {outcome:?}"),
            }
        }
        if !modal && self.ui.is_modal() {
            self.portal.grabs.release_all(self.now);
        }
    }

    /// What `Skarn::on_keyboard_key` does with a key event the keyboard filter intercepted: the
    /// dialogs and the global shortcuts get theirs. Bindings and VT switches are Skarn's alone.
    fn apply_key(&mut self, action: Option<KeyAction>) {
        match action {
            Some(KeyAction::Ui(key)) => {
                self.ui.key(&key, self.now, RepeatInfo::new(600, 0));
                self.apply_ui();
            }
            Some(KeyAction::Release(keycode)) => self.ui.key_released(keycode),
            Some(KeyAction::ShortcutDown(keycode, grab)) => self.portal.grabs.press(keycode, grab, self.now),
            Some(KeyAction::ShortcutUp(keycode)) => {
                self.portal.grabs.release(keycode, self.now);
            }
            Some(
                KeyAction::ReleaseBind(_) | KeyAction::TapBind(_) | KeyAction::Bind(_)
                | KeyAction::RepeatBind(_)
                | KeyAction::VtSwitch(_)
                | KeyAction::Swallowed
                | KeyAction::ClientBind { .. }
                | KeyAction::Shell(_)
                | KeyAction::LockUi(_),
            )
            | None => {}
        }
    }
}

impl PortalHandler for TestState {
    fn portal_state(&mut self) -> &mut PortalState {
        &mut self.portal
    }

    fn portal_state_and_binds(&mut self) -> (&mut PortalState, &[Keybind]) {
        (&mut self.portal, &self.binds)
    }

    fn portal_outputs(&self) -> Vec<Output> {
        self.outputs.clone()
    }

    fn portal_refresh_env(&mut self) {
        self.refreshes += 1;
        let env = self.env.iter().map(|(name, value)| (*name, value.as_str()));
        self.portal.supervisor.update_env(env);
    }

    /// What `Skarn::release_startup_gate` does, without spawning.
    fn portal_ready(&mut self) {
        let commands = self.portal.gate.open();
        self.started.extend(commands);
    }

    fn portal_toplevel_size(&self, identifier: &str) -> Option<Size<i32, Logical>> {
        self.windows.get(identifier).copied()
    }

    /// What `Skarn::show_screencast_picker` and `Skarn::ui_open` do, with the model built from
    /// the outputs and windows here (no parent: nothing resolves one).
    fn portal_show_picker(&mut self, picker: ObjectId, spec: PickerSpec) {
        self.pickers.push((picker.clone(), spec.clone()));
        let outputs = self.outputs.iter().map(OutputEntry::of).collect();
        let mut windows: Vec<WindowEntry> = self
            .windows
            .iter()
            .map(|(identifier, size)| WindowEntry {
                identifier: identifier.clone(),
                title: format!("Window {identifier}"),
                app: "Test".into(),
                icon: Default::default(),
                size: *size,
            })
            .collect();
        windows.sort_by(|a, b| a.identifier.cmp(&b.identifier));
        let mut dialog = ScreencastPicker::new(spec, AppInfo::default());
        dialog.update(outputs, windows);
        let owner = ModalOwner::Picker(picker);
        if self.outputs.is_empty() {
            self.ui.refuse(owner, Cancel::Unavailable);
        } else {
            self.ui.enqueue(Modal::new(dialog), owner, None);
        }
        self.apply_ui();
    }

    fn portal_picker_gone(&mut self, picker: ObjectId) {
        self.gone.push(picker.clone());
        self.ui.remove_owner(ModalOwner::Picker(picker));
        self.apply_ui();
    }

    /// What `Skarn::show_shortcuts_dialog` and `Skarn::ui_open` do, with what is taken read from
    /// the grabs and the binds here (no parent and no application names: nothing resolves them).
    fn portal_show_shortcuts(&mut self, dialog: ObjectId, spec: ShortcutsSpec) {
        self.shortcuts.push((dialog.clone(), spec.clone()));
        let rows: Vec<&str> = spec.rows.iter().map(|row| row.id.as_str()).collect();
        let taken = taken(&self.portal.grabs, &self.binds, &spec.app_id, &rows, |_| None);
        let mut modal = ShortcutsDialog::new(spec, AppInfo::default());
        modal.update(taken);
        let owner = ModalOwner::Shortcuts(dialog);
        if self.outputs.is_empty() {
            self.ui.refuse(owner, Cancel::Unavailable);
        } else {
            self.ui.enqueue(Modal::new(modal), owner, None);
        }
        self.apply_ui();
    }

    fn portal_shortcuts_gone(&mut self, dialog: ObjectId) {
        self.gone.push(dialog.clone());
        self.ui.remove_owner(ModalOwner::Shortcuts(dialog));
        self.apply_ui();
    }

    fn portal_parent_window(&self, parent_window: &str) -> Option<Window> {
        self.parents.get(parent_window).filter(|window| window.alive()).cloned()
    }

    fn portal_dialog_gone(&mut self, dialog: DialogId) {
        self.dialogs_gone.push(dialog);
    }

    /// What `Skarn::show_color_picker` and `Skarn::ui_open` do (no parent and no application
    /// name: nothing resolves them).
    fn portal_show_color_picker(&mut self, picker: ObjectId, parent_window: &str) {
        self.color_pickers.push((picker.clone(), parent_window.to_owned()));
        let owner = ModalOwner::ColorPicker(picker);
        if self.outputs.is_empty() {
            self.ui.refuse(owner, Cancel::Unavailable);
        } else {
            self.ui.enqueue(Modal::new(ColorPicker::new(None)), owner, None);
        }
        self.apply_ui();
    }

    fn portal_color_picker_gone(&mut self, picker: ObjectId) {
        self.gone.push(picker.clone());
        self.ui.remove_owner(ModalOwner::ColorPicker(picker));
        self.apply_ui();
    }
}
crate::delegate_portal!(TestState);
crate::delegate_capture_sources!(TestState);

impl CompositorHandler for TestState {
    fn compositor_state(&mut self) -> &mut CompositorState {
        &mut self.compositor
    }

    fn client_compositor_state<'a>(&self, client: &'a Client) -> &'a CompositorClientState {
        &client
            .get_data::<ClientState>()
            .expect("a client with a ClientState")
            .compositor_state
    }

    fn commit(&mut self, _surface: &ServerSurface) {}
}
crate::dispatch::delegate_compositor!(TestState);

impl XdgShellHandler for TestState {
    fn xdg_shell_state(&mut self) -> &mut XdgShellState {
        &mut self.xdg_shell
    }

    fn new_toplevel(&mut self, surface: ToplevelSurface) {
        self.new_toplevels.push(surface);
    }

    fn new_popup(&mut self, _surface: PopupSurface, _positioner: PositionerState) {}

    fn grab(&mut self, _surface: PopupSurface, _seat: wl_seat::WlSeat, _serial: Serial) {}

    fn reposition_request(&mut self, _surface: PopupSurface, _positioner: PositionerState, _token: u32) {}

    /// What `Skarn::on_window_closed` tells the portal state (`Skarn::portal_window_closed`).
    fn toplevel_destroyed(&mut self, surface: ToplevelSurface) {
        let closed: Vec<Window> = self
            .parents
            .values()
            .filter(|window| window.toplevel() == Some(&surface))
            .cloned()
            .collect();
        for window in closed {
            let dialogs = self.portal.dialog_parent_closed(&window);
            self.parents_closed.extend(dialogs);
        }
    }
}
crate::dispatch::delegate_xdg_shell!(TestState);

/// xdg-shell's popups need a seat handler; no seat is created.
impl smithay::wayland::pointer_constraints::PointerConstraintsHandler for TestState {}

impl SeatHandler for TestState {
    type KeyboardFocus = ServerSurface;
    type PointerFocus = ServerSurface;
    type TouchFocus = ServerSurface;

    fn seat_state(&mut self) -> &mut SeatState<Self> {
        &mut self.seat_state
    }
}

/// The display serving [`TestState`].
struct Harness {
    display: Display<TestState>,
    state: TestState,
    /// Where [`PortalState::new`] put the global it creates for Skarn. No client connects to it:
    /// the global under test is created for [`TestState`] on `display`.
    _skarn: Display<Skarn>,
}

impl Harness {
    /// A compositor whose manager global has the development switch `allow_unprivileged`.
    fn new(allow_unprivileged: bool) -> Self {
        let display = Display::<TestState>::new().unwrap();
        let skarn = Display::<Skarn>::new().unwrap();
        let portal = PortalState::new(&skarn.handle(), &GeneralConfig::default());
        protocol::create_global::<TestState>(&display.handle(), allow_unprivileged);
        protocol::create_screenshot_global::<TestState>(&display.handle(), allow_unprivileged);
        notify::create_notifier_global::<TestState>(&display.handle(), allow_unprivileged);
        let compositor = CompositorState::new::<TestState>(&display.handle());
        let xdg_shell = XdgShellState::new::<TestState>(&display.handle());
        let state = TestState {
            portal,
            outputs: Vec::new(),
            windows: HashMap::from([(WINDOW.0.to_string(), Size::from((WINDOW.1, WINDOW.2)))]),
            env: vec![
                ("WAYLAND_DISPLAY", "wayland-1".into()),
                ("XDG_CURRENT_DESKTOP", "skarn".into()),
            ],
            refreshes: 0,
            started: Vec::new(),
            ui: Ui::default(),
            now: Duration::ZERO,
            pickers: Vec::new(),
            shortcuts: Vec::new(),
            color_pickers: Vec::new(),
            gone: Vec::new(),
            binds: default_binds(),
            suppressed: Vec::new(),
            compositor,
            xdg_shell,
            seat_state: SeatState::new(),
            new_toplevels: Vec::new(),
            parents: HashMap::new(),
            parents_closed: Vec::new(),
            dialogs_gone: Vec::new(),
        };
        Harness {
            display,
            state,
            _skarn: skarn,
        }
    }

    /// An output named `name` with `identity` in its user data, as `connector_connected` stores
    /// it; `None` stores none. It shows 1920 x 1080 pixels, right of the others.
    fn output(&mut self, name: &str, identity: Option<[&str; 3]>) -> Output {
        let physical = PhysicalProperties {
            size: (600, 340).into(),
            subpixel: Subpixel::Unknown,
            make: "Skarn".into(),
            model: "Test".into(),
            serial_number: String::new(),
        };
        let output = Output::new(name.into(), physical);
        let mode = OutputMode {
            size: (1920, 1080).into(),
            refresh: 60_000,
        };
        let x = 1920 * self.state.outputs.len() as i32;
        output.change_current_state(Some(mode), None, None, Some((x, 0).into()));
        if let Some([make, model, serial]) = identity {
            output.user_data().insert_if_missing(|| OutputIdentity {
                make: make.into(),
                model: model.into(),
                serial: serial.into(),
            });
        }
        self.state.outputs.push(output.clone());
        output
    }

    /// A client with `data` (its role), and its end of the connection.
    fn connect(&mut self, data: impl ClientData + 'static) -> (Client, Peer) {
        let (client, stream) = test_client(&self.display, data);
        (client, Peer::new(stream))
    }

    /// The portal's connection.
    fn portal(&mut self) -> Peer {
        self.connect(ClientState::with_role(ClientRole::Portal)).1
    }

    /// An application's connection.
    fn app(&mut self) -> Peer {
        self.connect(ClientState::default()).1
    }

    /// A window of `app` with the application id `app_id`, which `parent_window` names, and the
    /// application's toplevel.
    fn app_window(&mut self, app: &mut Peer, app_id: &str, parent_window: &str) -> (XdgToplevel, Window) {
        let toplevel = app.toplevel(self, app_id);
        let surface = self.state.new_toplevels.pop().expect("the compositor saw the toplevel");
        let window = Window::new_wayland_window(surface);
        self.state.parents.insert(parent_window.into(), window.clone());
        (toplevel, window)
    }

    /// Handles what the clients sent and sends the answers.
    fn dispatch(&mut self) {
        self.display.dispatch_clients(&mut self.state).unwrap();
        self.display.flush_clients().unwrap();
    }

    /// Presses `keysym` (with Ctrl when `ctrl`) in the visible picker at `at` milliseconds and
    /// sends its answer, if that answered it.
    fn key(&mut self, keysym: Keysym, ctrl: bool, at: u64) {
        self.state.now = Duration::from_millis(at);
        let key = UiKey {
            keycode: Keycode::new(9),
            modified: keysym,
            raw_latin: Some(keysym),
            text: None,
            mods: ModifiersState {
                ctrl,
                ..ModifiersState::default()
            },
        };
        self.state.ui.key(&key, self.state.now, RepeatInfo::new(600, 0));
        self.state.apply_ui();
        self.display.flush_clients().unwrap();
    }

    /// Presses the keys `keysyms` one after the other at `at` milliseconds.
    fn keys(&mut self, keysyms: &[Keysym], at: u64) {
        for keysym in keysyms {
            self.key(*keysym, false, at);
        }
    }

    /// Lets the time pass to `at` milliseconds: the tick of the visible picker.
    fn tick(&mut self, at: u64) {
        self.state.now = Duration::from_millis(at);
        self.state.ui.tick(self.state.now);
        self.state.apply_ui();
        self.display.flush_clients().unwrap();
    }

    /// Presses the key `keycode`, which xkb reads as `keysym` with `mods` held, at `at`
    /// milliseconds, as Skarn's keyboard handling does (`Skarn::on_keyboard_key`): through the
    /// keyboard filter, then to what the filter gave it. What the filter intercepted, or `None`
    /// when the key went on: to the focused client, or while a dialog is up (a modifier) to the
    /// dialogs' keyboard grab, which hands it to them (`UiKeyboardGrab`).
    fn press(&mut self, keycode: u32, mods: ModifiersState, keysym: Keysym, at: u64) -> Option<KeyAction> {
        let keycode = Keycode::new(keycode);
        self.state.now = Duration::from_millis(at);
        // A key that goes down again lost its release.
        self.state.portal.grabs.release(keycode, self.state.now);
        let key = UiKey {
            keycode,
            modified: keysym,
            raw_latin: Some(keysym),
            text: None,
            mods,
        };
        let filter = KeyFilter {
            binds: &self.state.binds,
            switcher: &[],
            modal: self.state.ui.is_modal(),
            runtime: &crate::ipc::binds::ClientBinds::default(),
            grabs: &self.state.portal.grabs,
            locked: false,
            lock_focused: false,
            inhibited: false,
            shell: crate::input::ShellKeys::None,
        };
        let action = filter.press(key, &mut self.state.suppressed);
        match &action {
            None if self.state.ui.is_modal() => self.state.apply_key(Some(KeyAction::Ui(key))),
            _ => self.state.apply_key(action.clone()),
        }
        self.display.flush_clients().unwrap();
        action
    }

    /// Releases the key `keycode` at `at` milliseconds, as [`Harness::press`] presses it.
    fn release(&mut self, keycode: u32, at: u64) -> Option<KeyAction> {
        self.state.now = Duration::from_millis(at);
        let filter = KeyFilter {
            binds: &self.state.binds,
            switcher: &[],
            modal: self.state.ui.is_modal(),
            runtime: &crate::ipc::binds::ClientBinds::default(),
            grabs: &self.state.portal.grabs,
            locked: false,
            lock_focused: false,
            inhibited: false,
            shell: crate::input::ShellKeys::None,
        };
        let keycode = Keycode::new(keycode);
        let action = filter.release(keycode, &mut self.state.suppressed);
        match &action {
            None if self.state.ui.is_modal() => self.state.apply_key(Some(KeyAction::Release(keycode))),
            _ => self.state.apply_key(action.clone()),
        }
        self.display.flush_clients().unwrap();
        action
    }

    /// Presses and releases the key `keycode` at `at` milliseconds, as [`Harness::press`] and
    /// [`Harness::release`] do; what the filter made of the press.
    fn tap(&mut self, keycode: u32, mods: ModifiersState, keysym: Keysym, at: u64) -> Option<KeyAction> {
        let action = self.press(keycode, mods, keysym, at);
        self.release(keycode, at);
        action
    }

    /// Whether the last widget of the visible dialog is its Cancel button: the button after it
    /// (Allow, Save, Share) does not work. End moves the keyboard focus there.
    fn last_is_cancel(&mut self, at: u64) -> bool {
        self.key(Keysym::End, false, at);
        let focused = self.state.ui.widget_state().and_then(|state| state.focused);
        focused == Some(widget_id("button/cancel"))
    }

    /// Lets the time pass to `at` milliseconds and does what the session notifier does when
    /// another virtual terminal takes the keyboard.
    fn pause_session(&mut self, at: u64) {
        self.state.now = Duration::from_millis(at);
        self.state.portal.grabs.release_all(self.state.now);
        self.display.flush_clients().unwrap();
    }

    /// Lets the time pass to `at` milliseconds and does what the session notifier does when the
    /// session is back from another virtual terminal: the visible dialog is seen again.
    fn resume_session(&mut self, at: u64) {
        self.state.now = Duration::from_millis(at);
        self.state.ui.reshown(self.state.now);
        self.state.apply_ui();
        self.display.flush_clients().unwrap();
    }

    /// Reloads a config whose `[binds]` are `binds`, at `at` milliseconds, as
    /// `Skarn::apply_input_config` does.
    fn reload(&mut self, binds: Vec<Keybind>, at: u64) {
        self.state.now = Duration::from_millis(at);
        self.state.binds = binds;
        self.state.portal.grabs.revalidate(&self.state.binds, self.state.now);
        self.display.flush_clients().unwrap();
    }

    /// The pickers the modal manager has, the visible one first, by the order they were shown.
    fn modals(&self) -> Vec<usize> {
        let index = |owner: &ModalOwner| match owner {
            ModalOwner::Picker(id) => self.state.pickers.iter().position(|(picker, _)| picker == id),
            ModalOwner::Shortcuts(_)
            | ModalOwner::ColorPicker(_)
            | ModalOwner::Screenshot(_)
            | ModalOwner::Ipc { .. }
            | ModalOwner::Polkit(_)
            | ModalOwner::Remote(_)
            | ModalOwner::Switcher => None,
        };
        self.state.ui.modals().filter_map(|(owner, _)| index(owner)).collect()
    }

    /// The dialogs the modal manager has, the visible one first: `p` and the order they were shown
    /// in for pickers, `d` and that for shortcuts dialogs, `c` and that for colour pickers.
    fn dialogs(&self) -> Vec<String> {
        let label = |owner: &ModalOwner| match owner {
            ModalOwner::Picker(id) => {
                let index = self.state.pickers.iter().position(|(picker, _)| picker == id);
                format!("p{}", index.unwrap())
            }
            ModalOwner::Shortcuts(id) => {
                let index = self.state.shortcuts.iter().position(|(dialog, _)| dialog == id);
                format!("d{}", index.unwrap())
            }
            ModalOwner::ColorPicker(id) => {
                let index = self.state.color_pickers.iter().position(|(picker, _)| picker == id);
                format!("c{}", index.unwrap())
            }
            ModalOwner::Screenshot(id) => format!("s{id}"),
            ModalOwner::Ipc { job, .. } => format!("i{}", job.0),
            ModalOwner::Polkit(req) => format!("k{req}"),
            ModalOwner::Remote(_) => "r".to_owned(),
            ModalOwner::Switcher => "w".to_owned(),
        };
        self.state.ui.modals().map(|(owner, _)| label(owner)).collect()
    }

    /// The compositor's object of the picker shown `index`th.
    fn picker_id(&self, index: usize) -> ObjectId {
        self.state.pickers[index].0.clone()
    }

    /// Moves the pointer to `location` (global) at `at` milliseconds, and clicks there with the
    /// left button when `click`, as the dialogs' pointer grab hands them both (`UiPointerGrab`)
    /// and `Skarn::ui_pointer_spot` works out where it is; then sends the answer, if that
    /// answered the visible dialog.
    fn pointer(&mut self, location: (f64, f64), click: bool, at: u64) {
        self.state.now = Duration::from_millis(at);
        let location = Point::from(location);
        let areas: Vec<(Output, Rectangle<i32, Logical>)> = self
            .state
            .outputs
            .iter()
            .map(|output| {
                let area = Rectangle::new(output.current_location(), output_logical(output).unwrap().0);
                (output.clone(), area)
            })
            .collect();
        let host = self.state.ui.host();
        let host_area = areas
            .iter()
            .find(|(output, _)| Some(output) == host.as_ref())
            .map(|(_, area)| *area);
        self.state.ui.pointer_motion(location, host_area);
        let spot = areas
            .iter()
            .find_map(|(output, area)| PointerSpot::on(output, *area, location));
        self.state.ui.pointer_spot(spot);
        if click {
            for state in [ButtonState::Pressed, ButtonState::Released] {
                self.state.ui.pointer_button(BTN_LEFT, state, self.state.now);
            }
        }
        self.state.apply_ui();
        self.display.flush_clients().unwrap();
    }
}

/// The Linux input code of the left mouse button.
const BTN_LEFT: u32 = 0x110;

fn sandboxed(creator: &Client) -> ClientState {
    ClientState::with_role(ClientRole::Sandboxed(SecurityContext {
        sandbox_engine: Some("org.flatpak".into()),
        app_id: Some("org.example.App".into()),
        instance_id: None,
        creator_client_id: creator.id(),
    }))
}

/*
 * The client
 */

/// What a client received: the globals it was told about and every event of the portal
/// protocol, as `label.event(arguments)`.
#[derive(Default)]
struct Seen {
    globals: Vec<(u32, String, u32)>,
    syncs: usize,
    events: Vec<String>,
}

impl Seen {
    fn log(&mut self, label: &str, event: String) {
        self.events.push(format!("{label}.{event}"));
    }
}

/// An enum argument as its name, `unknown N` for a value the client does not know.
fn value<T: Debug>(value: WEnum<T>) -> String {
    match value {
        WEnum::Value(value) => format!("{value:?}"),
        WEnum::Unknown(raw) => format!("unknown {raw}"),
    }
}

impl wayland_client::Dispatch<WlRegistry, ()> for Seen {
    fn event(
        seen: &mut Self,
        _registry: &WlRegistry,
        event: wayland_client::protocol::wl_registry::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        if let wayland_client::protocol::wl_registry::Event::Global {
            name,
            interface,
            version,
        } = event
        {
            seen.globals.push((name, interface, version));
        }
    }
}

impl wayland_client::Dispatch<WlCallback, ()> for Seen {
    fn event(
        seen: &mut Self,
        _callback: &WlCallback,
        _event: wayland_client::protocol::wl_callback::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        seen.syncs += 1;
    }
}

impl wayland_client::Dispatch<SkarnPortalManagerV1, String> for Seen {
    fn event(
        seen: &mut Self,
        _manager: &SkarnPortalManagerV1,
        event: skarn_portal_manager_v1::Event,
        label: &String,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        use skarn_portal_manager_v1::Event;
        let event = match event {
            Event::Capabilities { flags } => {
                let bits = match flags {
                    WEnum::Value(flags) => flags.bits(),
                    WEnum::Unknown(bits) => bits,
                };
                format!("capabilities({bits:#x})")
            }
            Event::OutputIdentity {
                name,
                make,
                model,
                serial,
            } => format!("output_identity({name:?}, {make:?}, {model:?}, {serial:?})"),
            Event::ExportEnvironment { name, value } => format!("export_environment({name:?}, {value:?})"),
            Event::ExportEnvironmentDone => "export_environment_done".into(),
            Event::ToplevelInfo {
                identifier,
                width,
                height,
            } => format!("toplevel_info({identifier:?}, {width}, {height})"),
            event => panic!("unexpected manager event {event:?}"),
        };
        seen.log(label, event);
    }
}

impl wayland_client::Dispatch<SkarnScreencastPickerV1, String> for Seen {
    fn event(
        seen: &mut Self,
        _picker: &SkarnScreencastPickerV1,
        event: skarn_screencast_picker_v1::Event,
        label: &String,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        use skarn_screencast_picker_v1::Event;
        let event = match event {
            Event::SelectedOutput { name } => format!("selected_output({name:?})"),
            Event::SelectedToplevel {
                identifier,
                width,
                height,
            } => format!("selected_toplevel({identifier:?}, {width}, {height})"),
            Event::SelectedAllOutputs => "selected_all_outputs".into(),
            Event::Done {
                cursor_visible,
                remember,
            } => format!("done({cursor_visible}, {remember})"),
            Event::Cancelled { reason } => format!("cancelled({})", value(reason)),
            event => format!("{event:?}"),
        };
        seen.log(label, event);
    }
}

impl wayland_client::Dispatch<SkarnShortcutV1, String> for Seen {
    fn event(
        seen: &mut Self,
        _grab: &SkarnShortcutV1,
        event: skarn_shortcut_v1::Event,
        label: &String,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        use skarn_shortcut_v1::Event;
        let event = match event {
            Event::Registered {
                trigger,
                trigger_description,
            } => format!("registered({trigger:?}, {trigger_description:?})"),
            Event::Rejected { reason } => format!("rejected({})", value(reason)),
            Event::Activated {
                tv_sec_hi,
                tv_sec_lo,
                tv_nsec,
                activation_token,
            } => format!("activated({tv_sec_hi}, {tv_sec_lo}, {tv_nsec}, {activation_token:?})"),
            Event::Deactivated {
                tv_sec_hi,
                tv_sec_lo,
                tv_nsec,
            } => format!("deactivated({tv_sec_hi}, {tv_sec_lo}, {tv_nsec})"),
            event => format!("{event:?}"),
        };
        seen.log(label, event);
    }
}

impl wayland_client::Dispatch<SkarnShortcutsDialogV1, String> for Seen {
    fn event(
        seen: &mut Self,
        _dialog: &SkarnShortcutsDialogV1,
        event: skarn_shortcuts_dialog_v1::Event,
        label: &String,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        use skarn_shortcuts_dialog_v1::Event;
        let event = match event {
            Event::Assigned {
                shortcut_id,
                trigger,
                trigger_description,
            } => format!("assigned({shortcut_id:?}, {trigger:?}, {trigger_description:?})"),
            Event::Done => "done".into(),
            Event::Cancelled { reason } => format!("cancelled({})", value(reason)),
            event => format!("{event:?}"),
        };
        seen.log(label, event);
    }
}

impl wayland_client::Dispatch<SkarnColorPickerV1, String> for Seen {
    fn event(
        seen: &mut Self,
        _picker: &SkarnColorPickerV1,
        event: skarn_color_picker_v1::Event,
        label: &String,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        use skarn_color_picker_v1::Event;
        let event = match event {
            Event::Picked { output, x, y } => format!("picked({output:?}, {x}, {y})"),
            Event::Cancelled { reason } => format!("cancelled({})", value(reason)),
            event => format!("{event:?}"),
        };
        seen.log(label, event);
    }
}

impl wayland_client::Dispatch<SkarnPortalDialogV1, String> for Seen {
    fn event(
        seen: &mut Self,
        _dialog: &SkarnPortalDialogV1,
        event: skarn_portal_dialog_v1::Event,
        label: &String,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        use skarn_portal_dialog_v1::Event;
        let event = match event {
            Event::Parent { found, app_id } => format!("parent({found}, {app_id:?})"),
            Event::ParentClosed => "parent_closed".into(),
            event => format!("{event:?}"),
        };
        seen.log(label, event);
    }
}

impl wayland_client::Dispatch<SkarnNotifierV1, String> for Seen {
    fn event(
        seen: &mut Self,
        _notifier: &SkarnNotifierV1,
        event: skarn_notifier_v1::Event,
        label: &String,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        use skarn_notifier_v1::Event;
        let event = match event {
            Event::Notify {
                serial,
                app_name,
                app_icon,
                summary,
                body,
                image,
                file,
                actions,
                urgency,
                timeout,
            } => {
                let actions = match actions {
                    WEnum::Value(actions) => actions.bits(),
                    WEnum::Unknown(bits) => bits,
                };
                format!(
                    "notify({serial}, {app_name:?}, {app_icon:?}, {summary:?}, {body:?}, {image:?}, {file:?}, \
                     {actions:#x}, {}, {timeout})",
                    value(urgency)
                )
            }
            event => format!("{event:?}"),
        };
        seen.log(label, event);
    }
}

wayland_client::delegate_noop!(Seen: ExtImageCaptureSourceV1);
// Its presence is the capability: it has no events.
wayland_client::delegate_noop!(Seen: SkarnScreenshotManagerV1);
delegate_noop!(Seen: WlCompositor);
// Nothing is committed that would be configured, and the compositor never pings.
delegate_noop!(Seen: ignore WlSurface);
delegate_noop!(Seen: ignore XdgWmBase);
delegate_noop!(Seen: ignore XdgSurface);
delegate_noop!(Seen: ignore XdgToplevel);

/// One client connection.
struct Peer {
    conn: Connection,
    queue: EventQueue<Seen>,
    qh: QueueHandle<Seen>,
    registry: WlRegistry,
    seen: Seen,
    /// The connection's socket, for [`Peer::disconnect`].
    socket: UnixStream,
}

impl Peer {
    fn new(stream: UnixStream) -> Self {
        let socket = stream.try_clone().expect("a second handle on the socket");
        let conn = Connection::from_socket(stream).expect("client connection");
        let queue = conn.new_event_queue();
        let qh = queue.handle();
        let registry = conn.display().get_registry(&qh, ());
        Peer {
            conn,
            queue,
            qh,
            registry,
            seen: Seen::default(),
            socket,
        }
    }

    /// Ends the connection, as a client that exits does. Shut down, not only dropped: a child
    /// another test forks holds a copy of the socket until it executes its program, and until
    /// then a dropped end is still open to the display, which sees no disconnect.
    fn disconnect(self) {
        self.socket.shutdown(std::net::Shutdown::Both).unwrap();
    }

    /// Sends what is queued and returns once everything the compositor answered has been
    /// dispatched. When the compositor ended the connection instead, the protocol error it
    /// posted, or `None` when it just closed it.
    fn roundtrip(&mut self, harness: &mut Harness) -> Result<(), Option<ProtocolError>> {
        let syncs = self.seen.syncs;
        let _callback = self.conn.display().sync(&self.qh, ());
        for _ in 0..16 {
            let _ = self.conn.flush();
            harness.dispatch();
            match self.queue.blocking_dispatch(&mut self.seen) {
                Ok(_) => {}
                Err(DispatchError::Backend(_)) => return Err(self.conn.protocol_error()),
                Err(err) => panic!("client dispatch: {err}"),
            }
            if self.seen.syncs > syncs {
                return Ok(());
            }
        }
        panic!("the compositor never answered wl_display.sync");
    }

    /// A roundtrip that must not end the connection.
    fn sync(&mut self, harness: &mut Harness) {
        if let Err(err) = self.roundtrip(harness) {
            panic!("the connection ended: {err:?}");
        }
    }

    /// Reads what the compositor sent without sending anything (it sent it on its own).
    fn receive(&mut self) {
        let _ = self.conn.flush();
        if let Some(guard) = self.queue.prepare_read() {
            // Nothing to read is fine.
            let _ = guard.read();
        }
        self.queue.dispatch_pending(&mut self.seen).unwrap();
    }

    /// Whether the registry announced the manager.
    fn sees_manager(&mut self, harness: &mut Harness) -> bool {
        self.sync(harness);
        self.seen.globals.iter().any(|(_, interface, _)| interface == MANAGER)
    }

    /// Binds the manager (the global `name`) as `label`.
    fn bind_as(&mut self, name: u32, label: &str) -> SkarnPortalManagerV1 {
        self.registry
            .bind::<SkarnPortalManagerV1, String, Seen>(name, 1, &self.qh, label.into())
    }

    /// Binds the screenshot manager.
    fn bind_screenshots(&mut self, harness: &mut Harness) -> SkarnScreenshotManagerV1 {
        if self.seen.globals.is_empty() {
            self.sync(harness);
        }
        let name = self.global(SCREENSHOTS);
        self.registry.bind(name, 1, &self.qh, ())
    }

    /// Binds the notifier as `label`; a bind sends nothing.
    fn bind_notifier(&mut self, harness: &mut Harness, label: &str) -> SkarnNotifierV1 {
        if self.seen.globals.is_empty() {
            self.sync(harness);
        }
        let name = self.global(NOTIFIER);
        let notifier = self.registry.bind(name, 1, &self.qh, label.into());
        self.sync(harness);
        notifier
    }

    /// Binds the manager as `label` and takes what the bind sent.
    fn bind_manager(&mut self, harness: &mut Harness, label: &str) -> (SkarnPortalManagerV1, Vec<String>) {
        if self.seen.globals.is_empty() {
            self.sync(harness);
        }
        let (name, _, _) = *self
            .seen
            .globals
            .iter()
            .find(|(_, interface, _)| interface == MANAGER)
            .expect("the manager is listed");
        let manager = self.bind_as(name, label);
        self.sync(harness);
        (manager, self.take())
    }

    /// Every event received since the last call.
    fn take(&mut self) -> Vec<String> {
        std::mem::take(&mut self.seen.events)
    }

    /// The name of the global `interface`.
    fn global(&self, interface: &str) -> u32 {
        let (name, _, _) = self
            .seen
            .globals
            .iter()
            .find(|(_, listed, _)| listed == interface)
            .unwrap_or_else(|| panic!("{interface} is listed"));
        *name
    }

    /// Whether the registry announced `interface`.
    fn sees(&mut self, harness: &mut Harness, interface: &str) -> bool {
        self.sync(harness);
        self.seen.globals.iter().any(|(_, listed, _)| listed == interface)
    }

    /// A toplevel with the application id `app_id`, which the compositor has seen when this
    /// returns (nothing is committed: it never maps).
    fn toplevel(&mut self, harness: &mut Harness, app_id: &str) -> XdgToplevel {
        if self.seen.globals.is_empty() {
            self.sync(harness);
        }
        let compositor: WlCompositor = self.registry.bind(self.global("wl_compositor"), 1, &self.qh, ());
        let wm_base: XdgWmBase = self.registry.bind(self.global("xdg_wm_base"), 1, &self.qh, ());
        let surface = compositor.create_surface(&self.qh, ());
        let xdg_surface = wm_base.get_xdg_surface(&surface, &self.qh, ());
        let toplevel = xdg_surface.get_toplevel(&self.qh, ());
        toplevel.set_app_id(app_id.into());
        self.sync(harness);
        toplevel
    }
}

/// Asserts that `result` is the protocol error `code` of `interface`.
fn assert_error(result: Result<(), Option<ProtocolError>>, interface: &str, code: u32) {
    let err = result
        .expect_err("a protocol error")
        .expect("a protocol error, not just a closed connection");
    assert_eq!(
        (err.object_interface.as_str(), err.code),
        (interface, code),
        "{}",
        err.message
    );
}

/// The export batch of `pairs`, as a manager labelled `label` receives it.
fn batch(label: &str, pairs: &[(&str, &str)]) -> Vec<String> {
    pairs
        .iter()
        .map(|(name, value)| format!("{label}.export_environment({name:?}, {value:?})"))
        .chain([format!("{label}.export_environment_done")])
        .collect()
}

/*
 * Who sees the manager
 */

#[test]
fn only_the_portal_sees_the_manager_and_regular_clients_with_the_switch() {
    for allow_unprivileged in [false, true] {
        let mut harness = Harness::new(allow_unprivileged);
        let (regular, mut regular_peer) = harness.connect(ClientState::default());
        let mut portal = harness.portal();
        let mut sandboxed_peer = harness.connect(sandboxed(&regular)).1;
        let mut dialog = harness
            .connect(ClientState::with_role(ClientRole::PortalDialog { dialog: 1 }))
            .1;
        let mut xwayland = harness.connect(ForeignClientData).1;

        assert!(portal.sees_manager(&mut harness));
        assert_eq!(regular_peer.sees_manager(&mut harness), allow_unprivileged);
        assert!(!sandboxed_peer.sees_manager(&mut harness), "never sandboxed clients");
        assert!(!dialog.sees_manager(&mut harness), "never dialog clients");
        assert!(!xwayland.sees_manager(&mut harness), "never XWayland");

        // With the switch a regular client gets everything the portal gets (and Skarn logs an
        // error).
        if allow_unprivileged {
            let (_manager, bind) = regular_peer.bind_manager(&mut harness, "m");
            assert_eq!(bind.first().map(String::as_str), Some("m.capabilities(0x1f)"));
        }

        // A client that does not see the manager cannot bind it by its name either (global
        // names are the same for everyone).
        let (name, _, _) = *portal
            .seen
            .globals
            .iter()
            .find(|(_, interface, _)| interface == MANAGER)
            .unwrap();
        let _manager = dialog.bind_as(name, "m");
        // `wl_display.error.invalid_object`, which ends the client. libwayland-client (the
        // workspace build links it through winit) reports it as EINVAL, not as a protocol error.
        assert!(dialog.roundtrip(&mut harness).is_err(), "the bind is refused");
        let bound = harness.state.portal.supervisor.managers().len();
        assert_eq!(
            bound,
            usize::from(allow_unprivileged),
            "only the regular client's bind counts"
        );
    }
}

/*
 * A bind
 */

#[test]
fn a_bind_gets_capabilities_then_identities_then_the_environment() {
    let mut harness = Harness::new(false);
    harness.output("DP-1", Some(["DEL", "DELL U2723QE", "7XK2F83"]));
    harness.output("HDMI-A-1", None);
    // A change that happened before the portal bound: it comes with the whole map.
    harness.state.portal.supervisor.set_env("DISPLAY", ":1");

    let mut portal = harness.portal();
    let (_manager, bind) = portal.bind_manager(&mut harness, "m");
    let mut expected = vec![
        "m.capabilities(0x1f)".to_string(),
        r#"m.output_identity("DP-1", "DEL", "DELL U2723QE", "7XK2F83")"#.into(),
        r#"m.output_identity("HDMI-A-1", "", "", "")"#.into(),
    ];
    expected.extend(batch(
        "m",
        &[
            ("DISPLAY", ":1"),
            ("WAYLAND_DISPLAY", "wayland-1"),
            ("XDG_CURRENT_DESKTOP", "skarn"),
        ],
    ));
    assert_eq!(bind, expected);
    assert_eq!(harness.state.refreshes, 1, "the environment was rebuilt for the bind");
    use skarn_protocols::portal::v1::server::skarn_portal_manager_v1::Capability;
    assert_eq!(
        harness.state.portal.capabilities(),
        Capability::AllOutputsSource
            | Capability::Picker
            | Capability::Shortcuts
            | Capability::CursorSessions
            | Capability::DialogClients,
        "all-outputs sources capture, Skarn draws the picker, grabs global shortcuts and draws their dialog, \
         cursor sessions report the pointer and dialog clients' windows go over their parents"
    );
}

#[test]
fn outputs_that_appear_later_are_announced_to_every_manager() {
    let mut harness = Harness::new(false);
    harness.output("DP-1", None);
    let mut portal = harness.portal();
    let (first, _) = portal.bind_manager(&mut harness, "m1");
    let (_second, _) = portal.bind_manager(&mut harness, "m2");
    assert_eq!(harness.state.portal.supervisor.managers().len(), 2);

    // A hotplug: `on_output_added` calls `output_added` once the output is up.
    let output = harness.output("DP-2", Some(["GSM", "LG ULTRAGEAR", "112NTAB1C234"]));
    harness.state.portal.output_added(&output);
    harness.display.flush_clients().unwrap();
    portal.receive();
    let identity = r#"output_identity("DP-2", "GSM", "LG ULTRAGEAR", "112NTAB1C234")"#;
    assert_eq!(portal.take(), [format!("m1.{identity}"), format!("m2.{identity}")]);

    // A destroyed manager is forgotten.
    first.destroy();
    portal.sync(&mut harness);
    assert_eq!(harness.state.portal.supervisor.managers().len(), 1);
    let output = harness.output("HDMI-A-1", None);
    harness.state.portal.output_added(&output);
    harness.display.flush_clients().unwrap();
    portal.receive();
    assert_eq!(portal.take(), [r#"m2.output_identity("HDMI-A-1", "", "", "")"#]);
}

#[test]
fn environment_changes_reach_every_manager_as_batches() {
    let mut harness = Harness::new(false);
    let mut portal = harness.portal();
    let (first, _) = portal.bind_manager(&mut harness, "m1");

    // XWayland came up; the same value again is no change; XWayland is gone for good.
    let supervisor = &mut harness.state.portal.supervisor;
    supervisor.set_env("DISPLAY", ":0");
    supervisor.set_env("DISPLAY", ":0");
    supervisor.set_env("DISPLAY", "");
    harness.display.flush_clients().unwrap();
    portal.receive();
    let mut expected = batch("m1", &[("DISPLAY", ":0")]);
    expected.extend(batch("m1", &[("DISPLAY", "")]));
    assert_eq!(portal.take(), expected);

    // A second bind rebuilds the map: the first manager gets what that changed, the new one the
    // whole map.
    harness.state.env.push(("XCURSOR_SIZE", "32".into()));
    let (second, bind) = portal.bind_manager(&mut harness, "m2");
    let mut expected = vec!["m2.capabilities(0x1f)".to_string()];
    expected.extend(batch("m1", &[("XCURSOR_SIZE", "32")]));
    expected.extend(batch(
        "m2",
        &[
            ("DISPLAY", ""),
            ("WAYLAND_DISPLAY", "wayland-1"),
            ("XCURSOR_SIZE", "32"),
            ("XDG_CURRENT_DESKTOP", "skarn"),
        ],
    ));
    assert_eq!(bind, expected);

    // Without a manager, changes wait for the next bind.
    first.destroy();
    second.destroy();
    portal.sync(&mut harness);
    assert!(harness.state.portal.supervisor.managers().is_empty());
    harness.state.portal.supervisor.set_env("DISPLAY", ":1");
    harness.display.flush_clients().unwrap();
    portal.receive();
    assert!(portal.take().is_empty(), "nobody to send it to");
    let (_manager, bind) = portal.bind_manager(&mut harness, "m3");
    assert!(bind.contains(&r#"m3.export_environment("DISPLAY", ":1")"#.to_string()));
}

#[test]
fn a_reload_sends_what_it_changed_to_every_manager_once() {
    let mut harness = Harness::new(false);
    let mut portal = harness.portal();
    let (_first, _) = portal.bind_manager(&mut harness, "m1");
    let (_second, _) = portal.bind_manager(&mut harness, "m2");

    // A reload that configures a cursor: `Skarn::apply_config` hands the session environment,
    // now with the cursor, to the supervisor.
    let general = GeneralConfig {
        cursor_theme: Some("Adwaita".into()),
        cursor_size: Some(32),
        chromium_prefer_qt6: false,
        chromium_keyring: false,
        ..GeneralConfig::default()
    };
    harness.state.env.extend(crate::config::cursor_env(&general));
    for _ in 0..2 {
        let env = harness.state.env.clone();
        apply_env_config(&mut harness.state.portal.supervisor, &general, &env, None, &[]);
    }
    harness.display.flush_clients().unwrap();
    portal.receive();
    let changes = [("XCURSOR_SIZE", "32"), ("XCURSOR_THEME", "Adwaita")];
    let mut expected = batch("m1", &changes);
    expected.extend(batch("m2", &changes));
    assert_eq!(portal.take(), expected, "the same config again changes nothing");
}

#[test]
fn the_shared_environment_is_read_before_the_first_batch_and_put_back_at_exit() {
    let mut harness = Harness::new(false);
    // Unit tests' supervisor runs its tools on a stand-in session: a Plasma session's
    // environment in the service manager.
    let session = harness.state.portal.supervisor.session().clone();
    let plasma = |pairs: &[(&str, &str)]| -> std::collections::BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(name, value)| (name.to_string(), value.to_string()))
            .collect()
    };
    session.get().systemd = plasma(&[("WAYLAND_DISPLAY", "wayland-0"), ("XDG_CURRENT_DESKTOP", "KDE")]);

    let mut portal = harness.portal();
    let (_manager, bind) = portal.bind_manager(&mut harness, "m1");
    assert!(bind.contains(&r#"m1.export_environment("XDG_CURRENT_DESKTOP", "skarn")"#.to_string()));
    // Read before the batch went out, once.
    assert_eq!(session.take_log(), ["systemctl --user show-environment"]);
    let (_again, _) = portal.bind_manager(&mut harness, "m2");
    assert!(session.take_log().is_empty(), "nothing new to read");

    // The portal applied the batch; at exit it goes back to what Skarn found.
    session.get().systemd = plasma(&[("WAYLAND_DISPLAY", "wayland-1"), ("XDG_CURRENT_DESKTOP", "skarn")]);
    harness.state.portal.supervisor.restore_environment(false);
    assert_eq!(
        session.get().systemd,
        plasma(&[("WAYLAND_DISPLAY", "wayland-0"), ("XDG_CURRENT_DESKTOP", "KDE")])
    );
}

#[test]
fn ready_opens_the_startup_gate_and_a_second_one_is_an_error() {
    let mut harness = Harness::new(false);
    assert_eq!(harness.state.portal.gate.arm(vec!["waybar".into()]), None, "held back");
    let mut portal = harness.portal();
    let (manager, _) = portal.bind_manager(&mut harness, "m1");
    portal.sync(&mut harness);
    assert!(harness.state.started.is_empty(), "binding is not being ready");

    manager.ready();
    portal.sync(&mut harness);
    assert_eq!(harness.state.started, ["waybar"]);
    assert!(harness.state.portal.gate.is_open());

    // `ready` counts per manager: another bind may say it once more (the gate stays open).
    let (second, _) = portal.bind_manager(&mut harness, "m2");
    second.ready();
    portal.sync(&mut harness);
    assert_eq!(harness.state.started, ["waybar"], "once per compositor lifetime");

    manager.ready();
    assert_error(portal.roundtrip(&mut harness), MANAGER, 0);
}

/*
 * Screencast pickers
 */

#[test]
fn a_picker_is_configured_until_it_is_shown() {
    let mut harness = Harness::new(false);
    harness.output("DP-1", None);
    let mut portal = harness.portal();
    let (manager, _) = portal.bind_manager(&mut harness, "m");
    let picker = manager.create_screencast_picker(&portal.qh, "p".into());
    picker.set_app("org.mozilla.firefox".into(), "Firefox".into());
    picker.set_parent_window("x11:4600003".into());
    // An unknown bit next to known ones is ignored.
    picker.set_source_types(SourceType::Monitor | SourceType::Window | SourceType::from_bits_retain(0x10));
    picker.set_multiple(1);
    picker.set_cursor_visible(1);
    picker.set_persist(PersistMode::Persistent, 1);
    // Preselects beyond the sixteenth are ignored.
    for index in 0..=MAX_PRESELECTS {
        picker.preselect_output(format!("DP-{index}"));
    }
    picker.preselect_toplevel(WINDOW.0.into());
    portal.sync(&mut harness);
    assert!(harness.state.pickers.is_empty(), "nothing is shown before show");

    picker.show();
    portal.sync(&mut harness);
    assert!(portal.take().is_empty(), "the user has not chosen yet");
    let expected = PickerSpec {
        purpose: PickerPurpose::Screencast,
        app_id: "org.mozilla.firefox".into(),
        app_name: "Firefox".into(),
        parent_window: "x11:4600003".into(),
        types: ServerSourceType::Monitor | ServerSourceType::Window,
        multiple: true,
        cursor_visible: true,
        persist: ServerPersistMode::Persistent,
        remember: true,
        preselect: (0..MAX_PRESELECTS)
            .map(|index| SourceKey::Output(format!("DP-{index}")))
            .collect(),
    };
    assert_eq!(harness.state.pickers[0].1, expected);
    assert_eq!(harness.modals(), [0], "shown");

    // Without setters: the protocol's defaults, waiting behind the first picker.
    let second = manager.create_screencast_picker(&portal.qh, "q".into());
    second.show();
    portal.sync(&mut harness);
    assert_eq!(harness.state.pickers[1].1, PickerSpec::default());
    assert_eq!(harness.modals(), [0, 1]);

    // A picker's setters end with `show`. The error ends the portal's connection, and its
    // pickers go with their objects.
    picker.set_multiple(1);
    assert_error(portal.roundtrip(&mut harness), "skarn_screencast_picker_v1", 0);
    assert!(
        harness.state.portal.pickers.is_empty(),
        "the client's objects went with it"
    );
    assert_eq!(harness.state.gone.len(), 2, "both pickers closed");
    assert!(!harness.state.ui.is_modal());

    // Source types without a known one.
    for types in [SourceType::empty(), SourceType::from_bits_retain(0x18)] {
        let mut portal = harness.portal();
        let (manager, _) = portal.bind_manager(&mut harness, "m");
        let picker = manager.create_screencast_picker(&portal.qh, "p".into());
        picker.set_source_types(types);
        assert_error(portal.roundtrip(&mut harness), "skarn_screencast_picker_v1", 1);
    }
}

#[test]
fn a_picker_answers_the_sources_chosen_in_the_order_chosen() {
    let mut harness = Harness::new(false);
    harness.output("DP-1", None);
    harness.output("HDMI-A-1", None);
    let mut portal = harness.portal();
    let (manager, _) = portal.bind_manager(&mut harness, "m");
    let picker = manager.create_screencast_picker(&portal.qh, "p".into());
    picker.set_source_types(SourceType::all());
    picker.set_multiple(1);
    picker.set_cursor_visible(1);
    picker.set_persist(PersistMode::Transient, 1);
    picker.show();
    portal.sync(&mut harness);

    // The tiles: DP-1 (with the focus), HDMI-A-1, All monitors, the window. The window first,
    // then DP-1.
    let keys = [
        Keysym::Tab,
        Keysym::Tab,
        Keysym::Tab,
        Keysym::space,
        Keysym::Home,
        Keysym::space,
    ];
    harness.keys(&keys, 100);
    harness.key(Keysym::Return, true, 200);
    portal.sync(&mut harness);
    assert!(portal.take().is_empty(), "Share waits 500 ms after the picker appeared");

    harness.tick(500);
    harness.key(Keysym::Return, true, 500);
    portal.sync(&mut harness);
    assert_eq!(
        portal.take(),
        [
            format!("p.selected_toplevel({:?}, {}, {})", WINDOW.0, WINDOW.1, WINDOW.2),
            r#"p.selected_output("DP-1")"#.into(),
            "p.done(1, 1)".into(),
        ]
    );
    assert!(!harness.state.ui.is_modal(), "the picker closed");

    // Answered, the object is inert: destroying it closes nothing.
    picker.destroy();
    portal.sync(&mut harness);
    assert!(harness.state.gone.is_empty());
    assert!(harness.state.portal.pickers.is_empty());
}

#[test]
fn a_single_selection_takes_the_first_preselect_and_enter_shares_it() {
    let mut harness = Harness::new(false);
    harness.output("DP-1", None);
    harness.output("HDMI-A-1", None);
    let mut portal = harness.portal();
    let (manager, _) = portal.bind_manager(&mut harness, "m");
    let picker = manager.create_screencast_picker(&portal.qh, "p".into());
    picker.set_source_types(SourceType::Monitor | SourceType::Window);
    // Remember asked for, but nothing to remember.
    picker.set_persist(PersistMode::None, 1);
    // All monitors is not allowed; of the rest a single selection keeps the first.
    picker.preselect_all_outputs();
    picker.preselect_toplevel(WINDOW.0.into());
    picker.preselect_output("HDMI-A-1".into());
    picker.show();
    portal.sync(&mut harness);

    // The window's tile is selected and has the focus. Enter selects it again, and shares it
    // once the guard is over.
    harness.key(Keysym::Return, false, 100);
    portal.sync(&mut harness);
    assert!(portal.take().is_empty());
    harness.tick(750);
    harness.key(Keysym::Return, false, 750);
    portal.sync(&mut harness);
    assert_eq!(
        portal.take(),
        [
            format!("p.selected_toplevel({:?}, {}, {})", WINDOW.0, WINDOW.1, WINDOW.2),
            "p.done(0, 0)".into(),
        ]
    );
}

#[test]
fn all_monitors_is_answered_as_all_outputs() {
    let mut harness = Harness::new(false);
    harness.output("DP-1", None);
    harness.output("HDMI-A-1", None);
    let mut portal = harness.portal();
    let (manager, _) = portal.bind_manager(&mut harness, "m");
    let picker = manager.create_screencast_picker(&portal.qh, "p".into());
    picker.set_source_types(SourceType::Monitor | SourceType::AllOutputs);
    picker.set_multiple(1);
    // All monitors and a single monitor exclude each other: the first preselect wins.
    picker.preselect_output("DP-1".into());
    picker.preselect_all_outputs();
    picker.show();
    portal.sync(&mut harness);

    // All monitors (the third tile) instead of DP-1, then Share, the last widget.
    harness.keys(&[Keysym::Tab, Keysym::Tab, Keysym::space], 100);
    harness.tick(500);
    harness.keys(&[Keysym::End, Keysym::Return], 600);
    portal.sync(&mut harness);
    assert_eq!(portal.take(), ["p.selected_all_outputs", "p.done(0, 0)"]);
}

#[test]
fn a_picker_is_cancelled_for_every_reason() {
    let mut harness = Harness::new(false);
    harness.output("DP-1", None);
    let mut portal = harness.portal();
    let (manager, _) = portal.bind_manager(&mut harness, "m");
    let qh = portal.qh.clone();
    let show = |label: &str| {
        let picker = manager.create_screencast_picker(&qh, label.into());
        picker.show();
        picker
    };

    // Esc, and the Cancel button (the last widget while nothing is selected): dismissed.
    let _p1 = show("p1");
    portal.sync(&mut harness);
    harness.key(Keysym::Escape, false, 100);
    let _p2 = show("p2");
    portal.sync(&mut harness);
    harness.keys(&[Keysym::End, Keysym::Return], 200);
    portal.sync(&mut harness);
    assert_eq!(portal.take(), ["p1.cancelled(Dismissed)", "p2.cancelled(Dismissed)"]);

    // The window a picker was asked from closed, while it waited and while it was up (what
    // `Skarn::ui_window_closed` does).
    let _p3 = show("p3");
    let _p4 = show("p4");
    portal.sync(&mut harness);
    assert_eq!(harness.modals(), [2, 3]);
    let owner = ModalOwner::Picker(harness.picker_id(3));
    harness.state.ui.cancel(owner, Cancel::ParentClosed);
    harness.state.apply_ui();
    let owner = ModalOwner::Picker(harness.picker_id(2));
    harness.state.ui.cancel(owner, Cancel::ParentClosed);
    harness.state.apply_ui();
    portal.sync(&mut harness);
    assert_eq!(
        portal.take(),
        ["p4.cancelled(ParentClosed)", "p3.cancelled(ParentClosed)"]
    );
    assert!(!harness.state.ui.is_modal());

    // With eight pickers up or waiting, the ninth is unavailable at once.
    let pickers: Vec<_> = (0..MAX_MODALS).map(|index| show(&format!("q{index}"))).collect();
    let _ninth = show("q8");
    portal.sync(&mut harness);
    assert_eq!(portal.take(), ["q8.cancelled(Unavailable)"]);
    for _ in 0..MAX_MODALS {
        harness.key(Keysym::Escape, false, 300);
    }
    portal.sync(&mut harness);
    let dismissed: Vec<String> = (0..MAX_MODALS)
        .map(|index| format!("q{index}.cancelled(Dismissed)"))
        .collect();
    assert_eq!(portal.take(), dismissed);
    drop(pickers);

    // Nothing chosen is nothing to share (the picker never answers so, but the answer is not
    // sent without a source), and a picker is answered once: its dialog closing later sends
    // nothing more.
    let _p5 = show("p5");
    portal.sync(&mut harness);
    let last = harness.picker_id(harness.state.pickers.len() - 1);
    let nothing = PickerOutcome::Share {
        sources: Vec::new(),
        cursor_visible: true,
        remember: false,
    };
    protocol::answer_picker(&mut harness.state.portal, &last, nothing);
    harness.key(Keysym::Escape, false, 400);
    portal.sync(&mut harness);
    assert_eq!(portal.take(), ["p5.cancelled(Unavailable)"]);

    // Without an output there is nowhere to show a picker.
    let mut harness = Harness::new(false);
    let mut portal = harness.portal();
    let (manager, _) = portal.bind_manager(&mut harness, "m");
    let picker = manager.create_screencast_picker(&portal.qh, "p".into());
    picker.show();
    portal.sync(&mut harness);
    assert_eq!(portal.take(), ["p.cancelled(Unavailable)"]);
}

#[test]
fn a_destroyed_picker_closes_or_leaves_the_queue_unanswered() {
    let mut harness = Harness::new(false);
    harness.output("DP-1", None);
    let mut portal = harness.portal();
    let (manager, _) = portal.bind_manager(&mut harness, "m");
    let qh = portal.qh.clone();
    let show = |label: &str| {
        let picker = manager.create_screencast_picker(&qh, label.into());
        picker.show();
        picker
    };
    let p1 = show("p1");
    let p2 = show("p2");
    let p3 = show("p3");
    portal.sync(&mut harness);
    assert_eq!(harness.modals(), [0, 1, 2]);

    // Waiting: it leaves the queue. Visible: the next one shows. Neither is answered.
    p2.destroy();
    portal.sync(&mut harness);
    assert_eq!(harness.state.gone, [harness.picker_id(1)]);
    assert_eq!(harness.modals(), [0, 2]);
    p1.destroy();
    portal.sync(&mut harness);
    assert_eq!(harness.state.gone, [harness.picker_id(1), harness.picker_id(0)]);
    assert_eq!(harness.modals(), [2]);
    assert!(portal.take().is_empty());
    harness.key(Keysym::Escape, false, 100);
    portal.sync(&mut harness);
    assert_eq!(portal.take(), ["p3.cancelled(Dismissed)"]);

    // Destroyed before it was shown, or after it was answered: nothing to close.
    let p4 = manager.create_screencast_picker(&portal.qh, "p4".into());
    p4.set_multiple(1);
    p4.destroy();
    p3.destroy();
    portal.sync(&mut harness);
    assert_eq!(harness.state.gone.len(), 2);
    assert!(harness.state.portal.pickers.is_empty());
    assert!(!harness.state.ui.is_modal());
}

#[test]
fn a_picker_waits_from_when_it_is_seen() {
    let mut harness = Harness::new(false);
    harness.output("DP-1", None);
    let second = harness.output("HDMI-A-1", None);
    let mut portal = harness.portal();
    let (manager, _) = portal.bind_manager(&mut harness, "m");
    let qh = portal.qh.clone();
    let show = |label: &str| {
        let picker = manager.create_screencast_picker(&qh, label.into());
        picker.preselect_output("DP-1".into());
        picker.show();
        picker
    };

    // The user is on a text console when the picker comes up, and the tick goes on.
    harness.pause_session(0);
    let _p = show("p");
    portal.sync(&mut harness);
    harness.tick(250);
    harness.tick(60_000);
    // Back at the desktop, the Enter meant for the terminal selects DP-1 again but shares
    // nothing, and neither does Ctrl+Enter, until the picker has been seen for 500 ms.
    harness.resume_session(60_000);
    harness.key(Keysym::Return, false, 60_100);
    harness.key(Keysym::Return, true, 60_200);
    portal.sync(&mut harness);
    assert!(portal.take().is_empty(), "Share waits 500 ms after the picker was seen");
    harness.tick(60_500);
    harness.key(Keysym::Return, true, 60_500);
    portal.sync(&mut harness);
    assert_eq!(portal.take(), [r#"p.selected_output("DP-1")"#, "p.done(0, 0)"]);

    // The output of a picker went away: seen anew on another one, it waits again.
    let _q = show("q");
    portal.sync(&mut harness);
    harness.tick(70_000);
    harness.state.ui.move_to(&second, Duration::from_millis(70_000));
    harness.state.apply_ui();
    harness.key(Keysym::Return, true, 70_100);
    portal.sync(&mut harness);
    assert!(portal.take().is_empty());
    harness.tick(70_500);
    harness.key(Keysym::Return, true, 70_500);
    portal.sync(&mut harness);
    assert_eq!(portal.take(), [r#"q.selected_output("DP-1")"#, "q.done(0, 0)"]);
}

#[test]
fn an_application_has_one_picker_up_or_waiting_at_a_time() {
    let mut harness = Harness::new(false);
    harness.output("DP-1", None);
    let mut portal = harness.portal();
    let (manager, _) = portal.bind_manager(&mut harness, "m");
    let qh = portal.qh.clone();
    let show = |label: &str, app_id: &str| {
        let picker = manager.create_screencast_picker(&qh, label.into());
        picker.set_app(app_id.into(), String::new());
        picker.show();
        picker
    };

    // Firefox's picker is up and OBS's waits: another one of either is refused at once.
    let _p0 = show("p0", "org.mozilla.firefox");
    let _p1 = show("p1", "com.obsproject.Studio");
    let _p2 = show("p2", "org.mozilla.firefox");
    let _p3 = show("p3", "com.obsproject.Studio");
    portal.sync(&mut harness);
    assert_eq!(
        portal.take(),
        ["p2.cancelled(Unavailable)", "p3.cancelled(Unavailable)"]
    );
    assert_eq!(harness.modals(), [0, 1]);
    // Applications that do not say who they are are not told apart: their pickers wait.
    let _p4 = show("p4", "");
    let _p5 = show("p5", "");
    portal.sync(&mut harness);
    assert!(portal.take().is_empty());
    assert_eq!(harness.modals(), [0, 1, 4, 5]);
    // Dismissed, Firefox asks again: its new picker waits behind the others, and the user
    // answers OBS's first.
    harness.key(Keysym::Escape, false, 100);
    let _p6 = show("p6", "org.mozilla.firefox");
    portal.sync(&mut harness);
    assert_eq!(portal.take(), ["p0.cancelled(Dismissed)"]);
    assert_eq!(harness.modals(), [1, 4, 5, 6]);
    // Asked for a picker with none of its own up or waiting, OBS gets one again.
    harness.key(Keysym::Escape, false, 200);
    let _p7 = show("p7", "com.obsproject.Studio");
    portal.sync(&mut harness);
    assert_eq!(portal.take(), ["p1.cancelled(Dismissed)"]);
    assert_eq!(harness.modals(), [4, 5, 6, 7]);
}

/*
 * Global shortcuts
 */

/// Key codes (evdev codes + 8, as xkb has them) of the keys the tests press.
const KEY_ESC: u32 = 9;
const KEY_R: u32 = 27;
const KEY_T: u32 = 28;
const KEY_RETURN: u32 = 36;
const KEY_A: u32 = 38;
const KEY_F2: u32 = 68;

/// 2³² seconds after boot, in milliseconds: times from then on need `tv_sec_hi`.
const LATE: u64 = (1 << 32) * 1000;

fn held(logo: bool, ctrl: bool, alt: bool) -> ModifiersState {
    ModifiersState {
        logo,
        ctrl,
        alt,
        ..ModifiersState::default()
    }
}

fn ctrl_alt() -> ModifiersState {
    held(false, true, true)
}

/// Registers `trigger` for the application `app_id` as its shortcut `shortcut_id`, a grab
/// labelled `label`.
fn register(
    manager: &SkarnPortalManagerV1,
    peer: &Peer,
    app_id: &str,
    shortcut_id: &str,
    trigger: &str,
    label: &str,
) -> SkarnShortcutV1 {
    manager.register_shortcut(
        app_id.into(),
        shortcut_id.into(),
        trigger.into(),
        &peer.qh,
        label.into(),
    )
}

#[test]
fn a_registered_grab_takes_its_chord_from_clients() {
    let mut harness = Harness::new(false);
    let mut portal = harness.portal();
    let (manager, _) = portal.bind_manager(&mut harness, "m");
    // The XDG spelling comes back in Skarn's, and for people.
    let _record = register(&manager, &portal, "com.obsproject.Studio", "record", "CTRL+ALT+r", "r");
    let _mute = register(&manager, &portal, "", "mute", "XF86AudioMute", "u");
    portal.sync(&mut harness);
    assert_eq!(
        portal.take(),
        [
            r#"r.registered("Ctrl+Alt+r", "Ctrl+Alt+R")"#,
            r#"u.registered("XF86AudioMute", "XF86AudioMute")"#,
        ]
    );

    // The chord goes down and comes up at the monotonic time of its key, and no client sees
    // either. Another key pressed meanwhile is the client's, and so is another chord of the key.
    let down = harness.press(KEY_R, ctrl_alt(), Keysym::r, LATE + 3_500);
    assert!(matches!(down, Some(KeyAction::ShortcutDown(..))), "{down:?}");
    assert_eq!(harness.press(KEY_A, ctrl_alt(), Keysym::a, LATE + 3_600), None);
    assert_eq!(harness.release(KEY_A, LATE + 3_650), None);
    assert_eq!(
        harness.release(KEY_R, LATE + 3_750),
        Some(KeyAction::ShortcutUp(Keycode::new(KEY_R)))
    );
    let ctrl = held(false, true, false);
    assert_eq!(harness.press(KEY_R, ctrl, Keysym::r, LATE + 4_000), None);
    assert_eq!(harness.release(KEY_R, LATE + 4_100), None);
    portal.sync(&mut harness);
    assert_eq!(
        portal.take(),
        ["r.activated(1, 3, 500000000, None)", "r.deactivated(1, 3, 750000000)"]
    );

    // Pressed again later: the clock went on.
    harness.press(KEY_R, ctrl_alt(), Keysym::r, LATE + 10_000);
    harness.release(KEY_R, LATE + 10_020);
    portal.sync(&mut harness);
    assert_eq!(
        portal.take(),
        ["r.activated(1, 10, 0, None)", "r.deactivated(1, 10, 20000000)"]
    );
}

#[test]
fn triggers_skarn_or_another_grab_has_are_refused() {
    let mut harness = Harness::new(false);
    let spawn = Action::spawn(Command::Shell("kitty".into()));
    harness.state.binds = vec![
        parse_keybind("Super+Return", spawn.clone()).unwrap(),
        parse_keybind("Super+Shift+E", Action::EXIT).unwrap(),
    ];
    let mut portal = harness.portal();
    let (manager, _) = portal.bind_manager(&mut harness, "m");
    let refused = [
        ("Super+Return", "Reserved"),
        // Skarn's own, in the XDG spelling.
        ("LOGO+SHIFT+e", "Reserved"),
        ("Ctrl+Alt+F3", "Reserved"),
        ("Shift+a", "Unsafe"),
        ("CTRL+NUM+KP_1", "Invalid"),
        ("Ctrl+Alt+NoSuchKey", "Invalid"),
    ];
    let grabs: Vec<_> = refused
        .iter()
        .enumerate()
        .map(|(index, (trigger, _))| register(&manager, &portal, "org.example.App", "s", trigger, &format!("g{index}")))
        .collect();
    portal.sync(&mut harness);
    let expected: Vec<String> = refused
        .iter()
        .enumerate()
        .map(|(index, (_, reason))| format!("g{index}.rejected({reason})"))
        .collect();
    assert_eq!(portal.take(), expected);
    // Skarn's keys stay Skarn's.
    let terminal = harness.press(KEY_RETURN, held(true, false, false), Keysym::Return, 100);
    assert_eq!(terminal, Some(KeyAction::Bind(spawn)));

    // A chord is one grab's, of any application, whichever client registered it.
    let record = register(&manager, &portal, "com.obsproject.Studio", "record", "Ctrl+Alt+r", "r");
    portal.sync(&mut harness);
    let mut other = harness.portal();
    let (other_manager, _) = other.bind_manager(&mut harness, "o");
    let _taken = register(&other_manager, &other, "org.example.Other", "mute", "ALT+CTRL+R", "t");
    other.sync(&mut harness);
    assert_eq!(other.take(), ["t.rejected(Taken)"]);

    // Until its grab is destroyed; a rejected grab never had its chord.
    record.destroy();
    for grab in grabs {
        grab.destroy();
    }
    portal.sync(&mut harness);
    let _free = register(&other_manager, &other, "org.example.Other", "mute", "Ctrl+Alt+r", "f");
    other.sync(&mut harness);
    assert_eq!(other.take(), [r#"f.registered("Ctrl+Alt+r", "Ctrl+Alt+R")"#]);
    assert_eq!(portal.take(), [r#"r.registered("Ctrl+Alt+r", "Ctrl+Alt+R")"#]);
    assert_eq!(harness.state.portal.grabs.iter().count(), 1);
}

#[test]
fn a_reload_that_binds_a_grabs_chord_rejects_the_grab() {
    let mut harness = Harness::new(false);
    let mut portal = harness.portal();
    let (manager, _) = portal.bind_manager(&mut harness, "m");
    let talk = register(&manager, &portal, "org.mumble.Mumble", "talk", "Ctrl+Alt+t", "t");
    let _record = register(&manager, &portal, "com.obsproject.Studio", "record", "Ctrl+Alt+r", "r");
    portal.sync(&mut harness);
    portal.take();
    harness.press(KEY_T, ctrl_alt(), Keysym::t, 100);

    // The reloaded config binds the push-to-talk chord: the grab is let go of, so that the
    // application does not go on talking, then rejected. The other grab stays.
    let cycle = Action::CycleWindow {};
    let binds = vec![
        parse_keybind("Ctrl+Alt+T", cycle.clone()).unwrap(),
        parse_keybind("Super+Shift+E", Action::EXIT).unwrap(),
    ];
    harness.reload(binds, 200);
    portal.sync(&mut harness);
    assert_eq!(
        portal.take(),
        [
            "t.activated(0, 0, 100000000, None)",
            "t.deactivated(0, 0, 200000000)",
            "t.rejected(Reserved)",
        ]
    );

    // Its key's release still goes to no client, and the chord is Skarn's now.
    let up = harness.release(KEY_T, 300);
    assert_eq!(up, Some(KeyAction::ShortcutUp(Keycode::new(KEY_T))));
    assert_eq!(
        harness.press(KEY_T, ctrl_alt(), Keysym::t, 400),
        Some(KeyAction::Bind(cycle))
    );
    harness.release(KEY_T, 450);
    harness.press(KEY_R, ctrl_alt(), Keysym::r, 500);
    harness.release(KEY_R, 600);
    portal.sync(&mut harness);
    assert_eq!(
        portal.take(),
        ["r.activated(0, 0, 500000000, None)", "r.deactivated(0, 0, 600000000)"]
    );

    // The portal destroys the rejected grab; the chord cannot be registered again.
    talk.destroy();
    let _again = register(&manager, &portal, "org.mumble.Mumble", "talk", "Ctrl+Alt+t", "a");
    portal.sync(&mut harness);
    assert_eq!(portal.take(), ["a.rejected(Reserved)"]);
}

#[test]
fn a_vt_switch_or_a_dialog_lets_go_of_a_grab_held_down() {
    let mut harness = Harness::new(false);
    harness.output("DP-1", None);
    let mut portal = harness.portal();
    let (manager, _) = portal.bind_manager(&mut harness, "m");
    let _talk = register(&manager, &portal, "org.mumble.Mumble", "talk", "Ctrl+Alt+t", "t");
    portal.sync(&mut harness);
    portal.take();

    // Ctrl+Alt+F2 while the chord is down: Skarn switches, and its session is paused.
    harness.press(KEY_T, ctrl_alt(), Keysym::t, 100);
    let switch = harness.press(KEY_F2, ctrl_alt(), Keysym::XF86_Switch_VT_2, 200);
    assert_eq!(switch, Some(KeyAction::VtSwitch(2)));
    harness.pause_session(250);
    portal.sync(&mut harness);
    assert_eq!(
        portal.take(),
        ["t.activated(0, 0, 100000000, None)", "t.deactivated(0, 0, 250000000)"]
    );
    // Back on Skarn's terminal the keys come up: no client sees them, and the grab is not
    // deactivated twice.
    let (f2, t) = (Keycode::new(KEY_F2), Keycode::new(KEY_T));
    assert_eq!(harness.release(KEY_F2, 5_000), Some(KeyAction::Release(f2)));
    assert_eq!(harness.release(KEY_T, 5_000), Some(KeyAction::ShortcutUp(t)));
    portal.sync(&mut harness);
    assert!(portal.take().is_empty());

    // A dialog appears while the chord is down.
    harness.press(KEY_T, ctrl_alt(), Keysym::t, 6_000);
    let picker = manager.create_screencast_picker(&portal.qh, "p".into());
    picker.show();
    harness.state.now = Duration::from_millis(6_100);
    portal.sync(&mut harness);
    assert!(harness.state.ui.is_modal());
    assert_eq!(
        portal.take(),
        ["t.activated(0, 6, 0, None)", "t.deactivated(0, 6, 100000000)"]
    );
    // Its key comes up, and pressed again the chord is the dialog's, as every key is.
    assert_eq!(harness.release(KEY_T, 6_200), Some(KeyAction::ShortcutUp(t)));
    let key = harness.press(KEY_T, ctrl_alt(), Keysym::t, 6_300);
    assert!(matches!(key, Some(KeyAction::Ui(_))), "{key:?}");
    assert_eq!(harness.release(KEY_T, 6_400), Some(KeyAction::Release(t)));

    // Esc closes the dialog, and the chord is the application's again.
    harness.press(KEY_ESC, ModifiersState::default(), Keysym::Escape, 6_500);
    harness.release(KEY_ESC, 6_550);
    assert!(!harness.state.ui.is_modal());
    harness.press(KEY_T, ctrl_alt(), Keysym::t, 7_000);
    portal.sync(&mut harness);
    assert_eq!(portal.take(), ["p.cancelled(Dismissed)", "t.activated(0, 7, 0, None)"]);
}

#[test]
fn a_destroyed_grab_lets_go_at_once_but_its_release_goes_to_no_client() {
    let mut harness = Harness::new(false);
    let mut portal = harness.portal();
    let (manager, _) = portal.bind_manager(&mut harness, "m");
    let record = register(&manager, &portal, "com.obsproject.Studio", "record", "Ctrl+Alt+r", "r");
    portal.sync(&mut harness);
    portal.take();

    harness.press(KEY_R, ctrl_alt(), Keysym::r, 100);
    portal.sync(&mut harness);
    assert_eq!(portal.take(), ["r.activated(0, 0, 100000000, None)"]);

    // Destroyed while its chord is down: it is gone at once, and gets no deactivated (the portal
    // knows), but its key's release still goes to no client.
    record.destroy();
    portal.sync(&mut harness);
    assert_eq!(harness.state.portal.grabs.iter().count(), 0);
    let up = harness.release(KEY_R, 200);
    assert_eq!(up, Some(KeyAction::ShortcutUp(Keycode::new(KEY_R))));
    // The chord is nobody's now.
    assert_eq!(harness.press(KEY_R, ctrl_alt(), Keysym::r, 300), None);
    assert_eq!(harness.release(KEY_R, 400), None);
    portal.sync(&mut harness);
    assert!(portal.take().is_empty());
}

#[test]
fn a_client_holds_at_most_1024_grabs() {
    let mut harness = Harness::new(false);
    let mut portal = harness.portal();
    let (manager, _) = portal.bind_manager(&mut harness, "m");
    // As many chords as a client may grab, and more: Ctrl+Alt and a CJK character each.
    let trigger = |index: usize| format!("Ctrl+Alt+U{:X}", 0x4E00 + index);
    let registered = |label: &str, index: usize| {
        let trigger = trigger(index);
        format!("{label}.registered({trigger:?}, {trigger:?})")
    };
    let mut grabs = Vec::new();
    for index in 0..MAX_GRABS {
        let trigger = trigger(index);
        grabs.push(register(&manager, &portal, "org.example.App", "s", &trigger, "g"));
        // Not too much in the socket at once.
        if index % 64 == 63 {
            portal.sync(&mut harness);
        }
    }
    portal.sync(&mut harness);
    let expected: Vec<String> = (0..MAX_GRABS).map(|index| registered("g", index)).collect();
    assert_eq!(portal.take(), expected);

    // The next one is one too many, however free its chord.
    let _over = register(&manager, &portal, "org.example.App", "s", &trigger(MAX_GRABS), "over");
    portal.sync(&mut harness);
    assert_eq!(portal.take(), ["over.rejected(Unavailable)"]);
    // Another client's are counted apart.
    let mut other = harness.portal();
    let (other_manager, _) = other.bind_manager(&mut harness, "o");
    let _other = register(&other_manager, &other, "org.example.App", "s", &trigger(MAX_GRABS), "o");
    other.sync(&mut harness);
    assert_eq!(other.take(), [registered("o", MAX_GRABS)]);

    // A destroyed grab makes room.
    grabs.pop().unwrap().destroy();
    let free = trigger(MAX_GRABS + 1);
    let _room = register(&manager, &portal, "org.example.App", "s", &free, "room");
    portal.sync(&mut harness);
    assert_eq!(portal.take(), [registered("room", MAX_GRABS + 1)]);
}

/*
 * Shortcuts dialogs
 */

const KEY_BACKSPACE: u32 = 22;
const KEY_P: u32 = 33;
const KEY_X: u32 = 53;
const KEY_M: u32 = 58;

fn nothing_held() -> ModifiersState {
    ModifiersState::default()
}

/// Creates a shortcuts dialog labelled `label` for the application `app_id` in `mode`, asked
/// from an X11 window.
fn shortcuts_dialog(
    manager: &SkarnPortalManagerV1,
    peer: &Peer,
    app_id: &str,
    mode: Mode,
    label: &str,
) -> SkarnShortcutsDialogV1 {
    manager.create_shortcuts_dialog(
        app_id.into(),
        String::new(),
        "x11:4600003".into(),
        mode,
        &peer.qh,
        label.into(),
    )
}

#[test]
fn a_shortcuts_dialog_is_described_by_its_rows_until_it_is_shown() {
    let mut harness = Harness::new(false);
    harness.output("DP-1", None);
    let mut portal = harness.portal();
    let (manager, _) = portal.bind_manager(&mut harness, "m");
    let dialog = shortcuts_dialog(&manager, &portal, "com.obsproject.Studio", Mode::Configure, "d");
    // An unknown flag next to `new` is ignored; an empty trigger is none, as a null one is.
    dialog.add_shortcut(
        "toggle-recording".into(),
        "Toggle recording".into(),
        Some("CTRL+ALT+r".into()),
        None,
        RowFlags::New | RowFlags::from_bits_retain(0x4),
    );
    dialog.add_shortcut(
        "push-to-talk".into(),
        "Push to talk".into(),
        Some(String::new()),
        Some("Super+t".into()),
        RowFlags::empty(),
    );
    portal.sync(&mut harness);
    assert!(harness.state.shortcuts.is_empty(), "nothing is shown before show");

    dialog.show();
    portal.sync(&mut harness);
    assert!(portal.take().is_empty(), "the user has not answered yet");
    let expected = ShortcutsSpec {
        app_id: "com.obsproject.Studio".into(),
        app_name: String::new(),
        parent_window: "x11:4600003".into(),
        mode: ServerMode::Configure,
        rows: vec![
            RowSpec {
                id: "toggle-recording".into(),
                description: "Toggle recording".into(),
                preferred: Some("CTRL+ALT+r".into()),
                current: None,
                new: true,
            },
            RowSpec {
                id: "push-to-talk".into(),
                description: "Push to talk".into(),
                preferred: None,
                current: Some("Super+t".into()),
                new: false,
            },
        ],
    };
    assert_eq!(harness.state.shortcuts[0].1, expected);
    assert_eq!(harness.dialogs(), ["d0"], "shown");

    // Rows end with `show`. The error ends the portal's connection, and the dialog closes with
    // its object.
    dialog.add_shortcut("other".into(), "Other".into(), None, None, RowFlags::empty());
    assert_error(portal.roundtrip(&mut harness), "skarn_shortcuts_dialog_v1", 0);
    assert!(harness.state.portal.shortcuts_dialogs.is_empty());
    assert_eq!(harness.state.gone, [harness.state.shortcuts[0].0.clone()]);
    assert!(!harness.state.ui.is_modal());

    // A full dialog is fine; one row more is not.
    let mut portal = harness.portal();
    let (manager, _) = portal.bind_manager(&mut harness, "m");
    let dialog = shortcuts_dialog(&manager, &portal, "org.example.App", Mode::Bind, "d");
    for row in 0..MAX_ROWS {
        dialog.add_shortcut(format!("row-{row}"), "A row".into(), None, None, RowFlags::empty());
    }
    portal.sync(&mut harness);
    dialog.add_shortcut("one-too-many".into(), "A row".into(), None, None, RowFlags::empty());
    assert_error(portal.roundtrip(&mut harness), "skarn_shortcuts_dialog_v1", 2);

    // Two rows with one id; a description that is too long.
    for long in [false, true] {
        let mut portal = harness.portal();
        let (manager, _) = portal.bind_manager(&mut harness, "m");
        let dialog = shortcuts_dialog(&manager, &portal, "org.example.App", Mode::Bind, "d");
        dialog.add_shortcut("same".into(), "First".into(), None, None, RowFlags::empty());
        if long {
            let description = "x".repeat(MAX_STRING + 1);
            dialog.add_shortcut("other".into(), description, None, None, RowFlags::empty());
            assert_error(portal.roundtrip(&mut harness), "skarn_shortcuts_dialog_v1", 3);
        } else {
            dialog.add_shortcut("same".into(), "Second".into(), None, None, RowFlags::empty());
            assert_error(portal.roundtrip(&mut harness), "skarn_shortcuts_dialog_v1", 1);
        }
    }
}

#[test]
fn a_shortcuts_dialog_answers_the_triggers_the_user_allowed() {
    let mut harness = Harness::new(false);
    harness.output("DP-1", None);
    let mut portal = harness.portal();
    let (manager, _) = portal.bind_manager(&mut harness, "m");
    // Another application's shortcut, which OBS's suggestion cannot have, and OBS's own, which
    // its dialog replaces.
    let _talk = register(&manager, &portal, "org.mumble.Mumble", "talk", "Ctrl+Alt+t", "t");
    let _stream = register(&manager, &portal, "com.obsproject.Studio", "stream", "Ctrl+Alt+s", "s");
    portal.sync(&mut harness);
    portal.take();

    let dialog = shortcuts_dialog(&manager, &portal, "com.obsproject.Studio", Mode::Bind, "d");
    dialog.add_shortcut(
        "toggle-recording".into(),
        "Toggle recording".into(),
        Some("CTRL+ALT+r".into()),
        None,
        RowFlags::New,
    );
    dialog.add_shortcut(
        "push-to-talk".into(),
        "Push to talk".into(),
        Some("Ctrl+Alt+t".into()),
        None,
        RowFlags::New,
    );
    dialog.add_shortcut(
        "toggle-stream".into(),
        "Toggle stream".into(),
        None,
        Some("Ctrl+Alt+s".into()),
        RowFlags::empty(),
    );
    dialog.show();
    portal.sync(&mut harness);
    assert!(harness.state.ui.is_modal());

    // Push to talk, whose suggestion Mumble has, gets Ctrl+Alt+P: Tab to its chip, Enter, the
    // chord.
    harness.keys(&[Keysym::Tab, Keysym::Return], 100);
    harness.tap(KEY_P, ctrl_alt(), Keysym::p, 150);
    // Toggle stream is left unassigned: Tab, Backspace.
    harness.key(Keysym::Tab, false, 200);
    harness.tap(KEY_BACKSPACE, nothing_held(), Keysym::BackSpace, 200);
    // Toggle recording waits, gets a key that could type (and the hint), then Esc: it keeps its
    // suggestion, and the dialog stays.
    harness.keys(&[Keysym::Home, Keysym::space], 300);
    let typed = harness.tap(KEY_A, nothing_held(), Keysym::a, 310);
    assert!(matches!(typed, Some(KeyAction::Ui(_))), "{typed:?}");
    harness.tap(KEY_ESC, nothing_held(), Keysym::Escape, 320);
    assert!(harness.state.ui.is_modal(), "Esc ended the wait, not the dialog");
    portal.sync(&mut harness);
    assert!(portal.take().is_empty(), "the user has not answered yet");

    // Allow, the last widget, once the guard is over.
    harness.tick(500);
    assert!(!harness.last_is_cancel(500));
    harness.key(Keysym::Return, false, 500);
    portal.sync(&mut harness);
    assert_eq!(
        portal.take(),
        [
            r#"d.assigned("toggle-recording", "Ctrl+Alt+r", "Ctrl+Alt+R")"#,
            r#"d.assigned("push-to-talk", "Ctrl+Alt+p", "Ctrl+Alt+P")"#,
            r#"d.assigned("toggle-stream", "", "")"#,
            "d.done",
        ]
    );
    assert!(!harness.state.ui.is_modal(), "the dialog closed");
    // The dialog registered nothing: the grabs are the ones there were.
    assert_eq!(harness.state.portal.grabs.iter().count(), 2);

    // Answered, the object is inert: destroying it closes nothing.
    dialog.destroy();
    portal.sync(&mut harness);
    assert!(harness.state.gone.is_empty());
    assert!(harness.state.portal.shortcuts_dialogs.is_empty());
}

#[test]
fn a_trigger_someone_else_has_blocks_save_until_it_is_changed() {
    let mut harness = Harness::new(false);
    harness.output("DP-1", None);
    let spawn = Action::spawn(Command::Shell("kitty".into()));
    harness.state.binds = vec![
        parse_keybind("Super+Return", spawn).unwrap(),
        parse_keybind("Super+Shift+E", Action::EXIT).unwrap(),
    ];
    let mut portal = harness.portal();
    let (manager, _) = portal.bind_manager(&mut harness, "m");
    let _mute = register(&manager, &portal, "org.mozilla.firefox", "mute", "Ctrl+Alt+m", "f");
    portal.sync(&mut harness);
    portal.take();

    // The trigger the user gave "record" before is Skarn's terminal binding now: the row shows
    // it, and Save does not work (Cancel is the last widget).
    let dialog = shortcuts_dialog(&manager, &portal, "com.obsproject.Studio", Mode::Configure, "d");
    dialog.add_shortcut(
        "record".into(),
        "Record".into(),
        None,
        Some("Super+Return".into()),
        RowFlags::empty(),
    );
    dialog.add_shortcut("talk".into(), "Talk".into(), None, None, RowFlags::empty());
    dialog.show();
    portal.sync(&mut harness);
    harness.tick(500);
    assert!(harness.last_is_cancel(500));

    // Skarn's binding pressed while the row waits is the row's, not Skarn's; it still clashes.
    let super_only = held(true, false, false);
    harness.keys(&[Keysym::Home, Keysym::Return], 600);
    let terminal = harness.tap(KEY_RETURN, super_only, Keysym::Return, 610);
    assert!(matches!(terminal, Some(KeyAction::Ui(_))), "{terminal:?}");
    assert!(harness.last_is_cancel(620));
    // So does another application's shortcut.
    harness.keys(&[Keysym::Home, Keysym::Return], 700);
    harness.tap(KEY_M, ctrl_alt(), Keysym::m, 710);
    assert!(harness.last_is_cancel(720));
    // A free chord: Save works. The other row takes it too: both clash.
    harness.keys(&[Keysym::Home, Keysym::Return], 800);
    harness.tap(KEY_X, super_only, Keysym::x, 810);
    assert!(!harness.last_is_cancel(820));
    harness.keys(&[Keysym::Home, Keysym::Tab, Keysym::Return], 900);
    harness.tap(KEY_X, super_only, Keysym::x, 910);
    assert!(harness.last_is_cancel(920));
    // The other row gets another chord: Save works, and saves.
    harness.keys(&[Keysym::Home, Keysym::Tab, Keysym::Return], 1000);
    harness.tap(KEY_T, ctrl_alt(), Keysym::t, 1010);
    assert!(!harness.last_is_cancel(1020));
    harness.key(Keysym::Return, false, 1030);
    portal.sync(&mut harness);
    // Firefox's shortcut was never activated while the dialog had the keyboard.
    assert_eq!(
        portal.take(),
        [
            r#"d.assigned("record", "Super+x", "Super+X")"#,
            r#"d.assigned("talk", "Ctrl+Alt+t", "Ctrl+Alt+T")"#,
            "d.done",
        ]
    );
    // It is Firefox's again once the dialog closed.
    let mute = harness.tap(KEY_M, ctrl_alt(), Keysym::m, 2000);
    assert!(matches!(mute, Some(KeyAction::ShortcutDown(..))), "{mute:?}");
}

#[test]
fn a_shortcuts_dialog_is_cancelled_or_closed_for_every_reason() {
    let mut harness = Harness::new(false);
    harness.output("DP-1", None);
    let mut portal = harness.portal();
    let (manager, _) = portal.bind_manager(&mut harness, "m");
    let qh = portal.qh.clone();
    // Each for an application of its own: an application has one up or waiting at a time.
    let show = |label: &str, mode| {
        let dialog = manager.create_shortcuts_dialog(
            format!("org.example.{label}"),
            String::new(),
            String::new(),
            mode,
            &qh,
            label.into(),
        );
        dialog.add_shortcut(
            "s".into(),
            "Something".into(),
            Some("Ctrl+Alt+s".into()),
            None,
            RowFlags::New,
        );
        dialog.show();
        dialog
    };

    // Esc in either mode, and the Cancel button (the last widget within the guard): dismissed.
    let _d0 = show("d0", Mode::Bind);
    portal.sync(&mut harness);
    harness.key(Keysym::Escape, false, 100);
    let _d1 = show("d1", Mode::Configure);
    portal.sync(&mut harness);
    harness.key(Keysym::Escape, false, 200);
    let _d2 = show("d2", Mode::Bind);
    portal.sync(&mut harness);
    harness.keys(&[Keysym::End, Keysym::Return], 300);
    portal.sync(&mut harness);
    assert_eq!(
        portal.take(),
        [
            "d0.cancelled(Dismissed)",
            "d1.cancelled(Dismissed)",
            "d2.cancelled(Dismissed)"
        ]
    );

    // Behind a picker, dialogs wait. Destroyed while it waits, or while it is up, a dialog closes
    // unanswered.
    let picker = manager.create_screencast_picker(&portal.qh, "p".into());
    picker.show();
    let d3 = show("d3", Mode::Bind);
    let d4 = show("d4", Mode::Configure);
    portal.sync(&mut harness);
    assert_eq!(harness.dialogs(), ["p0", "d3", "d4"]);
    d3.destroy();
    portal.sync(&mut harness);
    assert_eq!(harness.dialogs(), ["p0", "d4"]);
    harness.key(Keysym::Escape, false, 400);
    assert_eq!(harness.dialogs(), ["d4"]);
    d4.destroy();
    portal.sync(&mut harness);
    assert!(!harness.state.ui.is_modal());
    assert_eq!(portal.take(), ["p.cancelled(Dismissed)"]);
    let gone: Vec<ObjectId> = [3, 4]
        .into_iter()
        .map(|index| harness.state.shortcuts[index].0.clone())
        .collect();
    assert_eq!(harness.state.gone, gone);

    // With eight dialogs up or waiting, the ninth is unavailable at once.
    let dialogs: Vec<_> = (0..MAX_MODALS)
        .map(|index| show(&format!("q{index}"), Mode::Bind))
        .collect();
    let _ninth = show("q8", Mode::Bind);
    portal.sync(&mut harness);
    assert_eq!(portal.take(), ["q8.cancelled(Unavailable)"]);
    for _ in 0..MAX_MODALS {
        harness.key(Keysym::Escape, false, 500);
    }
    portal.sync(&mut harness);
    let dismissed: Vec<String> = (0..MAX_MODALS)
        .map(|index| format!("q{index}.cancelled(Dismissed)"))
        .collect();
    assert_eq!(portal.take(), dismissed);
    drop(dialogs);

    // A dialog is answered once: its closing later sends nothing more.
    let _d5 = show("d5", Mode::Bind);
    portal.sync(&mut harness);
    let last = harness.state.shortcuts.last().unwrap().0.clone();
    let unavailable = ShortcutsOutcome::Cancel(ServerCancelReason::Unavailable);
    protocol::answer_shortcuts(&mut harness.state.portal, &last, unavailable);
    harness.key(Keysym::Escape, false, 600);
    portal.sync(&mut harness);
    assert_eq!(portal.take(), ["d5.cancelled(Unavailable)"]);

    // Without an output there is nowhere to show a dialog.
    let mut harness = Harness::new(false);
    let mut portal = harness.portal();
    let (manager, _) = portal.bind_manager(&mut harness, "m");
    let dialog = shortcuts_dialog(&manager, &portal, "org.example.App", Mode::Bind, "d");
    dialog.show();
    portal.sync(&mut harness);
    assert_eq!(portal.take(), ["d.cancelled(Unavailable)"]);
}

#[test]
fn an_application_has_one_shortcuts_dialog_up_or_waiting_at_a_time() {
    let mut harness = Harness::new(false);
    harness.output("DP-1", None);
    let mut portal = harness.portal();
    let (manager, _) = portal.bind_manager(&mut harness, "m");
    let qh = portal.qh.clone();
    let show = |label: &str, app_id: &str, mode| {
        let dialog =
            manager.create_shortcuts_dialog(app_id.into(), String::new(), String::new(), mode, &qh, label.into());
        dialog.add_shortcut(
            "s".into(),
            "Something".into(),
            Some("Ctrl+Alt+s".into()),
            None,
            RowFlags::New,
        );
        dialog.show();
        dialog
    };

    // OBS's dialog is up and Firefox's waits: another one of either is refused at once, in
    // either mode.
    let _d0 = show("d0", "com.obsproject.Studio", Mode::Bind);
    let _d1 = show("d1", "org.mozilla.firefox", Mode::Bind);
    let _d2 = show("d2", "com.obsproject.Studio", Mode::Configure);
    let _d3 = show("d3", "org.mozilla.firefox", Mode::Bind);
    portal.sync(&mut harness);
    assert_eq!(
        portal.take(),
        ["d2.cancelled(Unavailable)", "d3.cancelled(Unavailable)"]
    );
    assert_eq!(harness.dialogs(), ["d0", "d1"]);
    // A picker of OBS is another kind of dialog: it waits.
    let picker = manager.create_screencast_picker(&portal.qh, "p".into());
    picker.set_app("com.obsproject.Studio".into(), String::new());
    picker.show();
    // Applications that do not say who they are are not told apart: their dialogs wait.
    let _d4 = show("d4", "", Mode::Bind);
    let _d5 = show("d5", "", Mode::Bind);
    portal.sync(&mut harness);
    assert!(portal.take().is_empty());
    assert_eq!(harness.dialogs(), ["d0", "d1", "p0", "d4", "d5"]);
    // Dismissed, OBS asks again: its new dialog waits behind the others.
    harness.key(Keysym::Escape, false, 100);
    let _d6 = show("d6", "com.obsproject.Studio", Mode::Bind);
    portal.sync(&mut harness);
    assert_eq!(portal.take(), ["d0.cancelled(Dismissed)"]);
    assert_eq!(harness.dialogs(), ["d1", "p0", "d4", "d5", "d6"]);
}

/*
 * All-outputs sources and window sizes
 */

#[test]
fn the_all_outputs_source_is_a_capture_source_of_all_outputs() {
    let mut harness = Harness::new(false);
    let (client, mut portal) = harness.connect(ClientState::with_role(ClientRole::Portal));
    let (manager, _) = portal.bind_manager(&mut harness, "m");
    let source = manager.create_all_outputs_source(&portal.qh, ());
    portal.sync(&mut harness);
    let resource = client
        .object_from_protocol_id::<ServerSource>(&harness.display.handle(), source.id().protocol_id())
        .expect("the source exists");
    // What the capture protocol reads back; capturing it is the capture subsystem's business.
    assert_eq!(CaptureSource::from_resource(&resource), Some(CaptureSource::AllOutputs));
}

#[test]
fn query_toplevel_answers_the_window_size_or_zero() {
    let mut harness = Harness::new(false);
    let mut portal = harness.portal();
    let (manager, _) = portal.bind_manager(&mut harness, "m");
    manager.query_toplevel(WINDOW.0.into());
    manager.query_toplevel("gone".into());
    portal.sync(&mut harness);
    assert_eq!(
        portal.take(),
        [
            format!("m.toplevel_info({:?}, 1280, 800)", WINDOW.0),
            r#"m.toplevel_info("gone", 0, 0)"#.to_string(),
        ]
    );
}

/*
 * Dialog clients
 */

/// Creates a dialog client through the portal's `manager` for `parent_window`, labelled `label`,
/// and returns its object and the dialog process's end of the socket once `parent` arrived.
fn dialog_client(
    harness: &mut Harness,
    portal: &mut Peer,
    manager: &SkarnPortalManagerV1,
    parent_window: &str,
    flags: DialogFlags,
    label: &str,
) -> (SkarnPortalDialogV1, UnixStream) {
    let (skarn_end, chooser_end) = UnixStream::pair().unwrap();
    let dialog = manager.create_dialog_client(skarn_end.as_fd(), parent_window.into(), flags, &portal.qh, label.into());
    drop(skarn_end);
    portal.sync(harness);
    (dialog, chooser_end)
}

#[test]
fn a_dialog_client_is_unprivileged() {
    const OUTPUT_SOURCES: &str = "ext_output_image_capture_source_manager_v1";
    const TOPLEVEL_SOURCES: &str = "ext_foreign_toplevel_image_capture_source_manager_v1";
    // With the development switch and the policy that lets regular clients capture, so that a
    // regular client would see the manager and the capture source managers.
    let mut harness = Harness::new(true);
    let policy = Arc::new(PolicyCell::new(CapturePolicy::Unsandboxed));
    crate::capture::source::create_globals::<TestState>(&harness.display.handle(), &policy);
    let mut regular = harness.app();
    for interface in [MANAGER, OUTPUT_SOURCES, TOPLEVEL_SOURCES] {
        assert!(regular.sees(&mut harness, interface), "{interface}");
    }
    let mut portal = harness.portal();
    let (manager, _) = portal.bind_manager(&mut harness, "m");
    let (_dialog, chooser_end) = dialog_client(&mut harness, &mut portal, &manager, "", DialogFlags::Modal, "c");
    assert_eq!(portal.take(), [r#"c.parent(0, "")"#]);

    // The chooser's end is a connection of its own: a dialog client, which sees neither the
    // manager nor the capture source managers, and the rest as any client does.
    let mut chooser = Peer::new(chooser_end);
    for interface in [MANAGER, OUTPUT_SOURCES, TOPLEVEL_SOURCES] {
        assert!(!chooser.sees(&mut harness, interface), "{interface}");
    }
    assert!(chooser.sees(&mut harness, "xdg_wm_base"));
    let handle = harness.display.handle().backend_handle();
    let mut clients = Vec::new();
    handle.with_all_clients(|client| clients.push(client));
    let dialogs: Vec<(DialogId, Option<String>)> = clients
        .into_iter()
        .filter_map(|client| handle.get_client_data(client).ok())
        .filter_map(|data| {
            let state = data.downcast_ref::<ClientState>()?;
            match state.role {
                ClientRole::PortalDialog { dialog } => Some((dialog, state.program.clone())),
                _ => None,
            }
        })
        .collect();
    assert_eq!(dialogs, [(1, None)], "the first dialog client, of no known program");
}

#[test]
fn a_dialog_client_is_told_the_parent_skarn_found() {
    let mut harness = Harness::new(false);
    let mut app = harness.app();
    let (_editor, editor) = harness.app_window(&mut app, "org.example.Editor", "wayland:editor");
    // An application id too long for the event is clipped, as the toplevel list clips it.
    let long_app_id = "x".repeat(2000);
    let (_long, long) = harness.app_window(&mut app, &long_app_id, "x11:4600003");
    let mut portal = harness.portal();
    let (manager, _) = portal.bind_manager(&mut harness, "m");
    let unknown_flag = DialogFlags::from_bits_retain(0x8);
    let requests = [
        ("wayland:editor", DialogFlags::Modal, "modal"),
        // An unknown flag is ignored: without `modal` the dialog is modeless.
        ("wayland:editor", unknown_flag, "modeless"),
        ("x11:4600003", DialogFlags::Modal | unknown_flag, "long"),
        // A window that closed since, or never existed, is no parent; nor is none at all.
        ("wayland:unknown", DialogFlags::Modal, "unknown"),
        ("", DialogFlags::Modal, "none"),
    ];
    let mut dialogs = Vec::new();
    for (parent_window, flags, label) in requests {
        dialogs.push(dialog_client(
            &mut harness,
            &mut portal,
            &manager,
            parent_window,
            flags,
            label,
        ));
    }
    assert_eq!(
        portal.take(),
        [
            r#"modal.parent(1, "org.example.Editor")"#.to_string(),
            r#"modeless.parent(1, "org.example.Editor")"#.to_string(),
            format!("long.parent(1, {:?})", "x".repeat(MAX_TEXT)),
            r#"unknown.parent(0, "")"#.to_string(),
            r#"none.parent(0, "")"#.to_string(),
        ]
    );
    // What the toplevels of each client become children of, by the ids given in order.
    let state = &harness.state.portal;
    assert_eq!(state.dialog_parent(1), Some((editor.clone(), true)));
    assert_eq!(state.dialog_parent(2), Some((editor, false)));
    assert_eq!(state.dialog_parent(3), Some((long, true)));
    assert_eq!(state.dialog_parent(4), None);
    assert_eq!(state.dialog_parent(5), None);
    assert_eq!(state.dialog_parent(6), None, "no such dialog client");
}

#[test]
fn parent_closed_goes_out_once_when_the_parent_closes() {
    let mut harness = Harness::new(false);
    let mut app = harness.app();
    let (editor_toplevel, editor) = harness.app_window(&mut app, "org.example.Editor", "wayland:editor");
    let (_viewer_toplevel, viewer) = harness.app_window(&mut app, "org.example.Viewer", "wayland:viewer");
    let mut portal = harness.portal();
    let (manager, _) = portal.bind_manager(&mut harness, "m");
    let mut dialogs = Vec::new();
    for (parent_window, label) in [
        ("wayland:editor", "open"),
        ("wayland:editor", "save"),
        ("wayland:viewer", "view"),
        ("", "none"),
    ] {
        dialogs.push(dialog_client(
            &mut harness,
            &mut portal,
            &manager,
            parent_window,
            DialogFlags::Modal,
            label,
        ));
    }
    portal.take();

    // The editor closes: both of its dialogs are told, once each, and have no parent any more.
    editor_toplevel.destroy();
    app.sync(&mut harness);
    portal.sync(&mut harness);
    assert_eq!(portal.take(), ["open.parent_closed", "save.parent_closed"]);
    assert_eq!(harness.state.parents_closed, [1, 2]);
    assert_eq!(harness.state.portal.dialog_parent(1), None);
    assert_eq!(harness.state.portal.dialog_parent(2), None);
    // Nothing tells them a second time.
    assert_eq!(
        harness.state.portal.dialog_parent_closed(&editor),
        Vec::<DialogId>::new()
    );
    portal.sync(&mut harness);
    assert_eq!(portal.take(), Vec::<String>::new());
    // The viewer's dialog is still its child; the one without a parent heard nothing.
    assert_eq!(harness.state.portal.dialog_parent(3), Some((viewer, true)));
}

#[test]
fn destroying_the_dialog_object_ends_the_link_but_not_the_client() {
    let mut harness = Harness::new(false);
    let mut app = harness.app();
    let (editor_toplevel, _editor) = harness.app_window(&mut app, "org.example.Editor", "wayland:editor");
    let mut portal = harness.portal();
    let (manager, _) = portal.bind_manager(&mut harness, "m");
    let (open, chooser_end) = dialog_client(
        &mut harness,
        &mut portal,
        &manager,
        "wayland:editor",
        DialogFlags::Modal,
        "open",
    );
    let (save, _) = dialog_client(
        &mut harness,
        &mut portal,
        &manager,
        "wayland:editor",
        DialogFlags::Modal,
        "save",
    );
    let mut chooser = Peer::new(chooser_end);
    chooser.sync(&mut harness);
    portal.take();

    open.destroy();
    portal.sync(&mut harness);
    assert_eq!(
        harness.state.dialogs_gone,
        [1],
        "the client's windows become ordinary windows"
    );
    assert_eq!(harness.state.portal.dialog_parent(1), None);
    // The dialog process is still connected, until it exits.
    chooser.sync(&mut harness);

    // When the editor closes, only the dialog still linked to it is told.
    editor_toplevel.destroy();
    app.sync(&mut harness);
    portal.sync(&mut harness);
    assert_eq!(portal.take(), ["save.parent_closed"]);
    assert_eq!(harness.state.parents_closed, [2]);
    // A link whose parent closed ends like any other.
    save.destroy();
    portal.sync(&mut harness);
    assert_eq!(harness.state.dialogs_gone, [1, 2]);
    chooser.sync(&mut harness);
}

#[test]
fn a_dialog_client_needs_a_connected_unix_stream_socket() {
    let (pipe_read, _pipe_write) = rustix::pipe::pipe().unwrap();
    let (datagram, _datagram_peer) = UnixDatagram::pair().unwrap();
    let unconnected =
        rustix::net::socket(rustix::net::AddressFamily::UNIX, rustix::net::SocketType::STREAM, None).unwrap();
    let udp = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    let not_sockets: [OwnedFd; 4] = [pipe_read, datagram.into(), unconnected, udp.into()];

    let mut harness = Harness::new(false);
    for fd in not_sockets {
        let mut portal = harness.portal();
        let (manager, _) = portal.bind_manager(&mut harness, "m");
        let _dialog =
            manager.create_dialog_client(fd.as_fd(), String::new(), DialogFlags::empty(), &portal.qh, "c".into());
        assert_error(portal.roundtrip(&mut harness), MANAGER, 1);
    }
}

/*
 * Screenshots and colours
 */

#[test]
fn only_the_portal_sees_the_screenshot_manager_and_regular_clients_with_the_switch() {
    for allow_unprivileged in [false, true] {
        let mut harness = Harness::new(allow_unprivileged);
        let (regular, mut regular_peer) = harness.connect(ClientState::default());
        let mut portal = harness.portal();
        let mut sandboxed_peer = harness.connect(sandboxed(&regular)).1;
        let mut dialog = harness
            .connect(ClientState::with_role(ClientRole::PortalDialog { dialog: 1 }))
            .1;
        let mut xwayland = harness.connect(ForeignClientData).1;

        // The clients that see the manager, and no others.
        assert!(portal.sees(&mut harness, SCREENSHOTS));
        assert_eq!(regular_peer.sees(&mut harness, SCREENSHOTS), allow_unprivileged);
        assert!(
            !sandboxed_peer.sees(&mut harness, SCREENSHOTS),
            "never sandboxed clients"
        );
        assert!(!dialog.sees(&mut harness, SCREENSHOTS), "never dialog clients");
        assert!(!xwayland.sees(&mut harness, SCREENSHOTS), "never XWayland");

        // Version 1, like everything of the protocol: its objects are version 1 as well. A bind
        // sends nothing, its presence being the capability; without an output there is nowhere
        // to show a colour picker.
        let listed = portal
            .seen
            .globals
            .iter()
            .find(|(_, interface, _)| interface == SCREENSHOTS);
        assert_eq!(listed.map(|(_, _, version)| *version), Some(1));
        let screenshots = portal.bind_screenshots(&mut harness);
        let picker = screenshots.create_screenshot_picker(&portal.qh, "s".into());
        let colour = screenshots.create_color_picker(String::new(), &portal.qh, "c".into());
        portal.sync(&mut harness);
        assert_eq!((screenshots.version(), picker.version(), colour.version()), (1, 1, 1));
        assert_eq!(portal.take(), ["c.cancelled(Unavailable)"]);

        // Nor can a client that does not see it bind it by its name.
        let name = portal.global(SCREENSHOTS);
        let _bound: SkarnScreenshotManagerV1 = dialog.registry.bind(name, 1, &dialog.qh, ());
        assert!(dialog.roundtrip(&mut harness).is_err(), "the bind is refused");
    }
}

#[test]
fn a_screenshot_picker_chooses_one_source_and_remembers_nothing() {
    let mut harness = Harness::new(false);
    harness.output("DP-1", None);
    harness.output("HDMI-A-1", None);
    let mut portal = harness.portal();
    let screenshots = portal.bind_screenshots(&mut harness);
    let picker = screenshots.create_screenshot_picker(&portal.qh, "s".into());
    picker.set_app("org.gimp.GIMP".into(), "GIMP".into());
    picker.set_parent_window("x11:4600003".into());
    picker.set_source_types(SourceType::all());
    // Several sources, remembered: a screenshot shows one and is never remembered.
    picker.set_multiple(1);
    picker.set_persist(PersistMode::Persistent, 1);
    picker.set_cursor_visible(1);
    picker.preselect_output("HDMI-A-1".into());
    picker.preselect_all_outputs();
    picker.show();
    portal.sync(&mut harness);
    let expected = PickerSpec {
        purpose: PickerPurpose::Screenshot,
        app_id: "org.gimp.GIMP".into(),
        app_name: "GIMP".into(),
        parent_window: "x11:4600003".into(),
        types: ServerSourceType::all(),
        cursor_visible: true,
        preselect: vec![SourceKey::Output("HDMI-A-1".into()), SourceKey::AllOutputs],
        ..PickerSpec::default()
    };
    assert_eq!(harness.state.pickers[0].1, expected);
    assert_eq!(harness.modals(), [0], "shown");

    // HDMI-A-1, the first preselect, is selected and has the focus: Enter takes the screenshot
    // of it once the guard is over, with the cursor as the switch says, remembered never.
    harness.key(Keysym::Return, false, 100);
    portal.sync(&mut harness);
    assert!(portal.take().is_empty(), "within the guard");
    harness.tick(500);
    harness.key(Keysym::Return, false, 500);
    portal.sync(&mut harness);
    assert_eq!(portal.take(), [r#"s.selected_output("HDMI-A-1")"#, "s.done(1, 0)"]);

    // Configured until shown, like a screencast picker: its error ends the connection.
    let late = screenshots.create_screenshot_picker(&portal.qh, "t".into());
    late.show();
    late.set_cursor_visible(1);
    assert_error(portal.roundtrip(&mut harness), "skarn_screencast_picker_v1", 0);
}

/// The picker holds the seat after the pick until the portal destroys it, having captured the
/// pixel: the next dialog waits until then.
#[test]
fn a_colour_picker_answers_the_pixel_clicked() {
    let mut harness = Harness::new(false);
    harness.output("DP-1", None);
    harness.output("HDMI-A-1", None);
    let mut portal = harness.portal();
    let screenshots = portal.bind_screenshots(&mut harness);
    let c = screenshots.create_color_picker("x11:2a".into(), &portal.qh, "c".into());
    portal.sync(&mut harness);
    assert_eq!(harness.state.color_pickers[0].1, "x11:2a");
    assert_eq!(harness.dialogs(), ["c0"]);

    // A click right after it appeared picks nothing; one on the other output later picks the
    // pixel there, in that output's own pixels.
    harness.pointer((100.5, 700.25), true, 100);
    portal.sync(&mut harness);
    assert!(portal.take().is_empty(), "within the guard");
    harness.pointer((1920.0 + 33.9, 44.0), true, color_picker::GUARD.as_millis() as u64);
    portal.sync(&mut harness);
    assert_eq!(portal.take(), [r#"c.picked("HDMI-A-1", 33, 44)"#]);
    assert!(
        harness.state.ui.is_modal(),
        "the picker holds the seat for the portal's capture"
    );
    let _d = screenshots.create_color_picker(String::new(), &portal.qh, "d".into());
    portal.sync(&mut harness);
    assert_eq!(harness.dialogs(), ["c0", "c1"], "the next one waits");
    harness.pointer((10.0, 10.0), true, 900);
    portal.sync(&mut harness);
    assert!(portal.take().is_empty(), "a held picker picks nothing");
    c.destroy();
    portal.sync(&mut harness);
    assert_eq!(harness.dialogs(), ["c1"], "the seat goes to the next");

    // Enter picks where the pointer is.
    harness.pointer((5.0, 6.0), false, 1000);
    harness.key(Keysym::Return, false, 1600);
    portal.sync(&mut harness);
    assert_eq!(portal.take(), [r#"d.picked("DP-1", 5, 6)"#]);
}

#[test]
fn a_colour_picker_is_cancelled_or_closed_for_every_reason() {
    let mut harness = Harness::new(false);
    harness.output("DP-1", None);
    let mut portal = harness.portal();
    let screenshots = portal.bind_screenshots(&mut harness);
    let qh = portal.qh.clone();
    let pick = |label: &str| screenshots.create_color_picker(String::new(), &qh, label.into());

    // Esc: dismissed. Answered, the object is inert: destroying it closes nothing.
    let c0 = pick("c0");
    portal.sync(&mut harness);
    harness.key(Keysym::Escape, false, 100);
    portal.sync(&mut harness);
    assert_eq!(portal.take(), ["c0.cancelled(Dismissed)"]);
    assert!(!harness.state.ui.is_modal());
    c0.destroy();
    portal.sync(&mut harness);
    assert!(!harness.state.ui.is_modal());
    assert!(portal.take().is_empty());
    harness.state.gone.clear();

    // Destroyed while it waits behind another, and while it is up: it leaves the queue, or
    // closes, and is never answered.
    let c1 = pick("c1");
    let c2 = pick("c2");
    portal.sync(&mut harness);
    assert_eq!(harness.dialogs(), ["c1", "c2"]);
    c2.destroy();
    portal.sync(&mut harness);
    assert_eq!(harness.dialogs(), ["c1"]);
    c1.destroy();
    portal.sync(&mut harness);
    assert!(harness.dialogs().is_empty());
    assert!(!harness.state.ui.is_modal());
    assert_eq!(harness.state.gone.len(), 2);
    assert!(portal.take().is_empty(), "never answered");

    // With eight dialogs up or waiting, the ninth is unavailable at once.
    let pickers: Vec<_> = (0..MAX_MODALS).map(|index| pick(&format!("q{index}"))).collect();
    let _ninth = pick("q8");
    portal.sync(&mut harness);
    assert_eq!(portal.take(), ["q8.cancelled(Unavailable)"]);
    for _ in 0..MAX_MODALS {
        harness.key(Keysym::Escape, false, 300);
    }
    portal.sync(&mut harness);
    let dismissed: Vec<String> = (0..MAX_MODALS)
        .map(|index| format!("q{index}.cancelled(Dismissed)"))
        .collect();
    assert_eq!(portal.take(), dismissed);
    drop(pickers);

    // A parent window of more than MAX_STRING bytes is the screenshot manager's invalid_string.
    let _long = screenshots.create_color_picker("x".repeat(MAX_STRING + 1), &portal.qh, "long".into());
    assert_error(portal.roundtrip(&mut harness), SCREENSHOTS, 0);

    // Without an output there is nowhere to show it.
    let mut harness = Harness::new(false);
    let mut portal = harness.portal();
    let screenshots = portal.bind_screenshots(&mut harness);
    let _c = screenshots.create_color_picker(String::new(), &portal.qh, "c".into());
    portal.sync(&mut harness);
    assert_eq!(portal.take(), ["c.cancelled(Unavailable)"]);
}

/*
 * Strings
 */

#[test]
fn variables_too_long_for_one_event_are_not_exported() {
    assert!(protocol::exportable("XCURSOR_THEME", &"x".repeat(protocol::MAX_EXPORTED - 13)));
    assert!(!protocol::exportable("XCURSOR_THEME", &"x".repeat(protocol::MAX_EXPORTED - 12)));
    // An empty value (unset) always fits.
    assert!(protocol::exportable("DISPLAY", ""));
}

#[test]
fn strings_over_max_string_bytes_are_too_long() {
    let longest = "x".repeat(MAX_STRING);
    let too_long = "x".repeat(MAX_STRING + 1);
    assert_eq!(protocol::too_long(&[("app_id", &longest), ("trigger", "Ctrl+a")]), None);
    assert_eq!(
        protocol::too_long(&[("app_id", "org.example.App"), ("trigger", &too_long)]),
        Some(("trigger", MAX_STRING + 1))
    );

    // Through the wire: the longest string fits a request, and the event that echoes it.
    let mut harness = Harness::new(false);
    let mut portal = harness.portal();
    let (manager, _) = portal.bind_manager(&mut harness, "m");
    let long = "x".repeat(MAX_STRING);
    manager.query_toplevel(long.clone());
    portal.sync(&mut harness);
    assert_eq!(portal.take(), [format!("m.toplevel_info({long:?}, 0, 0)")]);

    // A 5000-byte string does not fit the 4096 bytes wayland-server reads a request into: the
    // request can never be read, and the connection ends before it is dispatched.
    manager.query_toplevel("x".repeat(5000));
    let ended = portal.roundtrip(&mut harness);
    assert!(portal.take().is_empty(), "never answered");
    assert!(matches!(ended, Err(None)), "closed without a protocol error: {ended:?}");
    assert!(
        harness.state.portal.supervisor.managers().is_empty(),
        "Skarn dropped the client"
    );
}

#[test]
fn a_shortcut_id_too_long_to_come_back_with_its_trigger_comes_back_unassigned() {
    let mut harness = Harness::new(false);
    harness.output("DP-1", None);
    let mut portal = harness.portal();
    let (manager, _) = portal.bind_manager(&mut harness, "m");
    let dialog = shortcuts_dialog(&manager, &portal, "org.example.App", Mode::Bind, "d");
    // Both rows fit their requests.
    let (short, long) = ("x".repeat(3900), "y".repeat(MAX_STRING));
    for id in [&short, &long] {
        dialog.add_shortcut(id.clone(), String::new(), None, None, RowFlags::empty());
    }
    dialog.show();
    portal.sync(&mut harness);

    // A long trigger, 37 bytes in either spelling: with the shorter id it fits an event of
    // 4096 bytes, with the longer one it does not, and the row comes back unassigned.
    let chord = parse_chord("Super+Ctrl+Alt+Shift+XF86AudioMicMute").unwrap();
    let rows = vec![(short.clone(), Some(chord)), (long.clone(), Some(chord))];
    let shown = harness.state.shortcuts[0].0.clone();
    protocol::answer_shortcuts(&mut harness.state.portal, &shown, ShortcutsOutcome::Done(rows));
    portal.sync(&mut harness);
    let trigger = chord.canonical();
    assert_eq!(
        portal.take(),
        [
            format!("d.assigned({short:?}, {trigger:?}, {trigger:?})"),
            format!("d.assigned({long:?}, \"\", \"\")"),
            "d.done".into(),
        ]
    );
}

/*
 * Notifications (skarn_notifier_v1)
 */

/// A notification with every string and path set.
fn saved_notification() -> Notification {
    Notification {
        app_name: "Screenshot".into(),
        app_icon: "applets-screenshooter".into(),
        summary: "Screenshot saved".into(),
        body: "Saved as a.png".into(),
        image: Some("/p/a.png".into()),
        file: Some("/p/a.png".into()),
        actions: NotifyActions::Open | NotifyActions::ShowInFolder,
        urgency: Urgency::Normal,
        timeout_ms: -1,
    }
}

/// `n` as the notifier labelled `label` receives it with `serial`.
fn notified(label: &str, serial: u32, n: &Notification) -> String {
    let path = |path: &Option<std::path::PathBuf>| path.as_ref().map_or(String::new(), |p| p.display().to_string());
    format!(
        "{label}.notify({serial}, {:?}, {:?}, {:?}, {:?}, {:?}, {:?}, {:#x}, {:?}, {})",
        n.app_name,
        n.app_icon,
        n.summary,
        n.body,
        path(&n.image),
        path(&n.file),
        n.actions.bits(),
        n.urgency,
        n.timeout_ms
    )
}

#[test]
fn only_the_portal_sees_the_notifier_and_regular_clients_with_the_switch() {
    for allow_unprivileged in [false, true] {
        let mut harness = Harness::new(allow_unprivileged);
        let (regular, mut regular_peer) = harness.connect(ClientState::default());
        let mut portal = harness.portal();
        let mut sandboxed_peer = harness.connect(sandboxed(&regular)).1;
        let mut dialog = harness
            .connect(ClientState::with_role(ClientRole::PortalDialog { dialog: 1 }))
            .1;
        let mut xwayland = harness.connect(ForeignClientData).1;

        assert!(portal.sees(&mut harness, NOTIFIER));
        assert_eq!(regular_peer.sees(&mut harness, NOTIFIER), allow_unprivileged);
        assert!(!sandboxed_peer.sees(&mut harness, NOTIFIER));
        assert!(!dialog.sees(&mut harness, NOTIFIER));
        assert!(!xwayland.sees(&mut harness, NOTIFIER));
    }
}

#[test]
fn notify_goes_to_the_newest_bind_with_serials_from_one() {
    let mut harness = Harness::new(false);
    // Nobody to tell yet.
    assert_eq!(
        notify::send(&mut harness.state.portal, saved_notification()),
        Err(NotifyUnavailable)
    );

    let mut portal = harness.portal();
    let first = portal.bind_notifier(&mut harness, "n1");
    assert!(portal.take().is_empty(), "a bind sends nothing");
    let n = saved_notification();
    assert_eq!(notify::send(&mut harness.state.portal, n.clone()), Ok(1));
    assert_eq!(notify::send(&mut harness.state.portal, n.clone()), Ok(2));
    portal.sync(&mut harness);
    assert_eq!(portal.take(), [notified("n1", 1, &n), notified("n1", 2, &n)]);

    // A second bind (a restarted portal) gets the next ones, counting from 1 on its own.
    let second = portal.bind_notifier(&mut harness, "n2");
    assert_eq!(notify::send(&mut harness.state.portal, n.clone()), Ok(1));
    portal.sync(&mut harness);
    assert_eq!(portal.take(), [notified("n2", 1, &n)]);

    // When it goes, the older one takes over where it was.
    second.destroy();
    portal.sync(&mut harness);
    assert_eq!(notify::send(&mut harness.state.portal, n.clone()), Ok(3));
    portal.sync(&mut harness);
    assert_eq!(portal.take(), [notified("n1", 3, &n)]);

    first.destroy();
    portal.sync(&mut harness);
    assert_eq!(notify::send(&mut harness.state.portal, n), Err(NotifyUnavailable));
}

#[test]
fn a_disconnected_portal_leaves_nobody_to_notify() {
    let mut harness = Harness::new(false);
    let mut portal = harness.portal();
    let _notifier = portal.bind_notifier(&mut harness, "n");
    // A copy of the socket, as a child another test forks holds until it executes its program:
    // the portal's end closing must still reach the display.
    let _forked = portal.socket.try_clone().unwrap();
    portal.disconnect();
    harness.dispatch();
    assert_eq!(
        notify::send(&mut harness.state.portal, saved_notification()),
        Err(NotifyUnavailable)
    );
}

#[test]
fn notifications_are_clipped_to_the_protocols_limits() {
    let mut harness = Harness::new(false);
    let mut portal = harness.portal();
    let _notifier = portal.bind_notifier(&mut harness, "n");

    // Two-byte characters: every cut lands on a character boundary.
    let long = |bytes: usize| "é".repeat(bytes / 2 + 1);
    let long_path = format!("/{}", "p".repeat(notify::MAX_PATH));
    let sent = Notification {
        app_name: long(notify::MAX_NAME),
        app_icon: "i".repeat(notify::MAX_NAME + 10),
        summary: format!("x{}", long(notify::MAX_SUMMARY)),
        body: long(notify::MAX_BODY),
        image: Some(long_path.clone().into()),
        file: Some(long_path.into()),
        actions: NotifyActions::Open | NotifyActions::ShowInFolder,
        urgency: Urgency::Critical,
        timeout_ms: 0,
    };
    assert_eq!(notify::send(&mut harness.state.portal, sent), Ok(1));
    portal.sync(&mut harness);
    let expected = Notification {
        app_name: "é".repeat(notify::MAX_NAME / 2),
        app_icon: "i".repeat(notify::MAX_NAME),
        // One ASCII byte first: the limit falls inside a character, which is left out whole.
        summary: format!("x{}", "é".repeat((notify::MAX_SUMMARY - 1) / 2)),
        body: "é".repeat(notify::MAX_BODY / 2),
        // A path is never cut: it goes as the empty string, and the actions with it.
        image: None,
        file: None,
        actions: NotifyActions::empty(),
        urgency: Urgency::Critical,
        timeout_ms: 0,
    };
    assert_eq!(portal.take(), [notified("n", 1, &expected)]);
    assert_eq!(expected.summary.len(), notify::MAX_SUMMARY - 1);

    // The longest path that fits goes as it is; a relative one does not go.
    let longest = format!("/{}", "p".repeat(notify::MAX_PATH - 1));
    let sent = Notification {
        image: Some("relative/a.png".into()),
        file: Some(longest.into()),
        ..saved_notification()
    };
    assert_eq!(notify::send(&mut harness.state.portal, sent.clone()), Ok(2));
    portal.sync(&mut harness);
    let expected = Notification { image: None, ..sent };
    assert_eq!(portal.take(), [notified("n", 2, &expected)]);
    // A file without actions stays without them.
    let sent = Notification {
        actions: NotifyActions::empty(),
        ..saved_notification()
    };
    assert_eq!(notify::send(&mut harness.state.portal, sent.clone()), Ok(3));
    portal.sync(&mut harness);
    assert_eq!(portal.take(), [notified("n", 3, &sent)]);
}

#[test]
fn a_serial_is_answered_once_and_unknown_serials_are_errors() {
    let invalid_serial = skarn_notifier_v1::Error::InvalidSerial as u32;
    let invalid_string = skarn_notifier_v1::Error::InvalidString as u32;

    let mut harness = Harness::new(false);
    let mut portal = harness.portal();
    let notifier = portal.bind_notifier(&mut harness, "n");
    for _ in 0..3 {
        notify::send(&mut harness.state.portal, saved_notification()).unwrap();
    }
    portal.sync(&mut harness);
    portal.take();
    // Each once, in any order.
    notifier.failed(2, "no org.freedesktop.Notifications".into());
    notifier.sent(1);
    portal.sync(&mut harness);
    // Answered twice.
    notifier.sent(1);
    assert_error(portal.roundtrip(&mut harness), NOTIFIER, invalid_serial);

    // Never sent: 0, and one past the last.
    for serial in [0, 2] {
        let mut portal = harness.portal();
        let notifier = portal.bind_notifier(&mut harness, "n");
        notify::send(&mut harness.state.portal, saved_notification()).unwrap();
        portal.sync(&mut harness);
        notifier.failed(serial, String::new());
        assert_error(portal.roundtrip(&mut harness), NOTIFIER, invalid_serial);
    }

    // A reason over MAX_STRING bytes.
    let mut portal = harness.portal();
    let notifier = portal.bind_notifier(&mut harness, "n");
    notify::send(&mut harness.state.portal, saved_notification()).unwrap();
    portal.sync(&mut harness);
    notifier.failed(1, "x".repeat(MAX_STRING + 1));
    assert_error(portal.roundtrip(&mut harness), NOTIFIER, invalid_string);
}
