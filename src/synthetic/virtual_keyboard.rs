//! `zwp_virtual_keyboard_v1` behind the synthetic-input gate (02 §13.7).
//!
//! Smithay implements the protocol: a client uploads a keymap of its own and its keys go
//! straight to the `wl_keyboard`s of the focused client, with Smithay switching that client
//! between the virtual keymap and the seat's as keys from either arrive. Skarn owns the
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
//! These keys never pass the key filter, so they never fire binds (02 §13.2 rule 6). Smithay
//! does nothing when a virtual keyboard goes away with keys down, which would leave them down in
//! the focused application: a keyboard destroyed holding keys (its client died, say) makes the
//! core bounce the keyboard focus at its next refresh ([`Skarn::synthetic_refresh`]), which
//! tells the client its keys are up.

use smithay::{
    reexports::{
        wayland_protocols_misc::zwp_virtual_keyboard_v1::server::{
            zwp_virtual_keyboard_manager_v1::ZwpVirtualKeyboardManagerV1,
            zwp_virtual_keyboard_v1::{self, ZwpVirtualKeyboardV1},
        },
        wayland_server::{
            backend::ClientId, delegate_dispatch, delegate_global_dispatch, Client, DataInit, Dispatch, DisplayHandle,
            Resource,
        },
    },
    wayland::virtual_keyboard::{
        VirtualKeyboardManagerGlobalData, VirtualKeyboardManagerState, VirtualKeyboardUserData,
    },
};
use tracing::trace;

use super::{SourceKind, SynthError, SyntheticId};
use crate::{
    client::{client_role, ClientRole},
    hooks::ActivityKind,
    state::Skarn,
};

delegate_global_dispatch!(Skarn: [ZwpVirtualKeyboardManagerV1: VirtualKeyboardManagerGlobalData] => VirtualKeyboardManagerState);
delegate_dispatch!(Skarn: [ZwpVirtualKeyboardManagerV1: ()] => VirtualKeyboardManagerState);

/// `zwp_virtual_keyboard_v1.key`'s state of a press (the protocol types it as a plain uint).
const PRESSED: u32 = 1;

impl Dispatch<ZwpVirtualKeyboardV1, VirtualKeyboardUserData<Skarn>> for Skarn {
    fn request(
        state: &mut Skarn,
        client: &Client,
        vk: &ZwpVirtualKeyboardV1,
        request: zwp_virtual_keyboard_v1::Request,
        data: &VirtualKeyboardUserData<Skarn>,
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
        <VirtualKeyboardManagerState as Dispatch<ZwpVirtualKeyboardV1, VirtualKeyboardUserData<Skarn>, Skarn>>::request(
            state, client, vk, request, data, dh, init,
        );
    }

    fn destroyed(
        state: &mut Skarn,
        _client: ClientId,
        vk: &ZwpVirtualKeyboardV1,
        _data: &VirtualKeyboardUserData<Skarn>,
    ) {
        let typist = state.synthetic.typist.keyboard.as_ref() == Some(&vk.id());
        let kind = if typist {
            state.synthetic.typist.keyboard = None;
            SourceKind::Typist
        } else {
            SourceKind::VirtualKeyboard(vk.id())
        };
        let Some(id) = state.synthetic.source_of(&kind) else {
            return;
        };
        if state.synthetic.sources.get(&id).is_some_and(|source| source.vk_held()) {
            state.synthetic.bounce_pending = true;
        }
        state.synthetic_unregister(id);
    }
}

impl Skarn {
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
