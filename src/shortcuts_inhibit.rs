//! keyboard-shortcuts-inhibit-v1 (01 §14.1, W45).
//!
//! A virtual machine or a remote desktop wants every key, Skarn's chords included, so that
//! `Super+Q` closes a window inside the guest rather than the viewer. It asks with a
//! `zwp_keyboard_shortcuts_inhibitor_v1` on its surface, and Skarn honours it (`[input]
//! shortcuts_inhibit`, on by default) only while that surface has the keyboard focus: the
//! inhibitor is active then and inactive as soon as the focus goes elsewhere, so a window in the
//! background never holds the keyboard.
//!
//! While the focused surface's inhibitor is active the keyboard filter ([`crate::input`], step 4
//! of contract A28) forwards every key to it except the VT switch keys, the bindings flagged
//! `when-inhibited = true` and `toggle-shortcuts-inhibit`, which always fires: the user can take
//! the keyboard back from any application (`Super+Escape` by default) and give it back again.
//! Taking it back suspends the surface's inhibitor until the user gives it back or the client
//! destroys it; applications' global shortcuts get nothing while it is active.
//!
//! The global is offered to every client (01 §15): an inhibitor only works while its surface is
//! focused, and the user can always toggle it.

use std::collections::HashSet;

use smithay::{
    delegate_keyboard_shortcuts_inhibit,
    reexports::wayland_server::{protocol::wl_surface::WlSurface, DisplayHandle, Resource},
    wayland::keyboard_shortcuts_inhibit::{
        KeyboardShortcutsInhibitHandler, KeyboardShortcutsInhibitState, KeyboardShortcutsInhibitor,
        KeyboardShortcutsInhibitorSeat,
    },
};
use tracing::debug;

use crate::state::{KeyboardFocusTarget, Skarn};

/// The global and which inhibitors Skarn honours (the Skarn field `shortcuts_inhibit`).
#[derive(Debug)]
pub struct ShortcutsInhibit {
    state: KeyboardShortcutsInhibitState,
    /// Surfaces whose inhibitor the user switched off with `toggle-shortcuts-inhibit`: not
    /// activated again until the user toggles it back, or the client makes a new one.
    suspended: HashSet<WlSurface>,
    /// The inhibitor Skarn activated: the focused surface's, while it is honoured.
    active: Option<KeyboardShortcutsInhibitor>,
}

impl ShortcutsInhibit {
    /// Creates the `zwp_keyboard_shortcuts_inhibit_manager_v1` global, v1, for every client.
    pub fn new(dh: &DisplayHandle) -> ShortcutsInhibit {
        ShortcutsInhibit {
            state: KeyboardShortcutsInhibitState::new::<Skarn>(dh),
            suspended: HashSet::new(),
            active: None,
        }
    }

    /// Whether keyboard shortcuts are inhibited: the focused surface's inhibitor is active.
    pub fn inhibited(&self) -> bool {
        self.active
            .as_ref()
            .is_some_and(|inhibitor| inhibitor.is_active() && inhibitor.wl_surface().is_alive())
    }

    /// Whether the active inhibitor, if any, is `surface`'s: pointer binds keep off that window
    /// as key binds do ([`crate::pointer_binds`]).
    pub fn inhibits(&self, surface: &WlSurface) -> bool {
        self.inhibited() && self.active.as_ref().is_some_and(|inhibitor| inhibitor.wl_surface() == surface)
    }

    /// Makes `inhibitor` the active one, or none, telling the clients what changed.
    fn set_active(&mut self, inhibitor: Option<KeyboardShortcutsInhibitor>) {
        if self.active == inhibitor {
            if let Some(inhibitor) = inhibitor.filter(|inhibitor| !inhibitor.is_active()) {
                inhibitor.activate();
            }
            return;
        }
        if let Some(old) = self.active.take() {
            if old.is_active() {
                debug!(surface = ?old.wl_surface().id(), "keyboard shortcuts no longer inhibited");
                old.inactivate();
            }
        }
        if let Some(new) = &inhibitor {
            debug!(surface = ?new.wl_surface().id(), "keyboard shortcuts inhibited");
            new.activate();
        }
        self.active = inhibitor;
    }
}

impl Skarn {
    /// The surface holding the keyboard focus.
    fn keyboard_focus_surface(&self) -> Option<WlSurface> {
        self.keyboard_focus().and_then(|focus| focus.surface())
    }

    /// Whether keyboard shortcuts are inhibited now, for the keyboard filter.
    pub fn shortcuts_inhibited(&self) -> bool {
        self.shortcuts_inhibit.inhibited()
    }

    /// Activates the inhibitor of the surface with the keyboard focus if it is honoured (`[input]
    /// shortcuts_inhibit`, not suspended by the user), and inactivates any other. Called when an
    /// inhibitor is made, when it is toggled and when `[input]` is applied; a focus change calls
    /// [`Skarn::shortcuts_inhibit_focus_changed`].
    pub fn shortcuts_inhibit_refresh(&mut self) {
        let surface = self.keyboard_focus_surface();
        self.shortcuts_inhibit_apply(surface);
    }

    /// The keyboard focus moved to `focus` ([`Skarn::on_focus_changed`]): the surface that lost it
    /// has its inhibitor inactivated, the one that got it has its own activated if it is
    /// honoured. The focus comes as an argument: Smithay reports a change with the keyboard's
    /// lock held, so the keyboard cannot be asked here.
    pub fn shortcuts_inhibit_focus_changed(&mut self, focus: Option<&KeyboardFocusTarget>) {
        self.shortcuts_inhibit_apply(focus.and_then(KeyboardFocusTarget::surface));
    }

    /// Makes the inhibitor of `focus` (the surface with the keyboard focus) the active one if it
    /// is honoured, else none.
    fn shortcuts_inhibit_apply(&mut self, focus: Option<WlSurface>) {
        let wanted = focus
            .filter(|surface| !self.shortcuts_inhibit.suspended.contains(surface))
            .filter(|_| self.config.input.shortcuts_inhibit)
            .and_then(|surface| self.seat.keyboard_shortcuts_inhibitor_for_surface(&surface));
        let was_inhibited = self.shortcuts_inhibited();
        self.shortcuts_inhibit.set_active(wanted);
        if was_inhibited != self.shortcuts_inhibited() { self.release_binds.clear(); self.tap_bind = None; }
    }

    /// `toggle-shortcuts-inhibit`: the focused surface's inhibitor is suspended, so that Skarn's
    /// binds work again, or resumed. `Some(false)` when the focused surface holds no inhibitor
    /// (nothing to toggle), `None` when nothing has the keyboard focus.
    pub fn toggle_shortcuts_inhibit(&mut self) -> Option<bool> {
        let surface = self.keyboard_focus_surface()?;
        if self.seat.keyboard_shortcuts_inhibitor_for_surface(&surface).is_none() {
            return Some(false);
        }
        let suspended = &mut self.shortcuts_inhibit.suspended;
        if !suspended.remove(&surface) {
            suspended.insert(surface.clone());
        }
        debug!(
            surface = ?surface.id(),
            suspended = self.shortcuts_inhibit.suspended.contains(&surface),
            "keyboard shortcuts inhibitor toggled"
        );
        self.shortcuts_inhibit_refresh();
        Some(true)
    }
}

impl KeyboardShortcutsInhibitHandler for Skarn {
    fn keyboard_shortcuts_inhibit_state(&mut self) -> &mut KeyboardShortcutsInhibitState {
        &mut self.shortcuts_inhibit.state
    }

    fn new_inhibitor(&mut self, inhibitor: KeyboardShortcutsInhibitor) {
        debug!(surface = ?inhibitor.wl_surface().id(), "keyboard shortcuts inhibitor requested");
        // A new inhibitor is a new request: a suspension of an earlier one on the surface ended
        // with it (`inhibitor_destroyed`).
        self.shortcuts_inhibit_refresh();
    }

    fn inhibitor_destroyed(&mut self, inhibitor: KeyboardShortcutsInhibitor) {
        let surface = inhibitor.wl_surface();
        self.shortcuts_inhibit.suspended.remove(surface);
        if self.shortcuts_inhibit.active.as_ref() == Some(&inhibitor) {
            self.shortcuts_inhibit.active = None;
        }
        // Dead surfaces' suspensions go too: their inhibitors went with their clients.
        self.shortcuts_inhibit.suspended.retain(|surface| surface.is_alive());
    }
}
delegate_keyboard_shortcuts_inhibit!(Skarn);

#[cfg(test)]
mod tests;
