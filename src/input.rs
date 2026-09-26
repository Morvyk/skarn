//! libinput event dispatch: keyboard (key bindings, VT switching and applications' global
//! shortcuts), pointer motion, buttons and scrolling.
//!
//! Every key event passes the keyboard filter ([`KeyFilter`]) before a client can get it. A key
//! press goes to the first of these that wants it:
//!
//! 1. virtual terminal switching: the keysyms `XF86Switch_VT_1..12`, which xkb produces for
//!    `Ctrl+Alt+F1..F12`, always switch;
//! 2. Skarn's dialogs ([`crate::ui`]), while one is up: every key but the `exit` and `vt`
//!    bindings goes to the dialog and never to a client, so a dialog can never trap the user
//!    (modifiers reach it through its keyboard grab, see [`KeyFilter::press`]);
//! 3. the compiled bindings ([`Skarn::binds`], from the config or the built-in `Super+Shift+E`
//!    = exit), in the order `[binds]` keys sort; the first match wins;
//! 4. applications' global shortcuts ([`crate::portal::shortcuts`]): the grab whose chord the
//!    press is gets `activated`, and `deactivated` when the key comes up;
//! 5. the focused client.
//!
//! Bindings and global shortcuts are matched on both the layout-independent latin keysym (`e`)
//! and the lowered modified keysym (`E` with Shift) so that neither the keyboard layout nor
//! Shift/Caps Lock can break them. A key whose press was intercepted has its release swallowed
//! too, so clients never see half a chord.
//!
//! Pointer events over window decorations never reach a client: motion updates the hovered
//! button and the cursor shape (resize arrows over borders), a left press on the titlebar
//! starts a move grab (a double click toggles maximize), on a border a resize grab, and a
//! button activates on release over it ([`Skarn::pointer_decoration_press`] and friends).

use std::time::{Duration, Instant};

use skarn_protocols::portal::v1::server::skarn_shortcut_v1::SkarnShortcutV1;
use smithay::{
    backend::{
        input::{
            AbsolutePositionEvent, Axis, AxisSource, ButtonState, Event, InputBackend, InputEvent, KeyState,
            KeyboardKeyEvent, PointerAxisEvent, PointerButtonEvent, PointerMotionEvent,
        },
        renderer::utils::with_renderer_surface_state,
        session::Session,
    },
    desktop::Window,
    input::{
        keyboard::{keysyms, FilterResult, Keycode, Keysym, ModifiersState},
        pointer::{AxisFrame, ButtonEvent, CursorIcon, GrabStartData, MotionEvent, RelativeMotionEvent},
    },
    reexports::wayland_server::{backend::ObjectId, protocol::wl_surface::WlSurface, Resource},
    utils::{Logical, Point, Serial, SERIAL_COUNTER},
    wayland::compositor::CompositorHandler,
};
use tracing::{debug, error, info, trace};

use crate::{
    config::{Action, Keybind, NamedAction},
    decor::{with_decoration, Button, DecorationHit, PointerTarget},
    portal::shortcuts::{GrabObject, ShortcutGrabs},
    shell::ResizeEdge,
    state::{KeyboardFocusTarget, Skarn},
    ui::UiKey,
};

/// The Linux input code of the left mouse button.
const BTN_LEFT: u32 = 0x110;

/// Two titlebar clicks closer than this toggle maximize.
const DOUBLE_CLICK: Duration = Duration::from_millis(400);

/// How a surface's pixels map onto logical coordinates, for the pointer log.
///
/// The pointer position a client is given is its surface-local logical position multiplied by
/// the client's scale (1 for a Wayland client, the output scale for an XWayland one, whose
/// pixels count as `1/scale` logical units). An X11 application that reacts to the pointer in
/// the wrong place is either being sent the wrong coordinate, which shows up here as a buffer
/// whose size is not `logical * scale`, or is mapping a correct one wrongly itself.
fn surface_mapping(state: &Skarn, surface: &WlSurface, local: Point<f64, Logical>) -> String {
    let scale = surface
        .client()
        .map(|client| state.client_compositor_state(&client).client_scale())
        .unwrap_or(1.0);
    let (buffer, dst) = with_renderer_surface_state(surface, |data| (data.buffer_size(), data.view().map(|view| view.dst)))
        .unwrap_or_default();
    let sent = (local.x * scale, local.y * scale);
    format!("sent as {sent:?} px, buffer {buffer:?}, drawn at {dst:?} logical, client scale {scale}")
}

/// The cursor shape for dragging `edges`.
fn resize_cursor(edges: ResizeEdge) -> CursorIcon {
    match edges {
        ResizeEdge::TOP => CursorIcon::NResize,
        ResizeEdge::BOTTOM => CursorIcon::SResize,
        ResizeEdge::LEFT => CursorIcon::WResize,
        ResizeEdge::RIGHT => CursorIcon::EResize,
        ResizeEdge::TOP_LEFT => CursorIcon::NwResize,
        ResizeEdge::TOP_RIGHT => CursorIcon::NeResize,
        ResizeEdge::BOTTOM_LEFT => CursorIcon::SwResize,
        ResizeEdge::BOTTOM_RIGHT => CursorIcon::SeResize,
        _ => CursorIcon::Default,
    }
}

/// What a key event the keyboard filter intercepted asks the compositor to do.
#[derive(Debug, Clone, PartialEq)]
pub enum KeyAction {
    /// A configured binding fired.
    Bind(Action),
    /// Switch to the given virtual terminal (`Ctrl+Alt+F1..F12`).
    VtSwitch(i32),
    /// A key pressed while one of Skarn's dialogs is up: it goes to the dialog.
    Ui(UiKey),
    /// A key whose press was intercepted came up: nothing more happens, except that a dialog
    /// stops repeating it.
    Release(Keycode),
    /// The key pressed the chord of an application's global shortcut, the grab: it gets
    /// `activated` ([`ShortcutGrabs::press`]).
    ShortcutDown(Keycode, ObjectId),
    /// A key whose press went to a global shortcut came up: the grab gets `deactivated` unless
    /// Skarn let go of it already ([`ShortcutGrabs::release`]).
    ShortcutUp(Keycode),
}

/// Maps a pressed key to an action, if it is bound.
///
/// `raw_latin_sym` is the layout-independent level-0 keysym (`e` on a latin layout, or the
/// latin fallback for non-latin layouts), `modified_sym` the keysym after modifiers (`E` with
/// Shift held). The VT switch keys are checked first, then `binds` in order.
pub fn key_action(
    binds: &[Keybind],
    mods: &ModifiersState,
    raw_latin_sym: Option<Keysym>,
    modified_sym: Keysym,
) -> Option<KeyAction> {
    let raw = modified_sym.raw();
    if (keysyms::KEY_XF86Switch_VT_1..=keysyms::KEY_XF86Switch_VT_12).contains(&raw) {
        return Some(KeyAction::VtSwitch((raw - keysyms::KEY_XF86Switch_VT_1 + 1) as i32));
    }
    binds
        .iter()
        .find(|bind| bind.matches(mods, raw_latin_sym, modified_sym))
        .map(|bind| KeyAction::Bind(bind.action.clone()))
}

/// Whether `action` still runs while one of Skarn's dialogs is up: switching virtual terminals
/// (the keys or a `vt` binding) and `exit`, so that a dialog can never trap the user, and
/// `stop-sharing`, which must work whatever is on screen. Every other key goes to the dialog.
fn passes_modal(action: &KeyAction) -> bool {
    matches!(
        action,
        KeyAction::VtSwitch(_)
            | KeyAction::Bind(
                Action::Named(NamedAction::Exit | NamedAction::StopSharing) | Action::Vt(_)
            )
    )
}

/// Whether `key` is a modifier: Shift, Control, Caps Lock, Meta, Alt, Super, Hyper, the ISO
/// level and group keys, Mode_switch or Num Lock, as the layout reads it.
fn is_modifier(key: &UiKey) -> bool {
    key.modified.is_modifier_key() || key.raw_latin.is_some_and(|sym| sym.is_modifier_key())
}

/// The keyboard filter: whether a key event goes to the focused client or what Skarn does with
/// it instead (see the [module docs](self)).
///
/// It runs inside Smithay's keyboard handling, with the keyboard's lock held, so it only reads
/// the compositor and writes down which releases to swallow; what an intercepted event asks
/// for ([`KeyAction`]) is done once the keyboard handling is over.
pub struct KeyFilter<'a, G: GrabObject<Id = ObjectId> = SkarnShortcutV1> {
    /// Skarn's own key bindings.
    pub binds: &'a [Keybind],
    /// Whether one of Skarn's dialogs is up.
    pub modal: bool,
    /// Applications' global shortcuts.
    pub grabs: &'a ShortcutGrabs<G>,
}

impl<G: GrabObject<Id = ObjectId>> KeyFilter<'_, G> {
    /// A key went down: `key` is how xkb reads it (a dialog gets it as it is). `None` forwards
    /// it to the focused client. The key code of a press that goes to Skarn itself (a binding,
    /// a VT switch, a dialog) is added to `suppressed`, so its release is swallowed too; a
    /// global shortcut's grab keeps its own keys.
    ///
    /// While a dialog is up a modifier (Shift, Ctrl, Alt, Super, the locks) is forwarded
    /// all the same: no client has the focus, so the dialogs' keyboard grab gets it
    /// ([`crate::ui::grab`]), but the keyboard counts it as a key a client may see. Its release,
    /// when it comes after the dialogs closed (the Ctrl of Ctrl+Enter), then reaches the client
    /// that got the focus back, with the modifiers that go with it; swallowed, it would leave
    /// that client thinking the modifier is still held.
    pub fn press(&self, key: UiKey, suppressed: &mut Vec<Keycode>) -> Option<KeyAction> {
        let action = key_action(self.binds, &key.mods, key.raw_latin, key.modified);
        if self.modal && !action.as_ref().is_some_and(passes_modal) {
            if is_modifier(&key) {
                return None;
            }
            suppressed.push(key.keycode);
            return Some(KeyAction::Ui(key));
        }
        if let Some(action) = action {
            suppressed.push(key.keycode);
            return Some(action);
        }
        let grab = self.grabs.match_press(&key.mods, key.raw_latin, key.modified)?;
        Some(KeyAction::ShortcutDown(key.keycode, grab))
    }

    /// The key `keycode` came up: its release goes where its press went. `None` forwards it to
    /// the focused client.
    pub fn release(&self, keycode: Keycode, suppressed: &mut Vec<Keycode>) -> Option<KeyAction> {
        if let Some(index) = suppressed.iter().position(|code| *code == keycode) {
            suppressed.remove(index);
            return Some(KeyAction::Release(keycode));
        }
        // Also when Skarn let go of the grab while the key was down: the client never saw the
        // press.
        self.grabs.holds(keycode).then_some(KeyAction::ShortcutUp(keycode))
    }
}

impl Skarn {
    /// Dispatches one input event.
    pub fn process_input_event<B: InputBackend>(&mut self, event: InputEvent<B>) {
        match event {
            InputEvent::Keyboard { event } => self.on_keyboard_key::<B>(event),
            InputEvent::PointerMotion { event } => self.on_pointer_motion::<B>(event),
            InputEvent::PointerMotionAbsolute { event } => self.on_pointer_motion_absolute::<B>(event),
            InputEvent::PointerButton { event } => self.on_pointer_button::<B>(event),
            InputEvent::PointerAxis { event } => self.on_pointer_axis::<B>(event),
            // Touch, tablets and gestures are not supported in this milestone.
            _ => {}
        }
        // What the dialogs' grabs left to do, now that the seat is free.
        if self.ui.has_commands() {
            self.ui_apply();
        }
    }

    fn on_keyboard_key<B: InputBackend>(&mut self, event: B::KeyboardKeyEvent) {
        let keycode = event.key_code();
        let key_state = event.state();
        let serial = SERIAL_COUNTER.next_serial();
        let time = Event::time_msec(&event);
        let Some(keyboard) = self.seat.get_keyboard() else {
            return;
        };
        trace!(?keycode, ?key_state, "key");
        // When a global shortcut goes down or up, CLOCK_MONOTONIC as the protocol has it: the time
        // libinput gives the event (when the key actually moved, which a push-to-talk wants),
        // else now.
        let now = match Event::time(&event) {
            0 => Duration::from(self.clock.now()),
            usec => Duration::from_micros(usec),
        };
        if key_state == KeyState::Pressed {
            // A key a global shortcut still holds that goes down again lost its release: the
            // grab lets go of it (see `ShortcutGrabs`), so the key's next release goes where
            // this press goes.
            self.portal.grabs.release(keycode, now);
        }

        let mut suppressed = std::mem::take(&mut self.suppressed_keys);
        let action = keyboard.input::<KeyAction, _>(self, keycode, key_state, serial, time, |state, mods, handle| {
            let filter = KeyFilter {
                binds: &state.binds,
                modal: state.ui.is_modal(),
                grabs: &state.portal.grabs,
            };
            let action = match key_state {
                KeyState::Pressed => filter.press(UiKey::new(keycode, mods, &handle), &mut suppressed),
                KeyState::Released => filter.release(keycode, &mut suppressed),
            };
            match action {
                Some(action) => FilterResult::Intercept(action),
                None => FilterResult::Forward,
            }
        });
        self.suppressed_keys = suppressed;

        match action {
            Some(KeyAction::Bind(action)) => self.run_action(&action),
            Some(KeyAction::VtSwitch(vt)) => self.switch_vt(vt),
            Some(KeyAction::Ui(key)) => self.ui_key(key),
            Some(KeyAction::Release(keycode)) => self.ui_key_released(keycode),
            Some(KeyAction::ShortcutDown(keycode, grab)) => self.portal.grabs.press(keycode, grab, now),
            Some(KeyAction::ShortcutUp(keycode)) => {
                self.portal.grabs.release(keycode, now);
            }
            None => {}
        }
    }

    /// Performs a bound action.
    pub fn run_action(&mut self, action: &Action) {
        match action {
            Action::Named(NamedAction::Exit) => {
                info!("exit requested by key binding");
                self.running = false;
                self.loop_signal.stop();
            }
            Action::Named(NamedAction::CloseWindow) => self.close_focused_window(),
            Action::Named(NamedAction::ReloadConfig) => {
                info!("config reload requested by key binding");
                self.reload_config();
            }
            Action::Named(NamedAction::ToggleMaximize) => {
                if let Some(window) = self.focused_window() {
                    self.toggle_maximize(&window);
                }
            }
            Action::Named(NamedAction::ToggleFullscreen) => {
                if let Some(window) = self.focused_window() {
                    self.toggle_fullscreen(&window);
                }
            }
            Action::Named(NamedAction::MinimizeWindow) => {
                if let Some(window) = self.focused_window() {
                    self.minimize_window(&window);
                }
            }
            Action::Named(NamedAction::CycleWindow) => self.cycle_window(),
            Action::Named(NamedAction::RestoreWindow) => self.restore_last_minimized(),
            Action::Named(NamedAction::StopSharing) => {
                info!(
                    sessions = self.capture.active_sessions(),
                    "stop sharing requested by key binding"
                );
                // The applications are told their sessions stopped; the capture pass then tells
                // the sharing indicator, which goes.
                self.capture.stop_all();
            }
            Action::Spawn(action) => self.spawn(&action.spawn),
            Action::Vt(action) => self.switch_vt(action.vt),
            Action::ToggleHdr(action) => {
                info!(output = action.toggle_hdr, "hdr toggle requested by key binding");
                self.toggle_hdr(&action.toggle_hdr);
            }
        }
    }

    /// The window holding the keyboard focus (a popup counts for its parent window).
    pub fn focused_window(&self) -> Option<Window> {
        match self.seat.get_keyboard().and_then(|keyboard| keyboard.current_focus())? {
            KeyboardFocusTarget::Window(window) => Some(window),
            KeyboardFocusTarget::Popup(popup) => self.window_for_surface_tree(popup.wl_surface()),
            KeyboardFocusTarget::Layer(_) => None,
        }
    }

    /// Asks the keyboard-focused toplevel to close (`xdg_toplevel.close`); popups and an empty
    /// focus are ignored.
    fn close_focused_window(&mut self) {
        let focus = self.seat.get_keyboard().and_then(|keyboard| keyboard.current_focus());
        match focus {
            Some(KeyboardFocusTarget::Window(window)) => {
                info!("closing the focused window");
                crate::window::send_close(&window);
            }
            Some(KeyboardFocusTarget::Popup(_)) => trace!("close-window ignored: a popup has the focus"),
            Some(KeyboardFocusTarget::Layer(_)) => trace!("close-window ignored: a layer surface has the focus"),
            None => trace!("close-window ignored: nothing is focused"),
        }
    }

    fn switch_vt(&mut self, vt: i32) {
        info!(vt, "switching virtual terminal");
        if let Err(err) = self.backend.session.change_vt(vt) {
            error!(vt, "failed to switch virtual terminal: {err}");
        }
    }

    fn on_pointer_motion<B: InputBackend>(&mut self, event: B::PointerMotionEvent) {
        let serial = SERIAL_COUNTER.next_serial();
        let pointer = self.pointer.clone();
        let old_location = pointer.current_location();
        let mut location = old_location;

        let under = self.surface_under(location);
        pointer.relative_motion(
            self,
            under,
            &RelativeMotionEvent {
                delta: event.delta(),
                delta_unaccel: event.delta_unaccel(),
                utime: event.time(),
            },
        );

        // Pointer constraints (games): a locked pointer never moves (the client only gets
        // the relative motion above); a confined one stays inside its region, sliding along
        // the edge when the motion would leave it.
        let constraint = self.active_pointer_constraint();
        if constraint.as_ref().map(|constraint| constraint.locked).unwrap_or(false) {
            pointer.frame(self);
            return;
        }
        let wanted = self.clamp_to_outputs(old_location + event.delta());
        location = wanted;
        if let Some(constraint) = constraint {
            let (surface, origin, region) = (constraint.surface, constraint.origin, constraint.region);
            let inside = |state: &Skarn, point: Point<f64, Logical>| -> bool {
                state
                    .surface_under(point)
                    .map(|(under, _)| under == surface)
                    .unwrap_or(false)
                    && region
                        .as_ref()
                        .map(|region| region.contains((point - origin).to_i32_round::<i32>()))
                        .unwrap_or(true)
            };
            // A pointer that is already outside the region (the client shrank it) is not
            // held: the motion goes through and the focus change unconfines it.
            if inside(self, old_location) {
                location = [wanted, (wanted.x, old_location.y).into(), (old_location.x, wanted.y).into()]
                    .into_iter()
                    .find(|candidate| inside(self, *candidate))
                    .unwrap_or(old_location);
            }
        }
        let under = self.surface_under(location);
        let over_surface = under.is_some();
        let focus_surface = under.as_ref().map(|(surface, _)| surface.clone());
        pointer.motion(
            self,
            under,
            &MotionEvent {
                location,
                serial,
                time: event.time_msec(),
            },
        );
        pointer.frame(self);
        if let Some(surface) = focus_surface {
            self.activate_pointer_constraint(&surface, location);
        }
        self.update_decoration_hover(location, over_surface);
        self.schedule_repaint_all();
    }

    fn on_pointer_motion_absolute<B: InputBackend>(&mut self, event: B::PointerMotionAbsoluteEvent) {
        let serial = SERIAL_COUNTER.next_serial();
        // Map the device's [0, 1] range over all outputs side by side (anvil's convention).
        let max_x = self
            .space
            .outputs()
            .filter_map(|o| self.space.output_geometry(o))
            .fold(0, |acc, geometry| acc + geometry.size.w);
        let max_y = self
            .space
            .outputs()
            .filter_map(|o| self.space.output_geometry(o))
            .map(|geometry| geometry.size.h)
            .max()
            .unwrap_or(0);
        if max_x == 0 || max_y == 0 {
            return;
        }
        let location = self.clamp_to_outputs((event.x_transformed(max_x), event.y_transformed(max_y)).into());

        let pointer = self.pointer.clone();
        if self.active_pointer_constraint().map(|constraint| constraint.locked).unwrap_or(false) {
            // Absolute devices cannot move a locked pointer either.
            return;
        }
        let under = self.surface_under(location);
        let over_surface = under.is_some();
        let focus_surface = under.as_ref().map(|(surface, _)| surface.clone());
        pointer.motion(
            self,
            under,
            &MotionEvent {
                location,
                serial,
                time: event.time_msec(),
            },
        );
        pointer.frame(self);
        if let Some(surface) = focus_surface {
            self.activate_pointer_constraint(&surface, location);
        }
        self.update_decoration_hover(location, over_surface);
        self.schedule_repaint_all();
    }

    /// Tracks which decoration part is under the pointer at `location`: the hovered button
    /// (highlight) and the cursor shape (resize arrows over borders, the arrow elsewhere).
    /// `over_surface` says a client surface has the pointer, in which case the client owns
    /// the cursor and no decoration is hovered.
    pub fn update_decoration_hover(&mut self, location: Point<f64, Logical>, over_surface: bool) {
        if self.pointer.is_grabbed() {
            // A move/resize grab keeps its cursor shape until it ends (the release re-evaluates).
            return;
        }
        let hit = if over_surface { None } else { self.decoration_under(location) };
        let previous = self.decoration_hover.take();
        let changed = match (&previous, &hit) {
            (Some((a, x)), Some((b, y))) => a != b || x != y,
            (None, None) => false,
            _ => true,
        };
        if !changed {
            self.decoration_hover = hit;
            return;
        }
        if let Some((window, _)) = previous.as_ref() {
            with_decoration(window, |deco| deco.hover = None);
        }
        let mut icon = CursorIcon::Default;
        if let Some((window, hit)) = hit.as_ref() {
            match hit {
                DecorationHit::Button(button) => with_decoration(window, |deco| deco.hover = Some(*button)),
                DecorationHit::Resize(edges) => icon = resize_cursor(*edges),
                DecorationHit::Titlebar => {}
            }
        }
        // Over a decoration the compositor owns the cursor shape; anywhere else the client's
        // own choice shows (see `Skarn::client_cursor`).
        self.decoration_cursor = hit.as_ref().map(|_| icon);
        self.decoration_hover = hit;
        self.refresh_cursor_status();
    }

    /// A left press on a decoration: focuses the window and starts what the part does (move
    /// grab, resize grab, button press, double-click maximize). Returns `true` if the press
    /// was consumed.
    fn pointer_decoration_press(&mut self, location: Point<f64, Logical>, serial: Serial) -> bool {
        if self.pointer.is_grabbed() {
            return false;
        }
        let Some((window, hit)) = self.decoration_under(location) else {
            return false;
        };
        self.focus_window(&window, serial);
        let start_data = GrabStartData {
            focus: None,
            button: BTN_LEFT,
            location,
        };
        match hit {
            DecorationHit::Titlebar => {
                let now = Instant::now();
                let double = self
                    .last_titlebar_click
                    .take()
                    .map(|(last, at)| last == window && now.duration_since(at) < DOUBLE_CLICK)
                    .unwrap_or(false);
                if double {
                    debug!("titlebar double click: toggling maximize");
                    self.toggle_maximize(&window);
                } else {
                    self.last_titlebar_click = Some((window.clone(), now));
                    self.begin_move(&window, start_data, serial);
                }
            }
            DecorationHit::Resize(edges) => {
                self.last_titlebar_click = None;
                self.begin_resize(&window, start_data, edges, serial);
            }
            DecorationHit::Button(button) => {
                self.last_titlebar_click = None;
                with_decoration(&window, |deco| deco.pressed = Some(button));
            }
        }
        self.schedule_repaint_all();
        true
    }

    /// A left release: activates the pressed titlebar button if the pointer is still on it.
    fn pointer_decoration_release(&mut self, location: Point<f64, Logical>) {
        let pressed: Vec<(Window, Button)> = self
            .space
            .elements()
            .filter_map(|window| with_decoration(window, |deco| deco.pressed.take()).map(|button| (window.clone(), button)))
            .collect();
        if pressed.is_empty() {
            return;
        }
        let hit = if self.pointer.is_grabbed() {
            None
        } else {
            self.decoration_under(location)
        };
        for (window, button) in pressed {
            let released_over = matches!(&hit, Some((hit_window, DecorationHit::Button(hit_button))) if *hit_window == window && *hit_button == button);
            if !released_over {
                continue;
            }
            match button {
                Button::Minimize => self.minimize_window(&window),
                Button::Maximize => self.toggle_maximize(&window),
                Button::Close => {
                    info!("close button: asking the window to close");
                    crate::window::send_close(&window);
                }
            }
        }
        self.schedule_repaint_all();
    }

    fn on_pointer_button<B: InputBackend>(&mut self, event: B::PointerButtonEvent) {
        let serial = SERIAL_COUNTER.next_serial();
        let button = event.button_code();
        let state = event.state();
        let location = self.pointer.current_location();
        if tracing::enabled!(tracing::Level::DEBUG) {
            let target = match self.pointer_target(location) {
                Some(PointerTarget::Surface(surface, origin)) => {
                    let local = location - origin;
                    let window = self.window_for_surface_tree(&surface);
                    let geometry = window.as_ref().and_then(|window| self.space.element_geometry(window));
                    let x11 = window.as_ref().and_then(crate::window::x11_geometry);
                    format!(
                        "surface at {origin:?}, local {local:?}, {}, window {geometry:?}, x11 {x11:?}",
                        surface_mapping(self, &surface, local)
                    )
                }
                Some(PointerTarget::Decoration(_, hit)) => format!("decoration {hit:?}"),
                None => "nothing".into(),
            };
            debug!(?state, button, ?location, target, "pointer button");
        }
        if state == ButtonState::Pressed {
            self.update_keyboard_focus(location, serial);
            if button == BTN_LEFT && self.pointer_decoration_press(location, serial) {
                // The decoration consumed the press; the pointer has no focus there, so the
                // event below reaches no client but keeps Smithay's button state consistent.
            }
        }
        let pointer = self.pointer.clone();
        pointer.button(
            self,
            &ButtonEvent {
                button,
                state,
                serial,
                time: event.time_msec(),
            },
        );
        pointer.frame(self);
        if state == ButtonState::Released && button == BTN_LEFT {
            self.pointer_decoration_release(location);
            self.update_decoration_hover(location, self.surface_under(location).is_some());
        }
    }

    /// Focuses and raises the window under `location` (or clears the focus when clicking the
    /// background), unless a grab is active.
    fn update_keyboard_focus(&mut self, location: Point<f64, Logical>, serial: Serial) {
        let Some(keyboard) = self.seat.get_keyboard() else {
            return;
        };
        if self.pointer.is_grabbed() || keyboard.is_grabbed() {
            return;
        }

        // A launcher (an `exclusive` layer surface) keeps the keyboard while it is up: a
        // click elsewhere must not take it away.
        if self.exclusive_layer().is_some() {
            return;
        }
        let target = self.pointer_target(location);
        // A click on a panel or a launcher goes to it, never to a window behind it; it only
        // takes the keyboard if it asked to be able to (`on_demand`).
        if let Some(PointerTarget::Surface(surface, _)) = &target {
            if let Some((_, layer)) = self.layer_for_surface(surface) {
                if layer.can_receive_keyboard_focus() {
                    self.focus_layer(&layer, serial);
                }
                return;
            }
        }

        // A fullscreen window on the output under the pointer takes the clicks on its
        // letterbox bars as well: nothing else is visible there. Its dialogs, which are drawn
        // over it, are what `pointer_target` found.
        let fullscreen = self
            .space
            .output_under(location)
            .next()
            .and_then(crate::shell::fullscreen_window);
        let window = match target {
            Some(PointerTarget::Surface(surface, _)) => self.window_for_surface_tree(&surface),
            Some(PointerTarget::Decoration(window, _)) => Some(window),
            None => None,
        }
        .or(fullscreen);

        match window {
            Some(window) => self.focus_window(&window, serial),
            None => {
                for window in self.space.elements() {
                    window.set_activated(false);
                    // Not-yet-committed toplevels get their initial configure (which carries
                    // the deactivated state) from the commit handler.
                    crate::window::send_configure(window, false);
                }
                let had_focus = keyboard.current_focus().is_some();
                keyboard.set_focus(self, None, serial);
                // Smithay does not report a cleared focus through `SeatHandler::focus_changed`.
                if had_focus {
                    self.on_focus_changed(None);
                }
                self.schedule_repaint_all();
            }
        }
    }

    fn on_pointer_axis<B: InputBackend>(&mut self, event: B::PointerAxisEvent) {
        let horizontal_amount = event
            .amount(Axis::Horizontal)
            .unwrap_or_else(|| event.amount_v120(Axis::Horizontal).unwrap_or(0.0) * 15.0 / 120.0);
        let vertical_amount = event
            .amount(Axis::Vertical)
            .unwrap_or_else(|| event.amount_v120(Axis::Vertical).unwrap_or(0.0) * 15.0 / 120.0);
        let horizontal_v120 = event.amount_v120(Axis::Horizontal);
        let vertical_v120 = event.amount_v120(Axis::Vertical);

        let mut frame = AxisFrame::new(event.time_msec()).source(event.source());
        if horizontal_amount != 0.0 {
            frame = frame.relative_direction(Axis::Horizontal, event.relative_direction(Axis::Horizontal));
            frame = frame.value(Axis::Horizontal, horizontal_amount);
            if let Some(discrete) = horizontal_v120 {
                frame = frame.v120(Axis::Horizontal, discrete as i32);
            }
        }
        if vertical_amount != 0.0 {
            frame = frame.relative_direction(Axis::Vertical, event.relative_direction(Axis::Vertical));
            frame = frame.value(Axis::Vertical, vertical_amount);
            if let Some(discrete) = vertical_v120 {
                frame = frame.v120(Axis::Vertical, discrete as i32);
            }
        }
        if event.source() == AxisSource::Finger {
            if event.amount(Axis::Horizontal) == Some(0.0) {
                frame = frame.stop(Axis::Horizontal);
            }
            if event.amount(Axis::Vertical) == Some(0.0) {
                frame = frame.stop(Axis::Vertical);
            }
        }

        let pointer = self.pointer.clone();
        pointer.axis(self, frame);
        pointer.frame(self);
    }

    /// Clamps a pointer position to the union of the output geometries.
    ///
    /// Outputs are laid out side by side; the x coordinate is clamped to the total width and
    /// the y coordinate to the height of the output at that x.
    pub fn clamp_to_outputs(&self, pos: Point<f64, Logical>) -> Point<f64, Logical> {
        let geometries: Vec<_> = self
            .space
            .outputs()
            .filter_map(|o| self.space.output_geometry(o))
            .collect();
        if geometries.is_empty() {
            return pos;
        }
        let min_x = geometries.iter().map(|g| g.loc.x).min().unwrap_or(0) as f64;
        let max_x = geometries
            .iter()
            .map(|g| g.loc.x + g.size.w)
            .max()
            .unwrap_or(0) as f64;
        // Smithay's `Rectangle::contains` is half-open on the far edge, so clamp to the last
        // position strictly inside the outputs; otherwise a pointer pushed against the right or
        // bottom screen edge would belong to no output (no cursor, no surface, focus lost).
        let clamped_x = pos.x.clamp(min_x, (max_x - 1.0).max(min_x));
        let column = geometries
            .iter()
            .find(|g| (g.loc.x as f64..(g.loc.x + g.size.w) as f64).contains(&clamped_x));
        match column {
            Some(geometry) => {
                let top = geometry.loc.y as f64;
                let bottom = ((geometry.loc.y + geometry.size.h) as f64 - 1.0).max(top);
                (clamped_x, pos.y.clamp(top, bottom)).into()
            }
            None => (clamped_x, pos.y).into(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use skarn_protocols::portal::v1::server::skarn_shortcut_v1::RejectReason;

    use crate::config::{default_binds, parse_chord, parse_keybind, Command};

    fn mods(logo: bool, shift: bool) -> ModifiersState {
        ModifiersState {
            logo,
            shift,
            ..ModifiersState::default()
        }
    }

    /// A global shortcut grab for the filter, which only asks whether a press is a grab's: all
    /// of them have the null object as their id, and what they are sent goes nowhere.
    struct Grab;

    impl GrabObject for Grab {
        type Id = ObjectId;

        fn grab_id(&self) -> ObjectId {
            ObjectId::null()
        }

        fn send_activated(&self, _time: Duration) {}

        fn send_deactivated(&self, _time: Duration) {}

        fn send_rejected(&self, _reason: RejectReason) {}
    }

    /// Grabs on `triggers`, added as they are: `ShortcutGrabs::validate` would refuse those
    /// Skarn uses itself, but a layout can still make two chords one key.
    fn grabs(triggers: &[&str]) -> ShortcutGrabs<Grab> {
        let mut grabs = ShortcutGrabs::default();
        for trigger in triggers {
            let chord = parse_chord(trigger).unwrap();
            grabs.add(Grab, "org.example.App".into(), trigger.to_string(), chord);
        }
        grabs
    }

    fn filter<'a>(binds: &'a [Keybind], grabs: &'a ShortcutGrabs<Grab>, modal: bool) -> KeyFilter<'a, Grab> {
        KeyFilter { binds, modal, grabs }
    }

    /// The key `keycode`, read as `raw` without modifiers and as `modified` with `mods` held.
    fn key(keycode: u32, mods: ModifiersState, raw: Keysym, modified: Keysym) -> UiKey {
        UiKey {
            keycode: Keycode::new(keycode),
            modified,
            raw_latin: Some(raw),
            mods,
        }
    }

    fn ctrl_alt() -> ModifiersState {
        ModifiersState {
            ctrl: true,
            alt: true,
            ..ModifiersState::default()
        }
    }

    const KEY_R: u32 = 27;
    const KEY_E: u32 = 26;
    const KEY_A: u32 = 38;
    const KEY_RETURN: u32 = 36;
    const KEY_F2: u32 = 68;

    #[test]
    fn a_press_goes_to_vt_switches_dialogs_binds_and_global_shortcuts_in_this_order() {
        let spawn = Action::spawn(Command::Shell("kitty".into()));
        let binds = vec![
            parse_keybind("Super+Return", spawn.clone()).unwrap(),
            parse_keybind("Super+Shift+E", Action::EXIT).unwrap(),
        ];
        let grabs = grabs(&["Ctrl+Alt+F2", "Super+Return", "Ctrl+Alt+r", "Super+Shift+e"]);
        let vt = key(KEY_F2, ctrl_alt(), Keysym::F2, Keysym::XF86_Switch_VT_2);
        let terminal = key(KEY_RETURN, mods(true, false), Keysym::Return, Keysym::Return);
        let exit = key(KEY_E, mods(true, true), Keysym::e, Keysym::E);
        let record = key(KEY_R, ctrl_alt(), Keysym::r, Keysym::r);
        let typed = key(KEY_A, ModifiersState::default(), Keysym::a, Keysym::a);
        let mut suppressed = Vec::new();

        let normal = filter(&binds, &grabs, false);
        assert_eq!(normal.press(vt, &mut suppressed), Some(KeyAction::VtSwitch(2)));
        assert_eq!(normal.press(terminal, &mut suppressed), Some(KeyAction::Bind(spawn)));
        assert_eq!(normal.press(exit, &mut suppressed), Some(KeyAction::Bind(Action::EXIT)));
        let record_down = KeyAction::ShortcutDown(Keycode::new(KEY_R), ObjectId::null());
        assert_eq!(normal.press(record, &mut suppressed), Some(record_down));
        assert_eq!(normal.press(typed, &mut suppressed), None, "the client's");
        // Ctrl+r is not the chord.
        let ctrl = ModifiersState {
            ctrl: true,
            ..ModifiersState::default()
        };
        let other = key(KEY_R, ctrl, Keysym::r, Keysym::r);
        assert_eq!(normal.press(other, &mut suppressed), None);
        let codes = [KEY_F2, KEY_RETURN, KEY_E].map(Keycode::new);
        assert_eq!(suppressed, codes, "a grab keeps its keys itself");

        // A dialog takes every key but VT switches and exit, global shortcuts included.
        let mut suppressed = Vec::new();
        let modal = filter(&binds, &grabs, true);
        assert_eq!(modal.press(vt, &mut suppressed), Some(KeyAction::VtSwitch(2)));
        assert_eq!(modal.press(exit, &mut suppressed), Some(KeyAction::Bind(Action::EXIT)));
        for key in [terminal, record, typed] {
            assert_eq!(modal.press(key, &mut suppressed), Some(KeyAction::Ui(key)));
        }
        let codes = [KEY_F2, KEY_E, KEY_RETURN, KEY_R, KEY_A].map(Keycode::new);
        assert_eq!(suppressed, codes);
    }

    #[test]
    fn modifiers_pressed_while_a_dialog_is_up_are_left_to_the_keyboard() {
        let binds = default_binds();
        let grabs = grabs(&[]);
        let modal = filter(&binds, &grabs, true);
        let mut suppressed = Vec::new();
        // Ctrl, then Ctrl+Enter: the dialogs' grab gets Ctrl, the filter hands them Enter.
        let ctrl = ModifiersState {
            ctrl: true,
            ..ModifiersState::default()
        };
        let control = key(37, ctrl, Keysym::Control_L, Keysym::Control_L);
        assert_eq!(modal.press(control, &mut suppressed), None);
        let enter = key(KEY_RETURN, ctrl, Keysym::Return, Keysym::Return);
        assert_eq!(modal.press(enter, &mut suppressed), Some(KeyAction::Ui(enter)));
        assert_eq!(
            suppressed,
            [Keycode::new(KEY_RETURN)],
            "only Enter's release is swallowed"
        );
        // Every other modifier as well, whatever is held with it; AltGr and the locks too.
        let modifiers = [
            (50, Keysym::Shift_L, Keysym::Shift_L),
            (62, Keysym::Shift_R, Keysym::Shift_R),
            (105, Keysym::Control_R, Keysym::Control_R),
            (64, Keysym::Alt_L, Keysym::Alt_L),
            (64, Keysym::Alt_L, Keysym::Meta_L),
            (133, Keysym::Super_L, Keysym::Super_L),
            (108, Keysym::ISO_Level3_Shift, Keysym::ISO_Level3_Shift),
            (66, Keysym::Caps_Lock, Keysym::Caps_Lock),
            (77, Keysym::Num_Lock, Keysym::Num_Lock),
        ];
        for (code, raw, modified) in modifiers {
            let press = key(code, mods(true, true), raw, modified);
            assert_eq!(modal.press(press, &mut suppressed), None, "{modified:?}");
        }
        assert_eq!(suppressed, [Keycode::new(KEY_RETURN)]);
        // A modifier's release goes on too, and Enter's is the dialogs'.
        assert_eq!(modal.release(Keycode::new(37), &mut suppressed), None);
        let release = modal.release(Keycode::new(KEY_RETURN), &mut suppressed);
        assert_eq!(release, Some(KeyAction::Release(Keycode::new(KEY_RETURN))));
        // Without a dialog nothing changes: a modifier is the client's.
        let normal = filter(&binds, &grabs, false);
        assert_eq!(normal.press(control, &mut suppressed), None);
        assert!(suppressed.is_empty());
    }

    #[test]
    fn a_release_goes_where_its_press_went() {
        let binds = default_binds();
        let mut grabs = grabs(&["Ctrl+Alt+r"]);
        let exit = key(KEY_E, mods(true, true), Keysym::e, Keysym::E);
        let record = key(KEY_R, ctrl_alt(), Keysym::r, Keysym::r);
        let (e, r, a) = (Keycode::new(KEY_E), Keycode::new(KEY_R), Keycode::new(KEY_A));
        let mut suppressed = Vec::new();
        let at = Duration::from_millis;

        // Exit, the global shortcut (which Skarn then presses, once the filter is done), a key
        // for the client.
        assert!(filter(&binds, &grabs, false).press(exit, &mut suppressed).is_some());
        let down = filter(&binds, &grabs, false).press(record, &mut suppressed);
        assert_eq!(down, Some(KeyAction::ShortcutDown(r, ObjectId::null())));
        grabs.press(r, ObjectId::null(), at(10));

        let release = |grabs: &ShortcutGrabs<Grab>, suppressed: &mut Vec<Keycode>, keycode| {
            filter(&binds, grabs, false).release(keycode, suppressed)
        };
        assert_eq!(release(&grabs, &mut suppressed, e), Some(KeyAction::Release(e)));
        assert!(suppressed.is_empty());
        // A second release is the client's.
        assert_eq!(release(&grabs, &mut suppressed, e), None);
        assert_eq!(release(&grabs, &mut suppressed, a), None);
        assert_eq!(release(&grabs, &mut suppressed, r), Some(KeyAction::ShortcutUp(r)));
        assert!(grabs.release(r, at(20)));
        assert_eq!(release(&grabs, &mut suppressed, r), None);

        // Skarn let go of the grab while its key was down (a VT switch, a dialog): the release
        // still is the grab's, whatever is up by then.
        grabs.press(r, ObjectId::null(), at(30));
        grabs.release_all(at(40));
        assert_eq!(release(&grabs, &mut suppressed, r), Some(KeyAction::ShortcutUp(r)));
        let modal = filter(&binds, &grabs, true);
        assert_eq!(modal.release(r, &mut suppressed), Some(KeyAction::ShortcutUp(r)));
    }

    fn is_exit_chord(mods: &ModifiersState, raw_latin_sym: Option<Keysym>, modified_sym: Keysym) -> bool {
        key_action(&default_binds(), mods, raw_latin_sym, modified_sym)
            == Some(KeyAction::Bind(Action::Named(NamedAction::Exit)))
    }

    #[test]
    fn exit_chord_matches_lowercase_and_uppercase() {
        // Latin layout, Shift held: raw is `e`, modified is `E`.
        assert!(is_exit_chord(&mods(true, true), Some(Keysym::e), Keysym::E));
        // Caps Lock without Shift is not the chord.
        assert!(!is_exit_chord(&mods(true, false), Some(Keysym::e), Keysym::E));
        // Non-latin layout with a latin fallback.
        assert!(is_exit_chord(&mods(true, true), Some(Keysym::e), Keysym::Cyrillic_U));
        // Non-latin layout without fallback but the modified sym happens to be E.
        assert!(is_exit_chord(&mods(true, true), None, Keysym::E));
        // Missing Super.
        assert!(!is_exit_chord(&mods(false, true), Some(Keysym::e), Keysym::E));
        // Wrong key.
        assert!(!is_exit_chord(&mods(true, true), Some(Keysym::q), Keysym::Q));
    }

    #[test]
    fn vt_switch_actions() {
        let binds = default_binds();
        assert_eq!(
            key_action(&binds, &mods(false, false), None, Keysym::XF86_Switch_VT_1),
            Some(KeyAction::VtSwitch(1))
        );
        assert_eq!(
            key_action(&binds, &mods(false, false), None, Keysym::XF86_Switch_VT_12),
            Some(KeyAction::VtSwitch(12))
        );
        assert_eq!(key_action(&binds, &mods(false, false), Some(Keysym::e), Keysym::e), None);
    }

    #[test]
    fn only_vt_switches_exit_and_stop_sharing_pass_a_dialog() {
        let binds = vec![
            parse_keybind("Super+Return", Action::spawn(Command::Shell("kitty".into()))).unwrap(),
            parse_keybind("Super+Shift+E", Action::EXIT).unwrap(),
            parse_keybind("Super+Shift+Escape", Action::Named(NamedAction::StopSharing)).unwrap(),
            parse_keybind("Super+F2", Action::vt(2)).unwrap(),
            parse_keybind("Super+Q", Action::Named(NamedAction::CloseWindow)).unwrap(),
        ];
        let passes = |mods: ModifiersState, raw: Keysym, modified: Keysym| {
            key_action(&binds, &mods, Some(raw), modified).is_some_and(|action| passes_modal(&action))
        };
        assert!(passes(mods(false, false), Keysym::XF86_Switch_VT_3, Keysym::XF86_Switch_VT_3));
        assert!(passes(mods(true, true), Keysym::e, Keysym::E), "exit");
        assert!(passes(mods(true, false), Keysym::F2, Keysym::F2), "a vt binding");
        assert!(passes(mods(true, true), Keysym::Escape, Keysym::Escape), "stop-sharing");
        assert!(!passes(mods(true, false), Keysym::Return, Keysym::Return), "spawn");
        assert!(!passes(mods(true, false), Keysym::q, Keysym::q), "close-window");
        assert!(!passes(mods(false, false), Keysym::Escape, Keysym::Escape), "not bound");
    }

    #[test]
    fn the_stop_sharing_binding_goes_to_skarn() {
        const KEY_ESCAPE: u32 = 9;
        let stop = Action::Named(NamedAction::StopSharing);
        let binds = vec![
            parse_keybind("Super+Shift+Escape", stop.clone()).unwrap(),
            parse_keybind("Super+Shift+E", Action::EXIT).unwrap(),
        ];
        // An application's grab on the same chord does not get it: Skarn's binds win.
        let grabs = grabs(&["Super+Shift+Escape"]);
        let press = key(KEY_ESCAPE, mods(true, true), Keysym::Escape, Keysym::Escape);
        let mut suppressed = Vec::new();
        let action = filter(&binds, &grabs, false).press(press, &mut suppressed);
        assert_eq!(action, Some(KeyAction::Bind(stop)));
        assert_eq!(suppressed, [Keycode::new(KEY_ESCAPE)], "its release is swallowed too");
        let release = filter(&binds, &grabs, false).release(Keycode::new(KEY_ESCAPE), &mut suppressed);
        assert_eq!(release, Some(KeyAction::Release(Keycode::new(KEY_ESCAPE))));
        // Without Super it is the client's Escape.
        let plain = key(KEY_ESCAPE, ModifiersState::default(), Keysym::Escape, Keysym::Escape);
        assert_eq!(filter(&binds, &grabs, false).press(plain, &mut suppressed), None);
        // It works with a dialog up too, like VT switches and exit.
        let modal = filter(&binds, &grabs, true).press(press, &mut suppressed);
        assert_eq!(modal, Some(KeyAction::Bind(Action::Named(NamedAction::StopSharing))));
    }

    #[test]
    fn first_matching_bind_wins_and_unbound_keys_are_forwarded() {
        let spawn = Action::spawn(Command::Shell("kitty".into()));
        let binds = vec![
            parse_keybind("Super+Return", spawn.clone()).unwrap(),
            parse_keybind("Super+Return", Action::Named(NamedAction::Exit)).unwrap(),
            parse_keybind("Super+Shift+E", Action::Named(NamedAction::Exit)).unwrap(),
        ];
        assert_eq!(
            key_action(&binds, &mods(true, false), Some(Keysym::Return), Keysym::Return),
            Some(KeyAction::Bind(spawn))
        );
        assert_eq!(
            key_action(&binds, &mods(true, true), Some(Keysym::e), Keysym::E),
            Some(KeyAction::Bind(Action::Named(NamedAction::Exit)))
        );
        assert_eq!(key_action(&binds, &mods(false, false), Some(Keysym::Return), Keysym::Return), None);
        assert_eq!(key_action(&binds, &mods(true, true), Some(Keysym::Return), Keysym::Return), None);
    }
}
