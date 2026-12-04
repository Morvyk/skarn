//! libinput event dispatch: keyboard (key bindings, VT switching and applications' global
//! shortcuts), pointer motion, buttons and scrolling.
//!
//! Every key event passes the keyboard filter ([`KeyFilter`]) before a client can get it. A key
//! press goes to the first of these that wants it (contract A28):
//!
//! 1. virtual terminal switching: the keysyms `XF86Switch_VT_1..12`, which xkb produces for
//!    `Ctrl+Alt+F1..F12`, always switch;
//! 2. the session lock ([`crate::lock`]), while the session is locked: binds with
//!    `when-locked = true` fire, and every other key goes to the lock surface that has the
//!    keyboard, or nowhere when none has; nothing below is asked (a dialog is suspended while
//!    the session is locked, global shortcuts get nothing);
//! 3. Skarn's dialogs ([`crate::ui`]), while one is up: every key but the `exit`, `vt`,
//!    `stop-sharing` and `screenshot` bindings goes to the dialog and never to a client, so a
//!    dialog can never trap the user (modifiers reach it through its keyboard grab, see
//!    [`KeyFilter::press`]); inhibited shortcuts change nothing here, no client gets the keys;
//!    then, while one of the panel's surfaces has the keyboard ([`crate::panel::host::focus`],
//!    [`ShellKeys`]): in a text field every key that types goes to the field, bound or not;
//!    otherwise binds, runtime binds and global shortcuts come first as below, modifiers go on
//!    (to no client), and every other key goes to the panel;
//! 4. keyboard shortcuts inhibit ([`crate::shortcuts_inhibit`]), while the focused surface's
//!    inhibitor is active: binds with `when-inhibited = true` and `toggle-shortcuts-inhibit`
//!    fire, and every other key, global shortcuts' included, goes to the focused client;
//! 5. the compiled bindings ([`Skarn::binds`], Skarn's defaults and `[binds]`), in their order;
//!    the first match wins; a binding with `repeat = true` runs again at the keyboard's repeat
//!    delay and rate while its key is held ([`BindRepeat`]);
//! 6. the IPC's runtime binds ([`crate::ipc::binds`]): the connection that registered the chord
//!    is told (`bind-triggered`), and the key is swallowed as a binding's is, except a modifier
//!    key, which also goes on to the client;
//! 7. applications' global shortcuts ([`crate::portal::shortcuts`]): the grab whose chord the
//!    press is gets `activated`, and `deactivated` when the key comes up;
//! 8. the focused client.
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
//!
//! # One seat pipeline
//!
//! The libinput handlers are thin adapters: they read the event's values and call the seat
//! functions ([`Skarn::keyboard_key`], [`Skarn::pointer_motion_relative`],
//! [`Skarn::pointer_motion_absolute`], [`Skarn::pointer_button`], [`Skarn::pointer_axis`]), which
//! know nothing of the backend and take the [`InputSource`] with the values. Everything that
//! feeds the seat goes through them, so binds, the dialogs' filter, global shortcuts, popup grabs
//! and focus changes behave the same for every producer: the headless backend's test control
//! socket passes [`InputSource::Physical`] (on a headless seat it *is* the keyboard and the
//! mouse), the IPC's input actions [`InputSource::Synthetic`] (contract A9). Only physical input
//! is user activity ([`Skarn::on_user_activity`], contract A8), so a script can neither keep the
//! session awake nor light the screens by accident. A synthetic key goes through `[binds]` and
//! global shortcuts only when its caller asks ([`KeyFilter::press_synthetic`]) and never switches
//! virtual terminals (nor reaches runtime binds without it), and while one of Skarn's dialogs is
//! up synthetic presses, motion and
//! scrolling are dropped here as well as by the IPC's gate: a dialog reads only what a person
//! does. A release is always delivered, since the seat's own state (the pressed keys, the
//! modifiers) needs it and a release cannot type.

use std::time::{Duration, Instant};

use skarn_protocols::portal::v1::server::skarn_shortcut_v1::SkarnShortcutV1;
use smithay::{
    backend::{
        input::{
            AbsolutePositionEvent, Axis, AxisSource, ButtonState, Event, InputBackend, InputEvent, InputTime, KeyState,
            KeyboardKeyEvent, PointerAxisEvent, PointerButtonEvent, PointerMotionEvent, Switch, SwitchState,
            SwitchToggleEvent,
        },
        renderer::utils::with_renderer_surface_state,
    },
    desktop::Window,
    input::{
        keyboard::{keysyms, FilterResult, Keycode, Keysym, ModifiersState},
        pointer::{AxisFrame, ButtonEvent, CursorIcon, GrabStartData, MotionEvent, RelativeMotionEvent},
    },
    reexports::{
        calloop::timer::{TimeoutAction, Timer},
        wayland_server::{backend::ObjectId, protocol::wl_surface::WlSurface, Resource},
    },
    utils::{Logical, Point, Serial, SERIAL_COUNTER},
    wayland::compositor::CompositorHandler,
};
use tracing::{debug, info, trace, warn};

use crate::{
    config::{Action, Keybind},
    decor::{with_decoration, Button, DecorationHit, PointerTarget},
    hooks::ActivityKind,
    ipc::{actions::ActionStart, binds::ClientBinds},
    portal::shortcuts::{GrabObject, ShortcutGrabs},
    shell::ResizeEdge,
    state::{KeyboardFocusTarget, Skarn},
    synthetic::SyntheticId,
    ui::{RepeatInfo, UiKey},
};

#[cfg(test)]
pub(crate) mod seat_tests;

/// Who produced an input event: what the seat functions do with it depends on it (see the
/// [module docs](self)).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InputSource {
    /// A person: libinput's devices, and on a headless seat the test control socket.
    Physical,
    /// A producer of synthetic input registered with the IPC's core ([`crate::synthetic`]).
    Synthetic(SyntheticId),
}

impl InputSource {
    /// Whether the event is synthetic.
    pub fn is_synthetic(self) -> bool {
        matches!(self, InputSource::Synthetic(_))
    }
}

/// An absolute motion could not move the pointer: a client holds it locked
/// (`zwp_locked_pointer_v1`), and only relative motion reaches it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PointerLocked;

/// The Linux input code of the left mouse button.
const BTN_LEFT: u32 = 0x110;
/// The right mouse button (`BTN_RIGHT`): a titlebar's window menu.
const BTN_RIGHT: u32 = 0x111;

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
pub(crate) fn resize_cursor(edges: ResizeEdge) -> CursorIcon {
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
    /// A configured binding with `repeat = true` fired: it runs now, and again while its key is
    /// held ([`BindRepeat`]).
    RepeatBind(Action),
    /// A release-triggered binding latches its action without running it yet.
    ReleaseBind(Action),
    /// A binding on a modifier key alone (`Super_L`): the key goes on to the client, and the
    /// action runs when it comes up, unless another key or a button went down meanwhile.
    TapBind(Action),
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
    /// A key pressed while the session is locked and no lock surface has the keyboard: it goes
    /// nowhere, and its release neither.
    Swallowed,
    /// The key pressed the chord of an IPC connection's runtime bind `id`: its owner is told.
    /// With `forward` (a bind on a modifier key) the key goes on to the client all the same;
    /// otherwise it is swallowed with its release, as a binding's key is.
    ClientBind {
        keycode: Keycode,
        id: String,
        forward: bool,
    },
    /// A key pressed while one of the panel's surfaces has the keyboard: it goes to the panel's
    /// host ([`Skarn::panel_key`]).
    Shell(UiKey),
    /// A physical key pressed while the panel's lock screen holds the session (S2 CMP.14,
    /// contract A10): nobody has the keyboard then, and the key goes straight to the lock screen
    /// ([`Skarn::panel_lock_key`]), never through the host's queues.
    LockUi(UiKey),
}

/// What the keyboard filter does for the panel (02 §9.7), from what has the keyboard.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ShellKeys {
    /// No panel surface has the keyboard.
    #[default]
    None,
    /// One has, and its focused widget is no text field: binds come first.
    Nav,
    /// One has, and its focused widget is a text field: every key that types is the field's.
    Text,
    /// The secure band (the native lock screen) is open: typed keys are its, and synthetic
    /// presses reach nothing (02 KR-22).
    Secure,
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
        .map(fired)
}

/// What a matching binding asks for: its action, repeated while held if it says so.
fn fired(bind: &Keybind) -> KeyAction {
    if bind.chord().is_tap() { return KeyAction::TapBind(bind.action.clone()); }
    if bind.on_release { return KeyAction::ReleaseBind(bind.action.clone()); }
    match bind.repeat {
        true => KeyAction::RepeatBind(bind.action.clone()),
        false => KeyAction::Bind(bind.action.clone()),
    }
}

/// Whether a binding fires while keyboard shortcuts are inhibited: it says `when-inhibited =
/// true`, or its action is `toggle-shortcuts-inhibit`, which always does so that the user can
/// take the keyboard back.
fn fires_inhibited(bind: &Keybind) -> bool {
    bind.inhibited || matches!(bind.action, Action::ToggleShortcutsInhibit {})
}

/// Whether `action` still runs while one of Skarn's dialogs is up: switching virtual terminals
/// (the keys or a `vt` binding) and `exit`, so that a dialog can never trap the user,
/// `stop-sharing`, which must work whatever is on screen, and `screenshot`, whose bind cancels
/// the screenshot editor it opened and does nothing over another dialog (03 SH-23). Every other
/// key goes to the dialog.
fn passes_modal(action: &KeyAction) -> bool {
    match action {
        KeyAction::VtSwitch(_) => true,
        KeyAction::Bind(action) | KeyAction::RepeatBind(action) => matches!(
            action,
            Action::Exit {}
                | Action::StopSharing {}
                | Action::Vt { .. }
                | Action::Screenshot(_)
                | Action::SwitchWindow { .. }
        ),
        _ => false,
    }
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
    /// The switcher's chords: tried last, and the only bindings of Skarn's besides those of
    /// [`passes_modal`] that a dialog lets through (they step the switcher while it is up).
    pub switcher: &'a [Keybind],
    /// Whether one of Skarn's dialogs is up.
    pub modal: bool,
    /// The IPC's runtime binds.
    pub runtime: &'a ClientBinds,
    /// Applications' global shortcuts.
    pub grabs: &'a ShortcutGrabs<G>,
    /// Whether the session is locked ([`crate::lock`]).
    pub locked: bool,
    /// While the session is locked, whether a lock surface has the keyboard: a key reaches the
    /// focused client only then.
    pub lock_focused: bool,
    /// Whether the focused surface inhibits keyboard shortcuts ([`crate::shortcuts_inhibit`]).
    pub inhibited: bool,
    /// Whether one of the panel's surfaces has the keyboard, and how it takes keys.
    pub shell: ShellKeys,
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
        if self.locked {
            return self.press_locked(key, true, true, suppressed);
        }
        let action = key_action(self.binds, &key.mods, key.raw_latin, key.modified);
        // While a dialog is up the switcher's chords are the dialogs' to ignore or to follow.
        let action = match (self.modal, action) {
            (true, None) => key_action(self.switcher, &key.mods, key.raw_latin, key.modified),
            (_, action) => action,
        };
        if self.modal && !action.as_ref().is_some_and(passes_modal) {
            if is_modifier(&key) {
                return None;
            }
            suppressed.push(key.keycode);
            return Some(KeyAction::Ui(key));
        }
        if self.shell != ShellKeys::None {
            return self.press_shell(key, action, suppressed);
        }
        if self.inhibited && !self.modal {
            return self.press_inhibited(key, true, suppressed);
        }
        self.press_bound(&key, action, suppressed)
    }

    /// Steps 4 to 6 for a key that presses the binding `action`, if any: the binding, else a
    /// runtime bind, else a global shortcut, else one of the switcher's chords
    /// ([`KeyFilter::switcher`]): a shell that registered Alt+Tab at run time, or an application
    /// that grabbed it, keeps it, as a `[binds]` entry would.
    fn press_bound(&self, key: &UiKey, action: Option<KeyAction>, suppressed: &mut Vec<Keycode>) -> Option<KeyAction> {
        if let Some(action) = action {
            suppressed.push(key.keycode);
            return Some(action);
        }
        if let Some(action) = self.press_runtime(key, suppressed) {
            return Some(action);
        }
        if let Some(grab) = self.grabs.match_press(&key.mods, key.raw_latin, key.modified) {
            return Some(KeyAction::ShortcutDown(key.keycode, grab));
        }
        let action = key_action(self.switcher, &key.mods, key.raw_latin, key.modified)?;
        suppressed.push(key.keycode);
        Some(action)
    }

    /// A key went down while one of the panel's surfaces has the keyboard (`action`: the binding
    /// it presses). In a text field (or the secure band) a key that types goes to the panel even
    /// when it is bound, so a plain letter always lands in the field; otherwise bindings, runtime
    /// binds and global shortcuts come first (`Super+Space` still toggles the launcher). A
    /// modifier goes on, to a target that ignores it; every other key is the panel's.
    fn press_shell(&self, key: UiKey, action: Option<KeyAction>, suppressed: &mut Vec<Keycode>) -> Option<KeyAction> {
        let typing = key.text.is_some() && !key.mods.ctrl && !key.mods.alt && !key.mods.logo;
        if typing && matches!(self.shell, ShellKeys::Text | ShellKeys::Secure) {
            suppressed.push(key.keycode);
            return Some(KeyAction::Shell(key));
        }
        if let Some(action) = self.press_bound(&key, action, suppressed) {
            return Some(action);
        }
        if is_modifier(&key) {
            return None;
        }
        suppressed.push(key.keycode);
        Some(KeyAction::Shell(key))
    }

    /// Step 6: the runtime bind `key` presses, if any. Its key is swallowed unless it is a
    /// modifier key, which must reach the client for the client's modifiers to stay right. Never
    /// while a dialog is up: the seat drops synthetic presses then, and this holds whoever calls.
    fn press_runtime(&self, key: &UiKey, suppressed: &mut Vec<Keycode>) -> Option<KeyAction> {
        if self.modal {
            return None;
        }
        let bind = self.runtime.match_press(&key.mods, key.raw_latin, key.modified)?;
        if !bind.modifier_key {
            suppressed.push(key.keycode);
        }
        Some(KeyAction::ClientBind {
            keycode: key.keycode,
            id: bind.id.clone(),
            forward: bind.modifier_key,
        })
    }

    /// A key went down while the focused surface inhibits keyboard shortcuts: a VT switch key
    /// switches (`vt`: physical input only), a bind with `when-inhibited = true` or whose action
    /// is `toggle-shortcuts-inhibit` fires, and every other key, global shortcuts' chords
    /// included, goes to the focused client. Binds that do not fire here do not hide those that
    /// do: a `when-inhibited` bind is found whatever comes before it.
    fn press_inhibited(&self, key: UiKey, vt: bool, suppressed: &mut Vec<Keycode>) -> Option<KeyAction> {
        let raw = key.modified.raw();
        if (keysyms::KEY_XF86Switch_VT_1..=keysyms::KEY_XF86Switch_VT_12).contains(&raw) {
            if !vt {
                return None;
            }
            suppressed.push(key.keycode);
            return Some(KeyAction::VtSwitch((raw - keysyms::KEY_XF86Switch_VT_1 + 1) as i32));
        }
        let bind = self
            .binds
            .iter()
            .filter(|bind| fires_inhibited(bind))
            .find(|bind| bind.matches(&key.mods, key.raw_latin, key.modified))?;
        suppressed.push(key.keycode);
        Some(fired(bind))
    }

    /// A synthetic key went down ([`InputSource::Synthetic`]): with `binds`, the bindings, runtime
    /// binds and then global shortcuts may take it as they take a physical press; without, it goes
    /// to the focused client. A key that produces an `XF86Switch_VT_n` keysym is forwarded like any other, never
    /// acted on, not even when a binding names the keysym (02 §13.2 rule 5), and the dialogs never
    /// get a synthetic press: the seat functions drop them while one is up. While shortcuts are
    /// inhibited, only the binds that fire then may take it ([`KeyFilter::press_inhibited`]).
    ///
    /// While the panel's secure band is open a synthetic press reaches nothing, not even a
    /// `when-locked` bind (02 KR-22); while another of its surfaces has the keyboard it goes to
    /// the panel, after the binds when its caller asked for them.
    pub fn press_synthetic(&self, key: UiKey, binds: bool, suppressed: &mut Vec<Keycode>) -> Option<KeyAction> {
        if self.shell == ShellKeys::Secure {
            suppressed.push(key.keycode);
            return Some(KeyAction::Swallowed);
        }
        if self.locked {
            return self.press_locked(key, false, binds, suppressed);
        }
        if self.shell != ShellKeys::None {
            let action = binds
                .then(|| key_action(self.binds, &key.mods, key.raw_latin, key.modified))
                .flatten()
                .filter(|action| !matches!(action, KeyAction::VtSwitch(_)));
            return self.press_shell(key, action, suppressed);
        }
        let raw = key.modified.raw();
        if !binds || (keysyms::KEY_XF86Switch_VT_1..=keysyms::KEY_XF86Switch_VT_12).contains(&raw) {
            return None;
        }
        if self.inhibited {
            return self.press_inhibited(key, false, suppressed);
        }
        let action = self
            .binds
            .iter()
            .find(|bind| bind.matches(&key.mods, key.raw_latin, key.modified))
            .map(fired);
        self.press_bound(&key, action, suppressed)
    }

    /// A key went down while the session is locked: a VT switch key switches (`vt`: physical
    /// input only), a bind with `when-locked = true` fires (`binds`: for a synthetic key, when its
    /// caller asked for binds), and every other key goes to the lock surface that has the
    /// keyboard ([`KeyFilter::lock_focused`]), or, while the panel's lock screen shows (its
    /// secure band, [`ShellKeys::Secure`]), a physical one to the lock screen
    /// ([`KeyAction::LockUi`]), or nowhere. Dialogs and global shortcuts get nothing.
    fn press_locked(&self, key: UiKey, vt: bool, binds: bool, suppressed: &mut Vec<Keycode>) -> Option<KeyAction> {
        let raw = key.modified.raw();
        if vt && (keysyms::KEY_XF86Switch_VT_1..=keysyms::KEY_XF86Switch_VT_12).contains(&raw) {
            suppressed.push(key.keycode);
            return Some(KeyAction::VtSwitch((raw - keysyms::KEY_XF86Switch_VT_1 + 1) as i32));
        }
        let bind = self
            .binds
            .iter()
            .filter(|bind| binds && bind.locked)
            .find(|bind| bind.matches(&key.mods, key.raw_latin, key.modified));
        if let Some(bind) = bind {
            suppressed.push(key.keycode);
            return Some(fired(bind));
        }
        if self.lock_focused {
            return None;
        }
        suppressed.push(key.keycode);
        // `vt` is set for physical keys only: a synthetic one never types into the lock screen.
        if vt && self.shell == ShellKeys::Secure {
            return Some(KeyAction::LockUi(key));
        }
        Some(KeyAction::Swallowed)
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

/// What must still hold for a held binding to repeat, besides its key staying down and no other
/// key going down: what was true when it started. The session locking (or unlocking), one of
/// Skarn's dialogs opening (or closing) and the session going to another VT all stop it, since a
/// key held across them has no release Skarn can trust (contract A2).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RepeatScope {
    /// Whether the session is locked.
    pub locked: bool,
    /// Whether one of Skarn's dialogs is up.
    pub modal: bool,
    /// Whether the session has the display (not switched to another VT).
    pub active: bool,
}

/// A binding with `repeat = true` held down.
#[derive(Clone, Debug)]
struct HeldBind {
    /// Tells this repeat's timer from those of earlier ones.
    serial: u64,
    keycode: Keycode,
    action: Action,
    /// Who pressed the key: the repeated action runs with the classes the first run had.
    source: InputSource,
    scope: RepeatScope,
    /// When it runs next.
    next: Duration,
    interval: Duration,
}

/// What a repeat's timer does when it fires ([`BindRepeat::tick`]).
#[derive(Clone, Debug, PartialEq)]
pub enum RepeatTick {
    /// Run the action again, for `source`, and fire again after the duration.
    Run(Action, InputSource, Duration),
    /// Too early (the timer fired before the repeat was due): fire again after the duration.
    Wait(Duration),
    /// The repeat is over, or is not this timer's: drop the timer.
    Stop,
}

/// Key repeat for bindings (`repeat = true`, contract A2): the one binding held down, run again
/// at the keyboard's repeat delay and then its rate. Only one repeats at a time, as a keyboard
/// repeats only the last key: another key going down, the key coming up, or a change of the
/// [`RepeatScope`] ends it. Time is the compositor's monotonic clock, given by the caller.
#[derive(Debug, Default)]
pub struct BindRepeat {
    held: Option<HeldBind>,
    /// The last repeat's serial.
    serials: u64,
}

impl BindRepeat {
    /// The binding of `action` went down at `now` on `keycode`: it repeats after `repeat`'s
    /// delay, then at its rate. The serial of the repeat and when its timer should fire first;
    /// `None` when keys do not repeat (`repeat_rate = 0`).
    pub fn start(
        &mut self,
        keycode: Keycode,
        action: Action,
        source: InputSource,
        scope: RepeatScope,
        now: Duration,
        repeat: RepeatInfo,
    ) -> Option<(u64, Duration)> {
        self.held = None;
        let interval = repeat.interval?;
        self.serials += 1;
        self.held = Some(HeldBind {
            serial: self.serials,
            keycode,
            action,
            source,
            scope,
            next: now + repeat.delay,
            interval,
        });
        Some((self.serials, repeat.delay))
    }

    /// Another key went down: the repeat ends.
    pub fn stop(&mut self) {
        self.held = None;
    }

    /// The key `keycode` came up: the repeat ends if it is its key.
    pub fn released(&mut self, keycode: Keycode) {
        if self.held.as_ref().is_some_and(|held| held.keycode == keycode) {
            self.held = None;
        }
    }

    /// Whether a binding is repeating.
    #[cfg(test)]
    pub fn is_repeating(&self) -> bool {
        self.held.is_some()
    }

    /// Repeat `serial`'s timer fired at `now`, with the seat in `scope`.
    pub fn tick(&mut self, serial: u64, now: Duration, scope: RepeatScope) -> RepeatTick {
        let Some(held) = self.held.as_mut().filter(|held| held.serial == serial) else {
            return RepeatTick::Stop;
        };
        if held.scope != scope {
            self.held = None;
            return RepeatTick::Stop;
        }
        if now < held.next {
            return RepeatTick::Wait(held.next - now);
        }
        // From now, not from when it was due: a loop that was held up does not catch up with a
        // burst of volume steps.
        held.next = now + held.interval;
        RepeatTick::Run(held.action.clone(), held.source, held.interval)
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
            // A touchpad's gestures: the applications', but for the swipes that are bound
            // ([`crate::gestures`]).
            InputEvent::GestureSwipeBegin { event } => self.on_gesture_swipe_begin::<B>(event),
            InputEvent::GestureSwipeUpdate { event } => self.on_gesture_swipe_update::<B>(event),
            InputEvent::GestureSwipeEnd { event } => self.on_gesture_swipe_end::<B>(event),
            InputEvent::GesturePinchBegin { event } => self.on_gesture_pinch_begin::<B>(event),
            InputEvent::GesturePinchUpdate { event } => self.on_gesture_pinch_update::<B>(event),
            InputEvent::GesturePinchEnd { event } => self.on_gesture_pinch_end::<B>(event),
            InputEvent::GestureHoldBegin { event } => self.on_gesture_hold_begin::<B>(event),
            InputEvent::GestureHoldEnd { event } => self.on_gesture_hold_end::<B>(event),
            // A touchscreen's fingers ([`crate::touch`]).
            InputEvent::TouchDown { event } => self.on_touch_down::<B>(event),
            InputEvent::TouchMotion { event } => self.on_touch_motion::<B>(event),
            InputEvent::TouchUp { event } => self.on_touch_up::<B>(event),
            InputEvent::TouchCancel { event } => self.on_touch_cancel::<B>(event),
            InputEvent::TouchFrame { .. } => self.touch_frame(),
            // A drawing tablet's tools ([`crate::tablet`]).
            InputEvent::TabletToolProximity { event } => self.on_tablet_proximity::<B>(event),
            InputEvent::TabletToolAxis { event } => self.on_tablet_axis::<B>(event),
            InputEvent::TabletToolTip { event } => self.on_tablet_tip::<B>(event),
            InputEvent::TabletToolButton { event } => self.on_tablet_button::<B>(event),
            // The laptop lid ([`crate::lid`]); a tablet-mode switch is nobody's yet.
            InputEvent::SwitchToggle { event } if event.switch() == Some(Switch::Lid) => {
                self.lid_switch(event.state() == SwitchState::On);
            }
            _ => {}
        }
        // What the dialogs' grabs left to do, now that the seat is free.
        if self.ui.has_commands() {
            self.ui_apply();
        }
    }

    fn on_keyboard_key<B: InputBackend>(&mut self, event: B::KeyboardKeyEvent) {
        // CLOCK_MONOTONIC as libinput gives it (when the key actually moved, which a
        // push-to-talk wants), if it does.
        let time = match Event::time(&event).micros() {
            0 => None,
            usec => Some(Duration::from_micros(usec)),
        };
        let time_msec = Event::time(&event).millis();
        self.keyboard_key(
            event.key_code(),
            event.state(),
            time_msec,
            time,
            InputSource::Physical,
            true,
        );
    }

    /// A key went down or up: `keycode` is an xkb keycode (evdev code + 8), `time_msec` the
    /// event's time for clients, `time` its CLOCK_MONOTONIC time when the producer knows it
    /// (global shortcuts are told when their key moved; `None` is now). The key passes the
    /// keyboard filter (see the [module docs](self)); `binds` matters only for a synthetic key,
    /// which reaches `[binds]` and global shortcuts only with it ([`KeyFilter::press_synthetic`]).
    pub(crate) fn keyboard_key(
        &mut self,
        keycode: Keycode,
        key_state: KeyState,
        time_msec: u32,
        time: Option<Duration>,
        source: InputSource,
        binds: bool,
    ) {
        // A virtual keyboard's keymap may be on the seat: these keys are the configured one's.
        self.synthetic_restore_keymap();
        // An input method has the keyboard only when it may ([`crate::ime`]): checked before
        // the key, so that none reaches it on the lock screen.
        self.ime_refresh();
        if source == InputSource::Physical {
            self.on_user_activity(ActivityKind::Key);
        } else if key_state == KeyState::Pressed && self.ui.is_modal() {
            trace!(?keycode, ?source, "synthetic key press dropped: a dialog is up");
            return;
        } else if key_state == KeyState::Pressed && self.panel.host.is_open(crate::panel::host::Band::Secure, None) {
            trace!(?keycode, ?source, "synthetic key press dropped: the lock screen is up");
            return;
        }
        self.deliver_key(keycode, key_state, time_msec, time, source, binds);
        self.finish_seat_input();
    }

    fn deliver_key(
        &mut self,
        keycode: Keycode,
        key_state: KeyState,
        time: u32,
        event_time: Option<Duration>,
        source: InputSource,
        binds: bool,
    ) {
        let serial = SERIAL_COUNTER.next_serial();
        let Some(keyboard) = self.seat.get_keyboard() else {
            return;
        };
        trace!(?keycode, ?key_state, ?source, "key");
        // When a global shortcut goes down or up, CLOCK_MONOTONIC as the protocol has it: the time
        // the producer gives the event, else now.
        let now = event_time.unwrap_or_else(|| Duration::from(self.clock.now()));
        if key_state == KeyState::Pressed {
            // A key a global shortcut still holds that goes down again lost its release: the
            // grab lets go of it (see `ShortcutGrabs`), so the key's next release goes where
            // this press goes.
            self.portal.grabs.release(keycode, now);
        }

        if key_state == KeyState::Released {
            // Whether the press was swallowed or went on (a modifier key), a runtime bind it
            // pressed hears of the release.
            self.ipc_client_bind_released(keycode);
        }

        let mut suppressed = std::mem::take(&mut self.suppressed_keys);
        if key_state == KeyState::Pressed {
            // A fresh press replaces an old pair whose release was lost.
            suppressed.retain(|code| *code != keycode);
        }
        // Read before the keyboard's lock is taken for the filter, on the panel's surfaces as they
        // are now.
        self.panel_ensure_layouts();
        let focus = keyboard.current_focus();
        let lock_focused = matches!(focus, Some(KeyboardFocusTarget::Lock(_)));
        let shell = self.panel.host.shell_keys(match &focus {
            Some(KeyboardFocusTarget::Shell(focus)) => Some(focus.id),
            _ => None,
        });
        // A runtime bind on a modifier key, whose key the client gets as well.
        let mut captured = None;
        let mut observed = None;
        let action = keyboard.input::<KeyAction, _>(self, keycode, key_state, serial, InputTime::from_millis(time), |state, mods, handle| {
            let key = UiKey::new(keycode, mods, &handle);
            if source == InputSource::Physical && state.ipc.chord_capture.is_some() && !state.is_locked() {
                let vt = (keysyms::KEY_XF86Switch_VT_1..=keysyms::KEY_XF86Switch_VT_12).contains(&key.modified.raw());
                if !vt {
                    captured = Some(key);
                    if key_state == KeyState::Pressed {
                        if !suppressed.contains(&keycode) { suppressed.push(keycode); }
                        return FilterResult::Intercept(KeyAction::Swallowed);
                    }
                }
            }
            let filter = KeyFilter {
                binds: &state.binds,
                switcher: &state.switcher_binds,
                modal: state.ui.is_modal(),
                runtime: &state.ipc.client_binds,
                grabs: &state.portal.grabs,
                locked: state.is_locked(),
                lock_focused,
                inhibited: state.shortcuts_inhibited(),
                shell,
            };
            let action = match (key_state, source) {
                (KeyState::Pressed, InputSource::Physical) => {
                    filter.press(UiKey::new(keycode, mods, &handle), &mut suppressed)
                }
                (KeyState::Pressed, InputSource::Synthetic(_)) => {
                    filter.press_synthetic(UiKey::new(keycode, mods, &handle), binds, &mut suppressed)
                }
                (KeyState::Released, _) => filter.release(keycode, &mut suppressed),
            };
            match action {
                Some(action @ KeyAction::ClientBind { forward: true, .. }) => {
                    observed = Some(action);
                    FilterResult::Forward
                }
                // A tap's modifier reaches the client like any modifier: it must know it is held.
                Some(action @ KeyAction::TapBind(_)) => {
                    suppressed.retain(|code| *code != keycode);
                    observed = Some(action);
                    FilterResult::Forward
                }
                Some(action) => FilterResult::Intercept(action),
                None => FilterResult::Forward,
            }
        });
        let action = action.or(observed);
        self.suppressed_keys = suppressed;
        if let Some(key) = captured { self.capture_chord_key(&key, key_state); }
        let held = self.release_binds.iter().position(|(code, _, owner, _)| *code == keycode && *owner == source)
            .map(|index| self.release_binds.remove(index));
        // A tap runs when its own key comes up; any other key going down meanwhile makes it a
        // modifier of a chord (Super+1) instead.
        match key_state {
            KeyState::Pressed => {
                if self.tap_bind.as_ref().is_some_and(|(code, ..)| *code != keycode) {
                    self.tap_bind = None;
                }
            }
            KeyState::Released => {
                if let Some((_, action, owner, scope)) =
                    self.tap_bind.take_if(|(code, _, owner, _)| *code == keycode && *owner == source)
                {
                    if scope == self.repeat_scope() { self.run_bind(&action, owner); }
                }
            }
        }
        if key_state == KeyState::Released {
            if let Some((_, action, owner, scope)) = held {
                if scope == self.repeat_scope() { self.run_bind(&action, owner); }
            }
        }
        // A repeating binding stops when another key goes down or its own comes up.
        match key_state {
            KeyState::Pressed => self.bind_repeat.stop(),
            KeyState::Released => self.bind_repeat.released(keycode),
        }

        match action {
            Some(KeyAction::ReleaseBind(action)) => self.release_binds.push((keycode, action, source, self.repeat_scope())),
            Some(KeyAction::TapBind(action)) => self.tap_bind = Some((keycode, action, source, self.repeat_scope())),
            Some(KeyAction::Bind(action)) => self.run_bind(&action, source),
            // The switcher's chords step it while it is up (`passes_modal`): the first one opens it,
            // and the repeat that walks the windows while Tab is held is armed once it is.
            Some(KeyAction::RepeatBind(action @ Action::SwitchWindow { .. })) => {
                self.run_bind(&action, source);
                self.start_bind_repeat(keycode, action, source);
            }
            Some(KeyAction::RepeatBind(action)) => {
                // Armed first, with the seat as it was when the key went down: an action that
                // locks the session or opens a dialog ends its own repeat.
                self.start_bind_repeat(keycode, action.clone(), source);
                self.run_bind(&action, source);
            }
            Some(KeyAction::VtSwitch(vt)) => self.switch_vt(vt),
            Some(KeyAction::Ui(key)) => self.ui_key(key),
            Some(KeyAction::Release(keycode)) => {
                self.ui_key_released(keycode);
                self.panel_key_released(keycode);
                self.panel_lock_key_released(keycode);
            }
            Some(KeyAction::Shell(key)) => self.panel_key(key),
            Some(KeyAction::LockUi(key)) => self.panel_lock_key(key),
            Some(KeyAction::ShortcutDown(keycode, grab)) => self.portal.grabs.press(keycode, grab, now),
            Some(KeyAction::ShortcutUp(keycode)) => {
                self.portal.grabs.release(keycode, now);
            }
            Some(KeyAction::ClientBind { keycode, id, .. }) => self.ipc_client_bind_pressed(keycode, &id),
            Some(KeyAction::Swallowed) | None => {}
        }
    }

    /// Runs the action of a binding pressed from `source`. A bind on nothing focused is normal, so
    /// its errors are only for debugging. A synthetic key's bind runs with its IPC connection's
    /// classes, not a bind's (`ActionOrigin::SyntheticBind`).
    pub(crate) fn run_bind(&mut self, action: &Action, source: InputSource) {
        let ctx = self.bind_context(source);
        if let ActionStart::Done(Err(err)) = self.run_action(action, &ctx) {
            debug!(action = action.name(), origin = %ctx.origin, "key binding: {err}");
        }
    }

    /// What a binding's repeat must keep ([`RepeatScope`]).
    fn repeat_scope(&self) -> RepeatScope {
        RepeatScope {
            locked: self.is_locked(),
            modal: self.ui.is_modal(),
            active: self.backend.is_active(),
        }
    }

    /// The `repeat = true` binding of `action` went down on `keycode`: a timer runs it again at
    /// the keyboard's repeat delay (`[general] repeat_delay`), then at its rate (`repeat_rate`),
    /// until [`BindRepeat`] says the repeat is over.
    fn start_bind_repeat(&mut self, keycode: Keycode, action: Action, source: InputSource) {
        let general = &self.config.general;
        let repeat = RepeatInfo::new(general.repeat_delay, general.repeat_rate);
        let scope = self.repeat_scope();
        let now = self.clock.now().into();
        let Some((serial, after)) = self.bind_repeat.start(keycode, action, source, scope, now, repeat) else {
            return;
        };
        let inserted = self
            .handle
            .insert_source(Timer::from_duration(after), move |_, _, state| {
                state.bind_repeat_tick(serial)
            });
        if let Err(err) = inserted {
            warn!("a binding with repeat = true does not repeat: {}", err.error);
        }
    }

    /// Repeat `serial`'s timer fired.
    fn bind_repeat_tick(&mut self, serial: u64) -> TimeoutAction {
        let scope = self.repeat_scope();
        match self.bind_repeat.tick(serial, self.clock.now().into(), scope) {
            RepeatTick::Run(action, source, next) => {
                trace!(action = action.name(), "binding repeated");
                self.run_bind(&action, source);
                self.finish_seat_input();
                TimeoutAction::ToDuration(next)
            }
            RepeatTick::Wait(after) => TimeoutAction::ToDuration(after),
            RepeatTick::Stop => TimeoutAction::Drop,
        }
    }

    /// What has the keyboard focus. Unlike asking the keyboard, safe while Smithay reports a
    /// focus change ([`Skarn::keyboard_busy`]): it answers with the focus being set.
    pub fn keyboard_focus(&self) -> Option<KeyboardFocusTarget> {
        match &self.keyboard_focus_in_flight {
            Some(focus) => focus.clone(),
            None => self.seat.get_keyboard().and_then(|keyboard| keyboard.current_focus()),
        }
    }

    /// Whether Smithay is reporting a keyboard focus change (`SeatHandler::focus_changed`, with
    /// the keyboard's lock held). Whatever runs from that report must not ask the keyboard
    /// anything, which would wait for the lock forever: it reads [`Skarn::keyboard_focus`], and
    /// moves the focus only once the report is over ([`Skarn::defer_while_keyboard_busy`]).
    pub fn keyboard_busy(&self) -> bool {
        self.keyboard_focus_in_flight.is_some()
    }

    /// Runs `f` when the main loop is idle if the keyboard is busy ([`Skarn::keyboard_busy`]),
    /// and says so; `false` (and `f` dropped) otherwise, for the caller to go on at once.
    pub fn defer_while_keyboard_busy(&mut self, f: impl FnOnce(&mut Skarn) + 'static) -> bool {
        if !self.keyboard_busy() {
            return false;
        }
        self.handle.insert_idle(f);
        true
    }

    /// The window holding the keyboard focus (a popup counts for its parent window).
    pub fn focused_window(&self) -> Option<Window> {
        match self.keyboard_focus()? {
            KeyboardFocusTarget::Window(window) => Some(window),
            KeyboardFocusTarget::Popup(popup) => self.window_for_surface_tree(popup.wl_surface()),
            KeyboardFocusTarget::Layer(_) | KeyboardFocusTarget::Lock(_) | KeyboardFocusTarget::Shell(_) => None,
        }
    }

    fn on_pointer_motion<B: InputBackend>(&mut self, event: B::PointerMotionEvent) {
        self.pointer_motion_relative(
            event.delta(),
            event.delta_unaccel(),
            event.time().micros(),
            InputSource::Physical,
        );
    }

    /// The pointer moved by `delta` (`delta_unaccel` before acceleration, for relative-pointer
    /// clients) at `time_usec`: clamped to the outputs, and held by a client's pointer lock or
    /// confinement.
    pub(crate) fn pointer_motion_relative(
        &mut self,
        delta: Point<f64, Logical>,
        delta_unaccel: Point<f64, Logical>,
        time_usec: u64,
        source: InputSource,
    ) {
        if !self.pointer_input_allowed(source, ActivityKind::Pointer) {
            return;
        }
        self.pointer_taken_back();
        self.panel_before_pointer(source);
        self.deliver_motion_relative(delta, delta_unaccel, time_usec);
        self.finish_seat_input();
    }

    fn deliver_motion_relative(&mut self, delta: Point<f64, Logical>, delta_unaccel: Point<f64, Logical>, utime: u64) {
        crate::backend::pacing::count_pointer_motion();
        let serial = SERIAL_COUNTER.next_serial();
        let pointer = self.pointer.clone();
        let old_location = pointer.current_location();
        let mut location = old_location;

        let under = self.pointer_focus_under(location);
        pointer.relative_motion(
            self,
            under,
            &RelativeMotionEvent {
                delta,
                delta_unaccel,
                time: InputTime::from_micros(utime),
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
        let wanted = self.clamp_to_outputs(old_location + delta);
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
        let under = self.pointer_focus_under(location);
        let over_surface = under.is_some();
        let focus_surface = under.as_ref().map(|(surface, _)| surface.clone());
        pointer.motion(
            self,
            under,
            &MotionEvent {
                location,
                serial,
                time: InputTime::from_micros(utime),
            },
        );
        pointer.frame(self);
        if let Some(surface) = focus_surface {
            self.activate_pointer_constraint(&surface, location);
        }
        self.update_decoration_hover(location, over_surface);
        self.panel_pointer_moved(location);
        // Crossing onto another output makes it the focused output (01 W10).
        self.workspace_pointer_moved();
        self.focus_follows_mouse();
        self.schedule_repaint_all();
    }

    fn on_pointer_motion_absolute<B: InputBackend>(&mut self, event: B::PointerMotionAbsoluteEvent) {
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
        let location = (event.x_transformed(max_x), event.y_transformed(max_y)).into();
        // A locked pointer stays where it is; libinput has nothing to be told.
        let _ = self.pointer_motion_absolute(location, event.time().millis(), InputSource::Physical);
    }

    /// An absolute device put the pointer at `location` (global logical coordinates, as the
    /// device's range maps onto the outputs), clamped to the outputs as relative motion is.
    /// `Err` when a client's pointer lock holds the pointer, which absolute devices cannot move
    /// either.
    pub(crate) fn pointer_motion_absolute(
        &mut self,
        location: Point<f64, Logical>,
        time_msec: u32,
        source: InputSource,
    ) -> Result<(), PointerLocked> {
        if !self.pointer_input_allowed(source, ActivityKind::Pointer) {
            return Ok(());
        }
        self.pointer_taken_back();
        self.panel_before_pointer(source);
        let location = self.clamp_to_outputs(location);
        let moved = self.move_pointer_to(location, time_msec);
        self.finish_seat_input();
        moved
    }

    /// Moves the pointer to `location` (global logical coordinates) exactly: a warp, for the test
    /// control socket and the IPC. Only a position outside every output moves, to the nearest
    /// point on one ([`Skarn::clamp_to_layout`]); unlike [`Skarn::pointer_motion_absolute`] no
    /// device range is mapped over the outputs side by side, so a warp lands where it is asked to
    /// whatever the layout. A client's pointer lock holds the pointer here too.
    pub(crate) fn pointer_motion_to(&mut self, location: Point<f64, Logical>, time_msec: u32, source: InputSource) {
        if !self.pointer_input_allowed(source, ActivityKind::Pointer) {
            return;
        }
        self.pointer_taken_back();
        self.panel_before_pointer(source);
        let location = self.clamp_to_layout(location);
        if self.move_pointer_to(location, time_msec).is_err() {
            debug!(?location, "warp ignored: a client holds the pointer locked");
        }
        self.finish_seat_input();
    }

    /// Moves the pointer to `location`, already clamped: the pointer focus follows, a client's
    /// constraint is activated when the pointer enters its region, the decorations' hover
    /// updates.
    pub(crate) fn move_pointer_to(&mut self, location: Point<f64, Logical>, time: u32) -> Result<(), PointerLocked> {
        crate::backend::pacing::count_pointer_motion();
        let serial = SERIAL_COUNTER.next_serial();
        let pointer = self.pointer.clone();
        if self.active_pointer_constraint().map(|constraint| constraint.locked).unwrap_or(false) {
            return Err(PointerLocked);
        }
        let under = self.pointer_focus_under(location);
        let over_surface = under.is_some();
        let focus_surface = under.as_ref().map(|(surface, _)| surface.clone());
        pointer.motion(self, under, &MotionEvent { location, serial, time: InputTime::from_millis(time) });
        pointer.frame(self);
        if let Some(surface) = focus_surface {
            self.activate_pointer_constraint(&surface, location);
        }
        self.update_decoration_hover(location, over_surface);
        self.panel_pointer_moved(location);
        self.workspace_pointer_moved();
        self.focus_follows_mouse();
        self.schedule_repaint_all();
        Ok(())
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

    /// A right press on a titlebar: focuses its window and opens the window menu at the pointer
    /// ([`crate::panel::window_menu`]). Borders and buttons keep their right click to themselves.
    fn pointer_decoration_menu(&mut self, location: Point<f64, Logical>, serial: Serial) {
        if self.pointer.is_grabbed() {
            return;
        }
        let Some((window, DecorationHit::Titlebar)) = self.decoration_under(location) else {
            return;
        };
        self.last_titlebar_click = None;
        self.focus_window(&window, serial);
        if !self.panel_window_menu(&window, location) {
            debug!("no window menu without the panel");
        }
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
                    self.anim_close_requested(&window);
                    crate::window::send_close(&window);
                }
            }
        }
        self.schedule_repaint_all();
    }

    fn on_pointer_button<B: InputBackend>(&mut self, event: B::PointerButtonEvent) {
        self.pointer_taken_back();
        self.pointer_button(
            event.button_code(),
            event.state(),
            event.time().millis(),
            InputSource::Physical,
        );
    }

    /// A pointer button (a Linux input code, `BTN_LEFT` …) went down or up where the pointer is:
    /// a physical press that is a pointer bind's starts its grab ([`crate::pointer_binds`]),
    /// otherwise a press focuses and raises what is under it, a left press on a decoration starts
    /// what the part does, and the client under the pointer gets the event.
    pub(crate) fn pointer_button(&mut self, button: u32, state: ButtonState, time_msec: u32, source: InputSource) {
        let deliver = match state {
            // A synthetic release is always delivered (see the module docs).
            ButtonState::Released if source.is_synthetic() => true,
            _ => self.pointer_input_allowed(source, ActivityKind::Pointer),
        };
        if !deliver {
            return;
        }
        // A button pressed while a tap's modifier is held (Super+drag) makes it a chord.
        if state == ButtonState::Pressed {
            self.tap_bind = None;
        }
        if source == InputSource::Physical && self.capture_chord_button(button, state) {
            self.finish_seat_input();
            return;
        }
        // A pointer bind (`Super` + drag) takes a physical press before the focus-on-click.
        if source == InputSource::Physical && self.pointer_bind_press(button, state, time_msec) {
            self.finish_seat_input();
            return;
        }
        // Then the panel's surfaces, which no client sees (the light popup grab, 02 §9.4).
        self.panel_before_pointer(source);
        if self.panel_button(button, state, source) {
            self.finish_seat_input();
            return;
        }
        self.deliver_button(button, state, time_msec);
        self.finish_seat_input();
    }

    fn deliver_button(&mut self, button: u32, state: ButtonState, time: u32) {
        let serial = SERIAL_COUNTER.next_serial();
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
                Some(PointerTarget::Shell(hit)) => format!("panel surface {hit:?}"),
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
            if button == BTN_RIGHT {
                self.pointer_decoration_menu(location, serial);
            }
        }
        let pointer = self.pointer.clone();
        pointer.button(
            self,
            &ButtonEvent {
                button,
                state,
                serial,
                time: InputTime::from_millis(time),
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
    pub(crate) fn update_keyboard_focus(&mut self, location: Point<f64, Logical>, serial: Serial) {
        let Some(keyboard) = self.seat.get_keyboard() else {
            return;
        };
        // While the session is locked a click only moves the keyboard between lock surfaces.
        if self.is_locked() {
            self.lock_click(location);
            return;
        }
        // (A menu's grab, not an input method's, which holds the keyboard for as long as a
        // text field is active: [`crate::ime`].)
        if self.pointer.is_grabbed() || self.keyboard_held() {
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
            // The panel's wallpaper is the bare desktop (its other surfaces took the press).
            Some(PointerTarget::Shell(_)) | None => None,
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
                // The output clicked is the focused output (01 §3.10).
                self.workspace_background_clicked(location);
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
        // A wheel binding's (`Super+WheelUp`, [`crate::gestures`]): Skarn's, and no client's.
        if self.wheel_bind_turn(
            (horizontal_amount, horizontal_v120),
            (vertical_amount, vertical_v120),
            Event::time(&event).millis(),
        ) {
            return;
        }
        // The device's `scroll_factor` ([`crate::config::devices`]).
        let factor = self.scroll_factor(&smithay::backend::input::Device::name(&event.device()));
        let (horizontal_amount, horizontal_v120) =
            crate::config::devices::scaled_scroll(horizontal_amount, horizontal_v120, factor);
        let (vertical_amount, vertical_v120) =
            crate::config::devices::scaled_scroll(vertical_amount, vertical_v120, factor);

        let mut frame = AxisFrame::new(event.time()).source(event.source());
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
        self.pointer_axis(frame, InputSource::Physical);
    }

    /// A scroll (`frame`: amounts, discrete steps, stops and the axis source) for the client
    /// under the pointer.
    pub(crate) fn pointer_axis(&mut self, frame: AxisFrame, source: InputSource) {
        if !self.pointer_input_allowed(source, ActivityKind::Pointer) {
            return;
        }
        self.panel_before_pointer(source);
        if self.panel_axis(&frame, source) {
            self.finish_seat_input();
            return;
        }
        let pointer = self.pointer.clone();
        pointer.axis(self, frame);
        pointer.frame(self);
        self.finish_seat_input();
    }

    /// Whether pointer input from `source` goes on to the seat, and for physical input the user
    /// activity it is ([`Skarn::on_user_activity`]). A synthetic press, motion or scroll is
    /// dropped while one of Skarn's dialogs is up (see the [module docs](self)).
    pub(crate) fn pointer_input_allowed(&mut self, source: InputSource, kind: ActivityKind) -> bool {
        match source {
            InputSource::Physical => {
                self.on_user_activity(kind);
                true
            }
            InputSource::Synthetic(_) if self.ui.is_modal() => {
                trace!(?source, "synthetic pointer input dropped: a dialog is up");
                false
            }
            InputSource::Synthetic(_) => true,
        }
    }

    /// What every seat function ends with: what the dialogs' grabs left to do, now that the seat
    /// is free.
    pub(crate) fn finish_seat_input(&mut self) {
        if self.ui.has_commands() {
            self.ui_apply();
        }
        // A panel surface that asked for the keyboard, or gave it back, gets its way now.
        self.panel_focus_refresh();
    }

    /// Clamps a position to the outputs whatever their layout: a position on an output is kept
    /// as it is, any other goes to the nearest point on an output (the last pixel inside the far
    /// edges, which Smithay's rectangles leave out). [`Skarn::clamp_to_outputs`] keeps the side
    /// by side model relative motion has always had.
    pub fn clamp_to_layout(&self, pos: Point<f64, Logical>) -> Point<f64, Logical> {
        let geometries = self
            .space
            .outputs()
            .filter_map(|output| self.space.output_geometry(output))
            .map(|geometry| geometry.to_f64());
        let mut nearest: Option<(f64, Point<f64, Logical>)> = None;
        for geometry in geometries {
            let (left, top) = (geometry.loc.x, geometry.loc.y);
            let right = (left + geometry.size.w - 1.0).max(left);
            let bottom = (top + geometry.size.h - 1.0).max(top);
            if geometry.contains(pos) {
                return pos;
            }
            let point: Point<f64, Logical> = (pos.x.clamp(left, right), pos.y.clamp(top, bottom)).into();
            let distance = (point.x - pos.x).powi(2) + (point.y - pos.y).powi(2);
            if nearest.map_or(true, |(best, _)| distance < best) {
                nearest = Some((distance, point));
            }
        }
        nearest.map_or(pos, |(_, point)| point)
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

    /// No runtime binds.
    static NO_RUNTIME: ClientBinds = ClientBinds::new();

    fn filter<'a>(binds: &'a [Keybind], grabs: &'a ShortcutGrabs<Grab>, modal: bool) -> KeyFilter<'a, Grab> {
        KeyFilter {
            binds,
            switcher: &[],
            modal,
            runtime: &NO_RUNTIME,
            grabs,
            locked: false,
            lock_focused: false,
            inhibited: false,
            shell: ShellKeys::None,
        }
    }

    /// The key `keycode`, read as `raw` without modifiers and as `modified` with `mods` held.
    fn key(keycode: u32, mods: ModifiersState, raw: Keysym, modified: Keysym) -> UiKey {
        UiKey {
            keycode: Keycode::new(keycode),
            modified,
            raw_latin: Some(raw),
            text: None,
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
    fn while_locked_only_vt_switches_and_when_locked_binds_are_intercepted() {
        let spawn = Action::spawn(Command::Shell("kitty".into()));
        let mute = Action::spawn(Command::Shell("wpctl set-mute @DEFAULT_AUDIO_SINK@ toggle".into()));
        let mut locked_mute = parse_keybind("Super+M", mute.clone()).unwrap();
        locked_mute.locked = true;
        let binds = vec![
            parse_keybind("Super+Return", spawn).unwrap(),
            parse_keybind("Super+Shift+E", Action::EXIT).unwrap(),
            locked_mute,
        ];
        let grabs = grabs(&["Ctrl+Alt+r"]);
        let vt = key(KEY_F2, ctrl_alt(), Keysym::F2, Keysym::XF86_Switch_VT_2);
        let terminal = key(KEY_RETURN, mods(true, false), Keysym::Return, Keysym::Return);
        let exit = key(KEY_E, mods(true, true), Keysym::e, Keysym::E);
        let record = key(KEY_R, ctrl_alt(), Keysym::r, Keysym::r);
        let typed = key(KEY_A, ModifiersState::default(), Keysym::a, Keysym::a);
        const KEY_M: u32 = 58;
        let muted = key(KEY_M, mods(true, false), Keysym::m, Keysym::m);

        // A lock surface has the keyboard: it gets every key but VT switches and when-locked
        // binds, a dialog's (`modal`) and global shortcuts' keys included.
        for modal in [false, true] {
            let locked = KeyFilter {
                binds: &binds,
                switcher: &[],
                modal,
                runtime: &NO_RUNTIME,
                grabs: &grabs,
                locked: true,
                lock_focused: true,
                inhibited: false,
                shell: ShellKeys::None,
            };
            let mut suppressed = Vec::new();
            assert_eq!(locked.press(vt, &mut suppressed), Some(KeyAction::VtSwitch(2)));
            assert_eq!(
                locked.press(muted, &mut suppressed),
                Some(KeyAction::Bind(mute.clone()))
            );
            for key in [terminal, exit, record, typed] {
                assert_eq!(locked.press(key, &mut suppressed), None, "{:?}", key.modified);
            }
            assert_eq!(suppressed, [KEY_F2, KEY_M].map(Keycode::new));
            // Releases go where their presses went.
            assert_eq!(
                locked.release(Keycode::new(KEY_M), &mut suppressed),
                Some(KeyAction::Release(Keycode::new(KEY_M)))
            );
            assert_eq!(locked.release(Keycode::new(KEY_A), &mut suppressed), None);

            // A synthetic key never switches VTs, and reaches when-locked binds only with binds.
            let mut suppressed = Vec::new();
            assert_eq!(locked.press_synthetic(vt, true, &mut suppressed), None);
            assert_eq!(locked.press_synthetic(muted, false, &mut suppressed), None);
            assert_eq!(
                locked.press_synthetic(muted, true, &mut suppressed),
                Some(KeyAction::Bind(mute.clone()))
            );
            assert_eq!(locked.press_synthetic(exit, true, &mut suppressed), None);
        }

        // No lock surface has the keyboard (none mapped yet, or the locker died): keys go
        // nowhere, and their releases neither.
        let nowhere = KeyFilter {
            binds: &binds,
            switcher: &[],
            modal: false,
            runtime: &NO_RUNTIME,
            grabs: &grabs,
            locked: true,
            lock_focused: false,
            inhibited: false,
            shell: ShellKeys::None,
        };
        let mut suppressed = Vec::new();
        assert_eq!(nowhere.press(vt, &mut suppressed), Some(KeyAction::VtSwitch(2)));
        assert_eq!(nowhere.press(typed, &mut suppressed), Some(KeyAction::Swallowed));
        assert_eq!(nowhere.press(exit, &mut suppressed), Some(KeyAction::Swallowed));
        assert_eq!(
            nowhere.release(Keycode::new(KEY_A), &mut suppressed),
            Some(KeyAction::Release(Keycode::new(KEY_A)))
        );
    }

    #[test]
    fn while_shortcuts_are_inhibited_only_vt_switches_when_inhibited_binds_and_the_toggle_fire() {
        const KEY_M: u32 = 58;
        const KEY_ESCAPE: u32 = 9;
        let spawn = Action::spawn(Command::Shell("kitty".into()));
        let mute = Action::spawn(Command::Shell("wpctl set-mute @DEFAULT_AUDIO_SINK@ toggle".into()));
        let mut inhibited_mute = parse_keybind("Super+M", mute.clone()).unwrap();
        inhibited_mute.inhibited = true;
        let toggle = Action::ToggleShortcutsInhibit {};
        let binds = vec![
            parse_keybind("Super+Return", spawn.clone()).unwrap(),
            parse_keybind("Super+Shift+E", Action::EXIT).unwrap(),
            // An ordinary bind on the chord comes first: it does not hide the when-inhibited one.
            parse_keybind("Super+M", Action::ToggleMaximize {}).unwrap(),
            inhibited_mute,
            // Not flagged: the toggle fires all the same.
            parse_keybind("Super+Escape", toggle.clone()).unwrap(),
        ];
        let grabs = grabs(&["Ctrl+Alt+r"]);
        let vt = key(KEY_F2, ctrl_alt(), Keysym::F2, Keysym::XF86_Switch_VT_2);
        let terminal = key(KEY_RETURN, mods(true, false), Keysym::Return, Keysym::Return);
        let exit = key(KEY_E, mods(true, true), Keysym::e, Keysym::E);
        let record = key(KEY_R, ctrl_alt(), Keysym::r, Keysym::r);
        let typed = key(KEY_A, ModifiersState::default(), Keysym::a, Keysym::a);
        let muted = key(KEY_M, mods(true, false), Keysym::m, Keysym::m);
        let escape = key(KEY_ESCAPE, mods(true, false), Keysym::Escape, Keysym::Escape);

        let inhibited = KeyFilter {
            inhibited: true,
            ..filter(&binds, &grabs, false)
        };
        let mut suppressed = Vec::new();
        assert_eq!(inhibited.press(vt, &mut suppressed), Some(KeyAction::VtSwitch(2)));
        assert_eq!(
            inhibited.press(muted, &mut suppressed),
            Some(KeyAction::Bind(mute.clone()))
        );
        assert_eq!(
            inhibited.press(escape, &mut suppressed),
            Some(KeyAction::Bind(toggle.clone()))
        );
        // Everything else is the client's: binds, global shortcuts, typing.
        for key in [terminal, exit, record, typed] {
            assert_eq!(inhibited.press(key, &mut suppressed), None, "{:?}", key.modified);
        }
        assert_eq!(suppressed, [KEY_F2, KEY_M, KEY_ESCAPE].map(Keycode::new));
        // Releases go where their presses went.
        assert_eq!(
            inhibited.release(Keycode::new(KEY_M), &mut suppressed),
            Some(KeyAction::Release(Keycode::new(KEY_M)))
        );
        assert_eq!(inhibited.release(Keycode::new(KEY_E), &mut suppressed), None);
        assert_eq!(inhibited.release(Keycode::new(KEY_R), &mut suppressed), None);

        // Not inhibited, the first bind on the chord wins as always.
        let mut suppressed = Vec::new();
        let normal = filter(&binds, &grabs, false);
        assert_eq!(
            normal.press(muted, &mut suppressed),
            Some(KeyAction::Bind(Action::ToggleMaximize {}))
        );
        assert_eq!(normal.press(terminal, &mut suppressed), Some(KeyAction::Bind(spawn)));

        // A synthetic key with binds: when-inhibited binds and the toggle, never a VT switch.
        let mut suppressed = Vec::new();
        assert_eq!(inhibited.press_synthetic(vt, true, &mut suppressed), None);
        assert_eq!(inhibited.press_synthetic(exit, true, &mut suppressed), None);
        assert_eq!(inhibited.press_synthetic(record, true, &mut suppressed), None);
        assert_eq!(
            inhibited.press_synthetic(muted, true, &mut suppressed),
            Some(KeyAction::Bind(mute))
        );
        assert_eq!(inhibited.press_synthetic(escape, false, &mut suppressed), None);
        assert_eq!(
            inhibited.press_synthetic(escape, true, &mut suppressed),
            Some(KeyAction::Bind(toggle))
        );

        // A dialog comes first: it takes the keys, and exit still passes it.
        let mut suppressed = Vec::new();
        let modal = KeyFilter {
            inhibited: true,
            ..filter(&binds, &grabs, true)
        };
        assert_eq!(modal.press(exit, &mut suppressed), Some(KeyAction::Bind(Action::EXIT)));
        assert_eq!(modal.press(typed, &mut suppressed), Some(KeyAction::Ui(typed)));

        // Locked, inhibition is irrelevant: the lock decides.
        let locked = KeyFilter {
            inhibited: true,
            locked: true,
            lock_focused: true,
            ..filter(&binds, &grabs, false)
        };
        let mut suppressed = Vec::new();
        assert_eq!(locked.press(muted, &mut suppressed), None, "not when-locked");
        assert_eq!(locked.press(escape, &mut suppressed), None);
    }

    #[test]
    fn a_bind_with_repeat_is_reported_as_repeating() {
        const KEY_VOLUME_UP: u32 = 123;
        let volume = Action::spawn(Command::Shell("wpctl set-volume @DEFAULT_AUDIO_SINK@ 5%+".into()));
        let mut repeating = parse_keybind("XF86AudioRaiseVolume", volume.clone()).unwrap();
        repeating.repeat = true;
        repeating.locked = true;
        repeating.inhibited = true;
        let binds = vec![repeating];
        let grabs = grabs(&[]);
        let press = key(
            KEY_VOLUME_UP,
            ModifiersState::default(),
            Keysym::XF86_AudioRaiseVolume,
            Keysym::XF86_AudioRaiseVolume,
        );
        let repeat = Some(KeyAction::RepeatBind(volume));
        let mut suppressed = Vec::new();
        assert_eq!(filter(&binds, &grabs, false).press(press, &mut suppressed), repeat);
        let inhibited = KeyFilter {
            inhibited: true,
            ..filter(&binds, &grabs, false)
        };
        assert_eq!(inhibited.press(press, &mut suppressed), repeat);
        assert_eq!(inhibited.press_synthetic(press, true, &mut suppressed), repeat);
        let locked = KeyFilter {
            locked: true,
            lock_focused: true,
            ..filter(&binds, &grabs, false)
        };
        assert_eq!(locked.press(press, &mut suppressed), repeat);
        assert_eq!(suppressed.len(), 4, "every release is swallowed");
    }

    /// The seat as a repeat starts in: unlocked, no dialog, on the display.
    const SCOPE: RepeatScope = RepeatScope {
        locked: false,
        modal: false,
        active: true,
    };

    /// Drives repeat `serial`'s timer as the event loop would, on a fake clock from `from` to
    /// `until` milliseconds, with the seat in `scope(now)`: when the action ran, in milliseconds,
    /// and whether the timer was dropped.
    fn drive(
        repeat: &mut BindRepeat,
        serial: u64,
        first: Duration,
        from: u64,
        until: u64,
        scope: impl Fn(u64) -> RepeatScope,
    ) -> (Vec<u64>, bool) {
        let mut runs = Vec::new();
        let mut at = Duration::from_millis(from) + first;
        while at <= Duration::from_millis(until) {
            let now = at.as_millis() as u64;
            match repeat.tick(serial, at, scope(now)) {
                RepeatTick::Run(_, _, next) => {
                    runs.push(now);
                    at += next;
                }
                RepeatTick::Wait(after) => at += after,
                RepeatTick::Stop => return (runs, true),
            }
        }
        (runs, false)
    }

    #[test]
    fn a_held_repeat_bind_runs_at_the_delay_then_at_the_rate_until_something_stops_it() {
        const KEY_VOLUME_UP: u32 = 123;
        let volume = Action::spawn(Command::Shell("wpctl set-volume @DEFAULT_AUDIO_SINK@ 5%+".into()));
        let code = Keycode::new(KEY_VOLUME_UP);
        // `repeat_delay = 600`, `repeat_rate = 25`: after 600 ms, then every 40 ms.
        let info = RepeatInfo::new(600, 25);
        let start = |repeat: &mut BindRepeat, at: u64| {
            let now = Duration::from_millis(at);
            repeat
                .start(code, volume.clone(), InputSource::Physical, SCOPE, now, info)
                .expect("keys repeat")
        };

        // Held until 800 ms, then released.
        let mut repeat = BindRepeat::default();
        let (serial, first) = start(&mut repeat, 0);
        assert_eq!(first, Duration::from_millis(600));
        let (runs, dropped) = drive(&mut repeat, serial, first, 0, 800, |_| SCOPE);
        assert_eq!(runs, [600, 640, 680, 720, 760, 800]);
        assert!(!dropped);
        match repeat.tick(serial, Duration::from_millis(810), SCOPE) {
            RepeatTick::Wait(after) => assert_eq!(after, Duration::from_millis(30)),
            other => panic!("a timer that fires early waits, not {other:?}"),
        }
        // Another key's release changes nothing; its own ends it.
        repeat.released(Keycode::new(KEY_A));
        assert!(repeat.is_repeating());
        repeat.released(code);
        assert!(!repeat.is_repeating());
        assert_eq!(repeat.tick(serial, Duration::from_millis(840), SCOPE), RepeatTick::Stop);

        // Another key goes down 700 ms after the press.
        let (serial, first) = start(&mut repeat, 1000);
        let (runs, _) = drive(&mut repeat, serial, first, 1000, 1700, |_| SCOPE);
        assert_eq!(runs, [1600, 1640, 1680]);
        repeat.stop();
        assert_eq!(
            repeat.tick(serial, Duration::from_millis(1720), SCOPE),
            RepeatTick::Stop
        );

        // 650 ms after the press the session locks, a dialog opens, or the session goes to
        // another VT.
        for (at, change) in [
            (2000, RepeatScope { locked: true, ..SCOPE }),
            (3000, RepeatScope { modal: true, ..SCOPE }),
            (4000, RepeatScope { active: false, ..SCOPE }),
        ] {
            let (serial, first) = start(&mut repeat, at);
            let changed = at + 650;
            let scope = |now: u64| if now < changed { SCOPE } else { change };
            let (runs, dropped) = drive(&mut repeat, serial, first, at, at + 2000, scope);
            assert_eq!(runs, [at + 600, at + 640], "{change:?}");
            assert!(dropped, "{change:?}");
            assert!(!repeat.is_repeating());
        }

        // A new press starts a new repeat: the old timer is no longer its.
        let (old, _) = start(&mut repeat, 7000);
        let (serial, _) = start(&mut repeat, 7100);
        assert_eq!(repeat.tick(old, Duration::from_millis(7600), SCOPE), RepeatTick::Stop);
        assert!(matches!(
            repeat.tick(serial, Duration::from_millis(7700), SCOPE),
            RepeatTick::Run(_, InputSource::Physical, _)
        ));

        // `repeat_rate = 0`: keys do not repeat.
        let now = Duration::ZERO;
        let none = RepeatInfo::new(600, 0);
        assert_eq!(
            repeat.start(code, volume.clone(), InputSource::Physical, SCOPE, now, none),
            None
        );
        assert!(!repeat.is_repeating());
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
            == Some(KeyAction::Bind(Action::Exit {}))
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
            parse_keybind("Super+Shift+Escape", Action::StopSharing {}).unwrap(),
            parse_keybind("Super+F2", Action::vt(2)).unwrap(),
            parse_keybind("Super+Q", Action::CloseWindow { id: None }).unwrap(),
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
        let stop = Action::StopSharing {};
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
        assert_eq!(modal, Some(KeyAction::Bind(Action::StopSharing {})));
    }

    #[test]
    fn first_matching_bind_wins_and_unbound_keys_are_forwarded() {
        let spawn = Action::spawn(Command::Shell("kitty".into()));
        let binds = vec![
            parse_keybind("Super+Return", spawn.clone()).unwrap(),
            parse_keybind("Super+Return", Action::Exit {}).unwrap(),
            parse_keybind("Super+Shift+E", Action::Exit {}).unwrap(),
        ];
        assert_eq!(
            key_action(&binds, &mods(true, false), Some(Keysym::Return), Keysym::Return),
            Some(KeyAction::Bind(spawn))
        );
        assert_eq!(
            key_action(&binds, &mods(true, true), Some(Keysym::e), Keysym::E),
            Some(KeyAction::Bind(Action::Exit {}))
        );
        assert_eq!(key_action(&binds, &mods(false, false), Some(Keysym::Return), Keysym::Return), None);
        assert_eq!(key_action(&binds, &mods(true, true), Some(Keysym::Return), Keysym::Return), None);
    }

    /// Runtime binds of connection 1 on `chords`, registered as `register-bind` does it (a chord
    /// `[binds]` or a grab has is refused there, so none is here).
    fn runtime(chords: &[&str]) -> ClientBinds {
        let mut runtime = ClientBinds::default();
        for chord in chords {
            let (parsed, modifier) = crate::ipc::binds::check_chord(chord).unwrap();
            let owner = skarn_ipc::model::Peer::default();
            let on = skarn_ipc::model::BindOn::Both;
            runtime
                .register(crate::ipc::ConnId(1), owner, parsed, modifier, on, String::new(), None)
                .unwrap();
        }
        runtime
    }

    fn client_bind(keycode: u32, id: &str, forward: bool) -> Option<KeyAction> {
        Some(KeyAction::ClientBind {
            keycode: Keycode::new(keycode),
            id: id.into(),
            forward,
        })
    }

    const KEY_TAB: u32 = 23;
    const KEY_SUPER_L: u32 = 133;

    #[test]
    fn runtime_binds_come_after_binds_and_before_global_shortcuts() {
        let spawn = Action::spawn(Command::Shell("kitty".into()));
        let binds = vec![parse_keybind("Super+Return", spawn.clone()).unwrap()];
        // Where a layout makes two chords one key, the order decides: Super+Return is `[binds]`'
        // and a grab's, Alt+Tab a runtime bind's and a grab's.
        let runtime = runtime(&["Alt+Tab", "Super+Return", "Super+d"]);
        let grabs = grabs(&["Alt+Tab", "Super+Return", "Ctrl+Alt+r"]);
        let filter = KeyFilter {
            runtime: &runtime,
            ..filter(&binds, &grabs, false)
        };
        let alt = ModifiersState {
            alt: true,
            ..ModifiersState::default()
        };
        let terminal = key(KEY_RETURN, mods(true, false), Keysym::Return, Keysym::Return);
        let switcher = key(KEY_TAB, alt, Keysym::Tab, Keysym::Tab);
        let record = key(KEY_R, ctrl_alt(), Keysym::r, Keysym::r);
        let mut suppressed = Vec::new();
        assert_eq!(
            filter.press(terminal, &mut suppressed),
            Some(KeyAction::Bind(spawn.clone()))
        );
        assert_eq!(
            filter.press(switcher, &mut suppressed),
            client_bind(KEY_TAB, "client:1", false)
        );
        let record_down = KeyAction::ShortcutDown(Keycode::new(KEY_R), ObjectId::null());
        assert_eq!(filter.press(record, &mut suppressed), Some(record_down));
        // A runtime bind's key is swallowed with its release, like a binding's.
        assert_eq!(suppressed, [KEY_RETURN, KEY_TAB].map(Keycode::new));
        assert_eq!(
            filter.release(Keycode::new(KEY_TAB), &mut suppressed),
            Some(KeyAction::Release(Keycode::new(KEY_TAB)))
        );

        // An IPC key reaches runtime binds only with `binds: true`, after `[binds]`.
        let mut suppressed = Vec::new();
        assert_eq!(filter.press_synthetic(switcher, false, &mut suppressed), None);
        assert_eq!(
            filter.press_synthetic(switcher, true, &mut suppressed),
            client_bind(KEY_TAB, "client:1", false)
        );
        assert_eq!(
            filter.press_synthetic(terminal, true, &mut suppressed),
            Some(KeyAction::Bind(spawn))
        );
    }

    #[test]
    fn the_switchers_chords_come_after_everything_else_and_pass_a_dialog() {
        use crate::config::{parse_bind, BindFlags};
        use skarn_ipc::action::SwitchDirection;

        let repeating = BindFlags {
            repeat: true,
            ..BindFlags::default()
        };
        let forward = Action::SwitchWindow {
            direction: SwitchDirection::Forward,
        };
        let backward = Action::SwitchWindow {
            direction: SwitchDirection::Backward,
        };
        let switcher = vec![
            parse_bind("Alt+Tab", forward.clone(), repeating).unwrap(),
            parse_bind("Alt+Shift+Tab", backward.clone(), repeating).unwrap(),
        ];
        let alt = ModifiersState {
            alt: true,
            ..ModifiersState::default()
        };
        let alt_shift = ModifiersState { shift: true, ..alt };
        let tab = key(KEY_TAB, alt, Keysym::Tab, Keysym::Tab);
        let shift_tab = key(KEY_TAB, alt_shift, Keysym::Tab, Keysym::ISO_Left_Tab);
        let none = grabs(&[]);
        let mut suppressed = Vec::new();

        // Nothing else has the chord: the switcher does, and its key is swallowed with its release.
        let free = KeyFilter {
            switcher: &switcher,
            ..filter(&[], &none, false)
        };
        assert_eq!(free.press(tab, &mut suppressed), Some(KeyAction::RepeatBind(forward.clone())));
        assert_eq!(free.press(shift_tab, &mut suppressed), Some(KeyAction::RepeatBind(backward)));
        assert_eq!(suppressed, [KEY_TAB, KEY_TAB].map(Keycode::new));

        // A runtime bind (a shell's own switcher), a global shortcut and a `[binds]` entry on the
        // chord all come first.
        let runtime = runtime(&["Alt+Tab"]);
        let shell = KeyFilter {
            runtime: &runtime,
            switcher: &switcher,
            ..filter(&[], &none, false)
        };
        assert_eq!(shell.press(tab, &mut Vec::new()), client_bind(KEY_TAB, "client:1", false));
        let grabbed = grabs(&["Alt+Tab"]);
        let app = KeyFilter {
            switcher: &switcher,
            ..filter(&[], &grabbed, false)
        };
        assert_eq!(
            app.press(tab, &mut Vec::new()),
            Some(KeyAction::ShortcutDown(Keycode::new(KEY_TAB), ObjectId::null()))
        );
        let spawn = Action::spawn(Command::Shell("rofi".into()));
        let binds = vec![parse_keybind("Alt+Tab", spawn.clone()).unwrap()];
        let user = KeyFilter {
            switcher: &switcher,
            ..filter(&binds, &none, false)
        };
        assert_eq!(user.press(tab, &mut Vec::new()), Some(KeyAction::Bind(spawn)));

        // While a dialog is up they pass it (they step the switcher), and a synthetic press that
        // asks for binds reaches them like a physical one; while shortcuts are inhibited the
        // focused client has the key.
        let modal = KeyFilter {
            switcher: &switcher,
            ..filter(&[], &none, true)
        };
        assert_eq!(modal.press(tab, &mut Vec::new()), Some(KeyAction::RepeatBind(forward.clone())));
        assert_eq!(
            free.press_synthetic(tab, true, &mut Vec::new()),
            Some(KeyAction::RepeatBind(forward))
        );
        assert_eq!(free.press_synthetic(tab, false, &mut Vec::new()), None);
        let inhibited = KeyFilter {
            inhibited: true,
            switcher: &switcher,
            ..filter(&[], &none, false)
        };
        assert_eq!(inhibited.press(tab, &mut Vec::new()), None);
    }

    #[test]
    fn a_runtime_bind_on_a_modifier_key_notifies_and_forwards() {
        let runtime = runtime(&["Super_L", "Ctrl+Alt_L"]);
        let grabs = grabs(&[]);
        let filter = KeyFilter {
            runtime: &runtime,
            ..filter(&[], &grabs, false)
        };
        let mut suppressed = Vec::new();
        // xkb counts Super as held while Super_L goes down; the chord leaves its own key's out.
        let super_l = key(KEY_SUPER_L, mods(true, false), Keysym::Super_L, Keysym::Super_L);
        assert_eq!(
            filter.press(super_l, &mut suppressed),
            client_bind(KEY_SUPER_L, "client:1", true)
        );
        let bare = key(KEY_SUPER_L, ModifiersState::default(), Keysym::Super_L, Keysym::Super_L);
        assert_eq!(
            filter.press(bare, &mut suppressed),
            client_bind(KEY_SUPER_L, "client:1", true)
        );
        // With Shift held it is another chord.
        let shifted = key(KEY_SUPER_L, mods(true, true), Keysym::Super_L, Keysym::Super_L);
        assert_eq!(filter.press(shifted, &mut suppressed), None);
        const KEY_ALT_L: u32 = 64;
        let alt_l = key(KEY_ALT_L, ctrl_alt(), Keysym::Alt_L, Keysym::Alt_L);
        assert_eq!(
            filter.press(alt_l, &mut suppressed),
            client_bind(KEY_ALT_L, "client:2", true)
        );
        assert!(
            suppressed.is_empty(),
            "a modifier key is never swallowed: {suppressed:?}"
        );
        // Its release goes to the client too.
        assert_eq!(filter.release(Keycode::new(KEY_SUPER_L), &mut suppressed), None);
    }

    #[test]
    fn runtime_binds_do_not_fire_under_a_dialog_the_lock_or_an_inhibitor() {
        let runtime = runtime(&["Alt+Tab", "Super_L"]);
        let grabs = grabs(&[]);
        let alt = ModifiersState {
            alt: true,
            ..ModifiersState::default()
        };
        let switcher = key(KEY_TAB, alt, Keysym::Tab, Keysym::Tab);
        let super_l = key(KEY_SUPER_L, mods(true, false), Keysym::Super_L, Keysym::Super_L);

        // A dialog gets the key; a modifier goes to its keyboard grab, and notifies nobody.
        let modal = KeyFilter {
            runtime: &runtime,
            ..filter(&[], &grabs, true)
        };
        let mut suppressed = Vec::new();
        assert_eq!(modal.press(switcher, &mut suppressed), Some(KeyAction::Ui(switcher)));
        assert_eq!(modal.press(super_l, &mut suppressed), None);
        for binds in [false, true] {
            assert_eq!(modal.press_synthetic(switcher, binds, &mut suppressed), None);
        }

        for (locked, inhibited) in [(true, false), (false, true)] {
            let filter = KeyFilter {
                runtime: &runtime,
                locked,
                lock_focused: true,
                inhibited,
                ..filter(&[], &grabs, false)
            };
            let mut suppressed = Vec::new();
            for key in [switcher, super_l] {
                assert_eq!(filter.press(key, &mut suppressed), None, "{:?}", key.modified);
                assert_eq!(filter.press_synthetic(key, true, &mut suppressed), None);
            }
            assert!(suppressed.is_empty());
        }
    }

    /// 02 §17.1's key-filter rows: while a panel surface has the keyboard, a letter goes to its
    /// text field even when it is bound, `Super+Space` still runs its bind, modifiers go on, and
    /// synthetic presses reach nothing while the secure band is open.
    #[test]
    fn the_panel_takes_typed_keys_in_a_text_field_and_binds_come_first_otherwise() {
        const KEY_Q: u32 = 24;
        const KEY_SPACE: u32 = 65;
        const KEY_SHIFT_L: u32 = 50;
        const KEY_ESCAPE: u32 = 9;
        let launcher = Action::spawn(Command::Shell("launcher".into()));
        let quit = Action::spawn(Command::Shell("quit".into()));
        let binds = vec![
            parse_keybind("Super+Space", launcher.clone()).unwrap(),
            parse_keybind("q", quit.clone()).unwrap(),
        ];
        let grabs = grabs(&[]);
        let typed = |keycode, sym, text| UiKey {
            text: Some(text),
            ..key(keycode, ModifiersState::default(), sym, sym)
        };
        let q = typed(KEY_Q, Keysym::q, 'q');
        let a = typed(KEY_A, Keysym::a, 'a');
        let space = key(KEY_SPACE, mods(true, false), Keysym::space, Keysym::space);
        let shift = key(KEY_SHIFT_L, mods(false, true), Keysym::Shift_L, Keysym::Shift_L);
        let escape = key(KEY_ESCAPE, ModifiersState::default(), Keysym::Escape, Keysym::Escape);
        let shell = |shell| KeyFilter {
            shell,
            ..filter(&binds, &grabs, false)
        };

        // A text field: the bound letter is typed, Super+Space runs its bind, Shift goes on.
        let text = shell(ShellKeys::Text);
        let mut suppressed = Vec::new();
        assert_eq!(text.press(q, &mut suppressed), Some(KeyAction::Shell(q)));
        assert_eq!(
            text.press(space, &mut suppressed),
            Some(KeyAction::Bind(launcher.clone()))
        );
        assert_eq!(text.press(shift, &mut suppressed), None);
        assert_eq!(text.press(escape, &mut suppressed), Some(KeyAction::Shell(escape)));
        assert_eq!(
            suppressed,
            [KEY_Q, KEY_SPACE, KEY_ESCAPE].map(Keycode::new),
            "the releases of the keys the panel or a bind took are swallowed"
        );
        // A synthetic key types too, after the binds its caller asked for.
        let mut suppressed = Vec::new();
        assert_eq!(
            text.press_synthetic(a, false, &mut suppressed),
            Some(KeyAction::Shell(a))
        );
        assert_eq!(
            text.press_synthetic(space, true, &mut suppressed),
            Some(KeyAction::Bind(launcher.clone()))
        );

        // No text field: binds come first, the other keys are the panel's.
        let nav = shell(ShellKeys::Nav);
        let mut suppressed = Vec::new();
        assert_eq!(nav.press(q, &mut suppressed), Some(KeyAction::Bind(quit)));
        assert_eq!(nav.press(a, &mut suppressed), Some(KeyAction::Shell(a)));
        assert_eq!(nav.press(shift, &mut suppressed), None);

        // The secure band: a person's keys are typed; synthetic ones reach nothing, not even a
        // bind, and their releases neither.
        let secure = shell(ShellKeys::Secure);
        let mut suppressed = Vec::new();
        assert_eq!(secure.press(a, &mut suppressed), Some(KeyAction::Shell(a)));
        let mut suppressed = Vec::new();
        for key in [a, q, space] {
            assert_eq!(
                secure.press_synthetic(key, true, &mut suppressed),
                Some(KeyAction::Swallowed)
            );
        }
        assert_eq!(suppressed, [KEY_A, KEY_Q, KEY_SPACE].map(Keycode::new));
        // A lock that holds (the native lock's secure band) refuses them the same way.
        let locked = KeyFilter {
            locked: true,
            lock_focused: true,
            ..secure
        };
        assert_eq!(
            locked.press_synthetic(a, true, &mut Vec::new()),
            Some(KeyAction::Swallowed)
        );
    }

    /// The native lock (S2 CMP.14, contract A10): with its lock screen showing and nobody holding
    /// the keyboard, a person's keys go to the lock screen, VT switches and when-locked binds
    /// keep their priority, and a synthetic key reaches nothing.
    #[test]
    fn the_native_lock_screen_gets_the_physical_keys_only() {
        const KEY_M: u32 = 58;
        let mute = Action::spawn(Command::Shell("mute".into()));
        let mut locked_mute = parse_keybind("Super+M", mute.clone()).unwrap();
        locked_mute.locked = true;
        let binds = vec![parse_keybind("Super+Return", Action::EXIT).unwrap(), locked_mute];
        let grabs = grabs(&[]);
        let vt = key(KEY_F2, ctrl_alt(), Keysym::F2, Keysym::XF86_Switch_VT_2);
        let muted = key(KEY_M, mods(true, false), Keysym::m, Keysym::m);
        let exit = key(KEY_RETURN, mods(true, false), Keysym::Return, Keysym::Return);
        let typed = UiKey {
            text: Some('a'),
            ..key(KEY_A, ModifiersState::default(), Keysym::a, Keysym::a)
        };
        let lock = KeyFilter {
            locked: true,
            lock_focused: false,
            shell: ShellKeys::Secure,
            ..filter(&binds, &grabs, false)
        };
        let mut suppressed = Vec::new();
        assert_eq!(lock.press(vt, &mut suppressed), Some(KeyAction::VtSwitch(2)));
        assert_eq!(lock.press(muted, &mut suppressed), Some(KeyAction::Bind(mute)));
        assert_eq!(lock.press(typed, &mut suppressed), Some(KeyAction::LockUi(typed)));
        assert_eq!(lock.press(exit, &mut suppressed), Some(KeyAction::LockUi(exit)));
        assert_eq!(suppressed, [KEY_F2, KEY_M, KEY_A, KEY_RETURN].map(Keycode::new));
        assert_eq!(
            lock.release(Keycode::new(KEY_A), &mut suppressed),
            Some(KeyAction::Release(Keycode::new(KEY_A)))
        );
        // Synthetic keys: nothing, not even the when-locked bind.
        for key in [typed, muted, exit] {
            assert_eq!(
                lock.press_synthetic(key, true, &mut Vec::new()),
                Some(KeyAction::Swallowed)
            );
        }
        // Without the lock screen (a lock that has no UI yet) a person's key goes nowhere.
        let blank = KeyFilter {
            shell: ShellKeys::None,
            ..lock
        };
        assert_eq!(blank.press(typed, &mut Vec::new()), Some(KeyAction::Swallowed));
    }
}
