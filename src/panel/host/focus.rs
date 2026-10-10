//! The keyboard on the panel's surfaces (02 §9.7, A26): a surface that opens `OnOpen` (the
//! launcher, the clipboard manager) or is clicked `OnClick` takes the keyboard focus as
//! [`KeyboardFocusTarget::Shell`], and gives it back when it closes.
//!
//! # Taking it
//!
//! The host cannot move the focus itself (it has no `&mut Skarn`, and it may be asked while
//! Smithay holds the keyboard's lock): a surface that wants the keyboard is written down, and
//! [`Skarn::panel_focus_refresh`] gives it the focus once the seat is free (after the input event,
//! or when the event loop flushes the host). A client's `xdg_popup` grab would ignore the new
//! focus while it lives (`PopupKeyboardGrab::set_focus`), so the client's grabs end first
//! ([`Skarn::end_client_grabs`], A26); what that returns, the menu's window or layer surface and
//! never the dead menu, is recorded as the focus to give back.
//!
//! # Giving it back
//!
//! When the surface with the keyboard closes, the recorded focus gets it back if it is still
//! alive and shown, else the topmost window does (the `exclusive` layer surface's precedent,
//! `src/layer.rs`). When the focus is taken away instead (a window mapping and taking the
//! keyboard, a client's `xdg_activation`, the lock, a dialog), the surface's popup chain closes
//! without giving anything back: the new focus stands, as KDE's Kickoff closes when it loses the
//! focus ([`Skarn::panel_focus_changed`], the `on_focus_changed` body). The lock and the dialogs
//! give the keyboard back, when they end, to where the panel had it from.
//!
//! # Keys
//!
//! While a surface has the keyboard, the key filter (`src/input.rs`) hands its keys to the host
//! ([`crate::input::ShellKeys`]): binds still fire, except that in a text field every key that
//! types is the field's; modifiers go on to the (empty) target, so the seat's modifier state
//! stays right.

use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};

use smithay::{
    desktop::{find_popup_root_surface, PopupManager},
    utils::{IsAlive, SERIAL_COUNTER},
};
use tracing::trace;

use super::{Band, ShellHost, ShellId};
use crate::{
    input::ShellKeys,
    state::{KeyboardFocusTarget, Skarn},
};

/// A panel surface as a keyboard focus: its id, and whether it is still open (cleared when it
/// closes, so Smithay and S1 see a dead focus as any other).
#[derive(Clone, Debug)]
pub struct ShellFocus {
    pub id: ShellId,
    alive: Arc<AtomicBool>,
}

impl ShellFocus {
    pub(super) fn new(id: ShellId, alive: Arc<AtomicBool>) -> ShellFocus {
        ShellFocus { id, alive }
    }
}

impl PartialEq for ShellFocus {
    fn eq(&self, other: &ShellFocus) -> bool {
        self.id == other.id
    }
}

impl IsAlive for ShellFocus {
    fn alive(&self) -> bool {
        self.alive.load(Ordering::Relaxed)
    }
}

/// The surface holding the keyboard and the focus it gives back when it closes.
#[derive(Clone, Debug)]
pub(crate) struct Hold {
    pub(super) id: ShellId,
    pub(super) restore: Option<KeyboardFocusTarget>,
}

/// The surface holding the keyboard closed: the focus to give back.
#[derive(Clone, Debug)]
pub(crate) struct Released {
    pub(super) restore: Option<KeyboardFocusTarget>,
}

impl ShellHost {
    /// `id` as a keyboard focus, while it is open.
    pub fn focus_target(&self, id: ShellId) -> Option<ShellFocus> {
        let surface = self.surfaces.get(&id)?;
        Some(ShellFocus::new(id, surface.alive.clone()))
    }

    /// The surface holding the keyboard, as the host gave it.
    pub fn keyboard_holder(&self) -> Option<ShellId> {
        self.input.keyboard.as_ref().map(|hold| hold.id)
    }

    /// How the key filter treats keys while `focus` has the keyboard (`None`: something else
    /// has it): the secure band's input is a person's alone while one of its surfaces is open.
    pub fn shell_keys(&self, focus: Option<ShellId>) -> ShellKeys {
        if self.is_open(Band::Secure, None) {
            return ShellKeys::Secure;
        }
        match focus {
            None => ShellKeys::None,
            Some(id) if self.text_focused(id) => ShellKeys::Text,
            Some(_) => ShellKeys::Nav,
        }
    }

    /// The keyboard was taken from `id` by someone else: its popup chain closes, reported in
    /// [`ShellHost::dismissed`], and nothing is given back. A surface of another band (a toast
    /// clicked into) only lets go of it.
    fn focus_lost(&mut self, id: ShellId) {
        if self.input.keyboard.as_ref().is_some_and(|hold| hold.id == id) {
            self.input.keyboard = None;
        }
        let root = self.root(id);
        if self
            .surfaces
            .get(&root)
            .is_some_and(|surface| surface.spec.band == Band::Popup)
        {
            self.close_tree(root, true);
        }
    }
}

impl Skarn {
    /// Ends every grab a client holds on the seat before the panel takes it (A26), as S1 does
    /// before its dialogs and the lock: a client's menu (a popup with the keyboard) and the other
    /// menus of its window or layer surface are dismissed (`popup_done`; children go with their
    /// parent), the keyboard's and the pointer's grabs are unset, and an interactive move or
    /// resize ends. Returns the keyboard focus to give back later: the menu's window or layer
    /// surface, never the dead menu, or the focus as it was.
    pub fn end_client_grabs(&mut self) -> Option<KeyboardFocusTarget> {
        let focus = match self.keyboard_focus() {
            Some(KeyboardFocusTarget::Popup(popup)) => {
                let root = find_popup_root_surface(&popup).ok();
                if let Some(root) = &root {
                    let popups: Vec<_> = PopupManager::popups_for_surface(root).map(|(popup, _)| popup).collect();
                    for popup in popups {
                        // Children of a popup dismissed before are dismissed already.
                        let _ = PopupManager::dismiss_popup(root, &popup);
                    }
                }
                root.and_then(|root| {
                    self.window_for_surface(&root)
                        .map(KeyboardFocusTarget::Window)
                        .or_else(|| {
                            self.layer_for_surface(&root)
                                .map(|(_, layer)| KeyboardFocusTarget::Layer(layer))
                        })
                })
            }
            focus => focus,
        };
        if let Some(keyboard) = self.seat.get_keyboard() {
            keyboard.unset_grab(self);
        }
        let serial = SERIAL_COUNTER.next_serial();
        let time = self.clock.now().as_millis();
        let pointer = self.pointer.clone();
        pointer.unset_grab(self, serial, smithay::backend::input::InputTime::from_millis(time));
        self.interactive = None;
        focus
    }

    /// Moves the keyboard as the host asked, once the seat is free (see the module
    /// documentation): to a surface that wants it, or back from one that closed. Nothing while
    /// Smithay reports a focus change; the lock and the dialogs keep the keyboard, and are told
    /// where to give it back.
    pub(crate) fn panel_focus_refresh(&mut self) {
        if self.keyboard_busy() {
            return;
        }
        let input = &mut self.panel.host.input;
        let (wish, released) = (input.wish.take(), input.released.take());
        if wish.is_none() && released.is_none() {
            return;
        }
        let current = self.keyboard_focus();
        // The keyboard is still on a surface that closed: nothing else took it since.
        let on_closed = matches!(&current, Some(KeyboardFocusTarget::Shell(focus)) if !focus.alive());
        let released = released.map(|released| released.restore);
        let blocked = self.is_locked() || self.ui.is_modal();
        if let Some(focus) = wish.and_then(|id| self.panel.host.focus_target(id)) {
            if blocked {
                trace!(id = ?focus.id, "a panel surface asked for the keyboard while it is Skarn's");
            } else {
                let restore = match (&current, released) {
                    (Some(KeyboardFocusTarget::Shell(_)), Some(restore)) if on_closed => restore,
                    // Another panel surface has it: this one gives it back where that one would.
                    (Some(KeyboardFocusTarget::Shell(other)), _) => self
                        .panel
                        .host
                        .input
                        .keyboard
                        .take()
                        .filter(|hold| hold.id == other.id)
                        .and_then(|hold| hold.restore),
                    _ => self.end_client_grabs(),
                };
                self.panel_take_keyboard(focus, restore);
                return;
            }
        }
        let Some(restore) = released.filter(|_| on_closed) else {
            return;
        };
        let restore = restore.filter(|focus| focus.alive() && self.ui_focus_shown(focus));
        if blocked {
            self.lock_keeps_keyboard(restore);
            return;
        }
        let serial = SERIAL_COUNTER.next_serial();
        match restore {
            Some(KeyboardFocusTarget::Window(window)) => self.focus_window(&window, serial),
            Some(KeyboardFocusTarget::Layer(layer)) => self.focus_layer(&layer, serial),
            Some(focus) => {
                if let Some(keyboard) = self.seat.get_keyboard() {
                    keyboard.set_focus(self, Some(focus), serial);
                }
            }
            None => self.refocus_topmost(serial),
        }
        // Nothing to give it to: Smithay does not report a cleared focus.
        if matches!(self.keyboard_focus(), Some(KeyboardFocusTarget::Shell(_))) {
            if let Some(keyboard) = self.seat.get_keyboard() {
                keyboard.set_focus(self, None, SERIAL_COUNTER.next_serial());
            }
            self.on_focus_changed(None);
        }
    }

    /// Gives the keyboard to `focus`, which gives it back to `restore` when it closes.
    fn panel_take_keyboard(&mut self, focus: ShellFocus, restore: Option<KeyboardFocusTarget>) {
        // Held first: the focus change it causes is the host's own.
        self.panel.host.input.keyboard = Some(Hold { id: focus.id, restore });
        let Some(keyboard) = self.seat.get_keyboard() else {
            return;
        };
        keyboard.set_focus(
            self,
            Some(KeyboardFocusTarget::Shell(focus)),
            SERIAL_COUNTER.next_serial(),
        );
    }

    /// The body of `on_focus_changed` for the host (A26): when the focus moves off the surface
    /// holding the keyboard to anything the host did not set itself, that surface's chain closes
    /// and nothing is given back. It runs inside Smithay's keyboard lock: it only marks the chain
    /// closed and asks for a repaint, and never touches the keyboard.
    pub(crate) fn panel_focus_changed(&mut self, focus: Option<&KeyboardFocusTarget>) {
        let Some(held) = self.panel.host.keyboard_holder() else {
            return;
        };
        if matches!(focus, Some(KeyboardFocusTarget::Shell(focus)) if focus.id == held) {
            return;
        }
        let hold = self.panel.host.input.keyboard.take();
        // The lock gives the keyboard back, at the unlock, to where the panel had it from.
        if self.is_locked() {
            self.lock_keeps_keyboard(hold.and_then(|hold| hold.restore));
        }
        self.panel.host.focus_lost(held);
    }

    /// The focus a dialog session that starts while `focus` has the keyboard gives back when it
    /// ends (`ui_focus_before`): the panel closes its popups for the dialogs (KR-21), so where
    /// the surface had the keyboard from, not the surface.
    pub(crate) fn panel_focus_before(&self, focus: &ShellFocus) -> Option<KeyboardFocusTarget> {
        self.panel
            .host
            .input
            .keyboard
            .as_ref()
            .filter(|hold| hold.id == focus.id)
            .and_then(|hold| hold.restore.clone())
    }
}
