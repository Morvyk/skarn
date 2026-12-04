//! `zwp_virtual_keyboard_v1` behind the synthetic-input gate (02 §13.7).
//!
//! Smithay implements the protocol and turns a virtual keyboard into an input device: its keys
//! come to [`VirtualKeyboardHandler`] as events, in the keycodes of a keymap the client uploaded.
//! Skarn activates that keymap on the seat's keyboard and hands the keys to the seat under a
//! [`KeyboardSource`](smithay::input::keyboard::KeyboardSource) of the device's own, so the seat knows which keys it holds; the next key
//! from anywhere else puts the configured keymap back ([`Skarn::synthetic_restore_keymap`]),
//! with the lock modifiers (Caps Lock, Num Lock) and the layout group it had. Skarn owns the
//! `Dispatch` of the keyboard objects so that the core sees every request first: each object is
//! a [`SourceKind::VirtualKeyboard`] source, registered at its first request, and
//!
//! * a key press, or a modifier mask that is not empty, is dropped while the gate is closed (the
//!   session is locked or one of Skarn's dialogs is up), so nothing a virtual keyboard sends
//!   reaches the lock screen or a dialog;
//! * the keys and modifiers it holds are tracked, and a release of a key it does not hold is
//!   dropped;
//! * more than [`FLOOD_LIMIT`](super::FLOOD_LIMIT) requests within a second disconnect its client;
//! * what passes is user activity (contract A8), except for Skarn's own typist, whose typing
//!   must neither keep the session awake nor light the screens.
//!
//! The typist's keyboard (the one keyboard of a [`ClientRole::Typist`] client) is registered as
//! [`SourceKind::Typist`] rather than as a virtual keyboard of its own. It has no flood guard:
//! the typist paces itself, and at `delay_ms = 0` a few queued jobs could pass the limit, which
//! would disconnect Skarn's own client.
//!
//! These keys never pass the key filter, so they never fire binds (02 §13.2 rule 6). A keyboard
//! destroyed with keys down (its client died, say) has Smithay release them; a gate that closes
//! on one releases them too ([`Skarn::synthetic_refresh`]).

use std::sync::Arc;

use smithay::{
    reexports::{
        wayland_protocols_misc::zwp_virtual_keyboard_v1::server::{
            zwp_virtual_keyboard_manager_v1::ZwpVirtualKeyboardManagerV1,
            zwp_virtual_keyboard_v1::{self, ZwpVirtualKeyboardV1},
        },
        wayland_server::{backend::ClientId, Client, DataInit, Dispatch, DisplayHandle, Resource},
    },
    backend::input::{Device, Event, InputEvent, KeyboardKeyEvent},
    input::keyboard::{FilterResult, KeyboardHandle},
    utils::SERIAL_COUNTER,
    wayland::{
        virtual_keyboard::{
            VirtualKeyboardBackend, VirtualKeyboardHandler, VirtualKeyboardManagerGlobalData, VirtualKeyboardSpecialEvent,
            VirtualKeyboardUserData,
        },
        Dispatch2, GlobalData,
    },
};
use tracing::{trace, warn};

use super::{ActiveKeymap, SourceKind, SynthError, SyntheticId};
use crate::{
    client::{client_role, ClientRole},
    hooks::ActivityKind,
    state::Skarn,
};

crate::dispatch::forward_global_dispatch!(Skarn: [ZwpVirtualKeyboardManagerV1: VirtualKeyboardManagerGlobalData]);
crate::dispatch::forward_dispatch!(Skarn: [ZwpVirtualKeyboardManagerV1: GlobalData]);

/// `zwp_virtual_keyboard_v1.key`'s state of a press (the protocol types it as a plain uint).
const PRESSED: u32 = 1;

impl Dispatch<ZwpVirtualKeyboardV1, VirtualKeyboardUserData> for Skarn {
    fn request(
        state: &mut Skarn,
        client: &Client,
        vk: &ZwpVirtualKeyboardV1,
        request: zwp_virtual_keyboard_v1::Request,
        data: &VirtualKeyboardUserData,
        dh: &DisplayHandle,
        init: &mut DataInit<'_, Skarn>,
    ) {
        let (id, typist) = state.virtual_keyboard_source(client, vk);
        if !typist && state.synthetic_flood(id, client.id()) {
            return;
        }
        if !state.virtual_keyboard_admit(id, &request) {
            return;
        }
        // The input method hands a key on: it is the seat's own key coming back, and goes to
        // the application past the input method's grab ([`crate::ime`]).
        if !typist && state.ime_forward(client, &request) {
            return;
        }
        <VirtualKeyboardUserData as Dispatch2<ZwpVirtualKeyboardV1, Skarn>>::request(
            data, state, client, vk, request, dh, init,
        );
    }

    fn destroyed(state: &mut Skarn, client: ClientId, vk: &ZwpVirtualKeyboardV1, data: &VirtualKeyboardUserData) {
        // Smithay releases the keys it holds first, while its source is still known.
        <VirtualKeyboardUserData as Dispatch2<ZwpVirtualKeyboardV1, Skarn>>::destroyed(data, state, client, vk);
        let typist = state.synthetic.typist.keyboard.as_ref() == Some(&vk.id());
        let kind = if typist {
            state.synthetic.typist.keyboard = None;
            SourceKind::Typist
        } else {
            SourceKind::VirtualKeyboard(vk.id())
        };
        if let Some(id) = state.synthetic.source_of(&kind) {
            state.synthetic_unregister(id);
        }
    }
}

impl VirtualKeyboardHandler for Skarn {
    fn process_virtual_keyboard_event(&mut self, event: InputEvent<VirtualKeyboardBackend>) {
        let Some(keyboard) = self.seat.get_keyboard() else {
            return;
        };
        match event {
            InputEvent::Keyboard { event } => {
                let device = Event::device(&event);
                self.synthetic_activate_keymap(&keyboard, device.keymap());
                let source = self.synthetic.keyboard_source(device.id());
                keyboard.input_from_source::<(), _>(
                    source,
                    self,
                    event.key_code(),
                    event.state(),
                    SERIAL_COUNTER.next_serial(),
                    Event::time(&event),
                    |_, _, _| FilterResult::Forward,
                );
            }
            InputEvent::Special(VirtualKeyboardSpecialEvent::Modifiers {
                device,
                mods_depressed,
                mods_latched,
                mods_locked,
                group,
            }) => {
                self.synthetic_activate_keymap(&keyboard, device.keymap());
                keyboard.with_xkb_state(self, |mut context| {
                    context.set_modifier_mask(mods_depressed, mods_latched, mods_locked, group)
                });
            }
            InputEvent::DeviceRemoved { device } => {
                if let Some(source) = self.synthetic.keyboard_sources.remove(&device.id()) {
                    keyboard.release_source(self, source);
                }
            }
            // A keymap is activated with the first key typed with it.
            _ => {}
        }
    }
}

impl Skarn {
    /// Puts `keymap` (a virtual keyboard's, `None`: the seat's own) on the seat's keyboard, unless
    /// it is there already. The configured keymap's lock modifiers and layout group are kept for
    /// [`Skarn::synthetic_restore_keymap`].
    fn synthetic_activate_keymap(&mut self, keyboard: &KeyboardHandle<Skarn>, keymap: Option<Arc<str>>) {
        let Some(keymap) = keymap else {
            self.synthetic_restore_keymap();
            return;
        };
        let saved = match self.synthetic.active_keymap.take() {
            Some(active) if Arc::ptr_eq(&active.keymap, &keymap) => {
                self.synthetic.active_keymap = Some(active);
                return;
            }
            Some(active) => active.seat_mods,
            None => keyboard.modifier_state().serialized,
        };
        if let Err(err) = keyboard.set_keymap_from_string(self, keymap.to_string()) {
            warn!("cannot use a virtual keyboard's keymap: {err:?}");
        }
        self.synthetic.active_keymap = Some(ActiveKeymap { keymap, seat_mods: saved });
    }

    /// Puts the configured keymap back on the seat's keyboard after a virtual keyboard's, with
    /// the lock modifiers and the layout group it had then (the keys held now are kept).
    pub(crate) fn synthetic_restore_keymap(&mut self) {
        let Some(active) = self.synthetic.active_keymap.take() else {
            return;
        };
        let Some(keyboard) = self.seat.get_keyboard() else {
            return;
        };
        let settings = self.keyboard_settings.clone();
        if let Err(err) = keyboard.set_xkb_config(self, settings.xkb_config()) {
            warn!("cannot put the keyboard layout back after a virtual keyboard: {err:?}");
            return;
        }
        let now = keyboard.modifier_state().serialized;
        let seat = active.seat_mods;
        keyboard.with_xkb_state(self, |mut context| {
            context.set_modifier_mask(now.depressed, now.latched, seat.locked, seat.layout_effective)
        });
    }

    /// The source of virtual keyboard `vk` of `client`, registered at its first request, and
    /// whether it is the typist's.
    fn virtual_keyboard_source(&mut self, client: &Client, vk: &ZwpVirtualKeyboardV1) -> (SyntheticId, bool) {
        let typist = matches!(client_role(client), Some(ClientRole::Typist));
        let kind = if typist {
            // The typist makes one keyboard per connection; a keyboard it made before is gone
            // with its connection, and `destroyed` forgot it.
            self.synthetic.typist.keyboard = Some(vk.id());
            SourceKind::Typist
        } else {
            SourceKind::VirtualKeyboard(vk.id())
        };
        let id = match self.synthetic.source_of(&kind) {
            Some(id) => id,
            None => self.synthetic_register(kind),
        };
        (id, typist)
    }

    /// Whether `request` of virtual keyboard `id` goes on to Smithay: the gate, the keys it
    /// holds and the activity it is (see the [module docs](self)). Updates what it holds.
    fn virtual_keyboard_admit(&mut self, id: SyntheticId, request: &zwp_virtual_keyboard_v1::Request) -> bool {
        let gate = self.synthetic_gate();
        let Some(source) = self.synthetic.sources.get_mut(&id) else {
            return false;
        };
        let typist = source.kind == SourceKind::Typist;
        match *request {
            zwp_virtual_keyboard_v1::Request::Key { key, state, .. } => {
                if state == PRESSED {
                    if let Err(reason) = gate {
                        self.synthetic_dropped(id, SynthError::Blocked(reason));
                        return false;
                    }
                    if !source.vk_keys.contains(&key) {
                        source.vk_keys.push(key);
                    }
                } else if let Some(index) = source.vk_keys.iter().position(|held| *held == key) {
                    // A release of a key it holds always goes through: the client needs it.
                    source.vk_keys.remove(index);
                } else {
                    trace!(id, key, "virtual keyboard release of a key it does not hold: dropped");
                    return false;
                }
            }
            zwp_virtual_keyboard_v1::Request::Modifiers {
                mods_depressed,
                mods_latched,
                mods_locked,
                ..
            } => {
                if mods_depressed | mods_latched | mods_locked != 0 {
                    if let Err(reason) = gate {
                        self.synthetic_dropped(id, SynthError::Blocked(reason));
                        return false;
                    }
                }
                source.vk_mods = mods_depressed | mods_latched != 0;
            }
            // The keymap and the destructor are no input.
            _ => return true,
        }
        self.synthetic_delivered(id);
        if !typist {
            self.on_user_activity(ActivityKind::Key);
        }
        true
    }
}
