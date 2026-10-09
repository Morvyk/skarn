//! One physical chord captured before compositor shortcuts, owned by its requesting connection.
//! The filter still updates xkb and pairs every swallowed press with a swallowed release.
//! Only the owner receives progress; lock, dialogs, VT changes and disconnect cancel the job.
use std::time::Duration;

use super::{server::Handled, ConnId, IpcError, JobId};
use crate::{config::Chord, pointer_binds::PointerChord, state::Skarn, ui::UiKey};
use skarn_ipc::{request::CaptureChordReply, ErrorCode, Event};
use smithay::{
    backend::input::{ButtonState, KeyState},
    input::keyboard::{keysyms, ModifiersState},
    reexports::calloop::timer::{TimeoutAction, Timer},
};

#[derive(Debug)]
pub(crate) struct Capture {
    pub owner: ConnId,
    job: JobId,
    timer: smithay::reexports::calloop::RegistrationToken,
    /// The modifier key pressed last with no other key since: released first, it is the chord
    /// on its own (`Super_L`, a launcher that opens on Super).
    lone: Option<smithay::input::keyboard::Keycode>,
}

fn modifiers(mods: &ModifiersState) -> String {
    [
        (mods.logo, "Super"),
        (mods.ctrl, "Ctrl"),
        (mods.alt, "Alt"),
        (mods.shift, "Shift"),
    ]
    .into_iter()
    .filter_map(|(held, name)| held.then_some(name))
    .collect::<Vec<_>>()
    .join("+")
}

/// Uses the same Latin level-zero fallback and canonicalisation as config binding matching.
fn key_result(key: &UiKey) -> Option<CaptureChordReply> {
    if key.modified.is_modifier_key() || key.raw_latin.is_some_and(|key| key.is_modifier_key()) {
        return None;
    }
    let sym = key.raw_latin.unwrap_or(key.modified);
    let reply = match sym.raw() {
        keysyms::KEY_Escape => CaptureChordReply {
            reason: "cancelled".into(),
            ..Default::default()
        },
        keysyms::KEY_BackSpace | keysyms::KEY_Delete => CaptureChordReply {
            clear: true,
            ..Default::default()
        },
        _ => CaptureChordReply {
            chord: Some(
                Chord {
                    logo: key.mods.logo,
                    ctrl: key.mods.ctrl,
                    alt: key.mods.alt,
                    shift: key.mods.shift,
                    keysym: sym,
                }
                .canonical(),
            ),
            ..Default::default()
        },
    };
    Some(reply)
}

/// The chord of a modifier key released on its own (`key` is its release): the key, with the
/// other modifiers still held (`Ctrl+Super_L`), or `None` when it is no modifier key a bind
/// can be on.
fn lone_modifier(key: &UiKey) -> Option<String> {
    let sym = key
        .raw_latin
        .filter(|sym| sym.is_modifier_key())
        .unwrap_or(key.modified);
    crate::ipc::binds::modifier_key(sym)?;
    let chord = Chord {
        logo: key.mods.logo,
        ctrl: key.mods.ctrl,
        alt: key.mods.alt,
        shift: key.mods.shift,
        keysym: sym,
    };
    Some(crate::ipc::binds::normalise(chord).canonical())
}

impl Skarn {
    pub(crate) fn ipc_capture_chord(&mut self, owner: ConnId) -> Handled {
        if self.is_locked() {
            return Handled::Done(Err(IpcError::new(ErrorCode::Locked, "the session is locked")));
        }
        if self.ipc.chord_capture.is_some() || self.ui.is_modal() || self.pointer.is_grabbed() {
            return Handled::Done(Err(IpcError::new(
                ErrorCode::Busy,
                "a capture, dialog or pointer grab already owns input",
            )));
        }
        let job = self.ipc.new_job(owner);
        let timer =
            match self
                .handle
                .insert_source(Timer::from_duration(Duration::from_secs(10)), move |_, _, state| {
                    if state
                        .ipc
                        .chord_capture
                        .as_ref()
                        .is_some_and(|capture| capture.job == job)
                    {
                        // The timer is being dispatched: completion below must not remove it twice.
                        if let Some(capture) = state.ipc.chord_capture.take() {
                            state.ipc.complete(
                                capture.job,
                                Ok(CaptureChordReply {
                                    reason: "timed out".into(),
                                    ..Default::default()
                                }),
                            );
                        }
                    }
                    TimeoutAction::Drop
                }) {
                Ok(timer) => timer,
                Err(err) => {
                    self.ipc.complete::<CaptureChordReply>(
                        job,
                        Err(IpcError::new(ErrorCode::InternalError, err.error.to_string())),
                    );
                    return Handled::Pending(job);
                }
            };
        self.bind_repeat.stop();
        self.release_binds.clear();
        self.tap_bind = None;
        self.ipc.chord_capture = Some(Capture {
            owner,
            job,
            timer,
            lone: None,
        });
        let mods = self
            .seat
            .get_keyboard()
            .map(|keyboard| keyboard.modifier_state())
            .unwrap_or_default();
        self.ipc.notify_owner(
            owner,
            &Event::ChordCaptureProgress {
                modifiers: modifiers(&mods),
            },
        );
        Handled::Pending(job)
    }

    fn finish_chord_capture(&mut self, reply: CaptureChordReply) {
        if let Some(capture) = self.ipc.chord_capture.take() {
            self.handle.remove(capture.timer);
            self.ipc.complete(capture.job, Ok(reply));
        }
    }

    pub(crate) fn cancel_chord_capture(&mut self, reason: &str) {
        self.finish_chord_capture(CaptureChordReply {
            reason: reason.into(),
            ..Default::default()
        });
    }

    pub(crate) fn capture_chord_key(&mut self, key: &UiKey, state: KeyState) {
        let Some(owner) = self.ipc.chord_capture.as_ref().map(|capture| capture.owner) else {
            return;
        };
        if state == KeyState::Pressed {
            if let Some(reply) = key_result(key) {
                self.finish_chord_capture(reply);
                return;
            }
            // A modifier went down: it is the chord itself if it comes up before any other key.
            if let Some(capture) = self.ipc.chord_capture.as_mut() {
                capture.lone = Some(key.keycode);
            }
        } else if self
            .ipc
            .chord_capture
            .as_ref()
            .is_some_and(|capture| capture.lone == Some(key.keycode))
        {
            if let Some(chord) = lone_modifier(key) {
                self.finish_chord_capture(CaptureChordReply {
                    chord: Some(chord),
                    ..Default::default()
                });
                return;
            }
        }
        self.ipc.notify_owner(
            owner,
            &Event::ChordCaptureProgress {
                modifiers: modifiers(&key.mods),
            },
        );
    }

    pub(crate) fn capture_chord_button(&mut self, button: u32, state: ButtonState) -> bool {
        if state == ButtonState::Released {
            return self.ipc.captured_buttons.remove(&button);
        }
        // A new press after a missing release starts a new pair.
        self.ipc.captured_buttons.remove(&button);
        if self.ipc.chord_capture.is_none() || self.is_locked() {
            return false;
        }
        self.ipc.captured_buttons.insert(button);
        let mods = self
            .seat
            .get_keyboard()
            .map(|keyboard| keyboard.modifier_state())
            .unwrap_or_default();
        // Bare clicks are not valid config chords. Keep capturing and explain in the client.
        if !(mods.logo || mods.ctrl || mods.alt || mods.shift)
            || !crate::pointer_binds::BUTTONS.iter().any(|(_, code)| *code == button)
        {
            return true;
        }
        let chord = PointerChord {
            logo: mods.logo,
            ctrl: mods.ctrl,
            alt: mods.alt,
            shift: mods.shift,
            button,
        }
        .describe();
        self.finish_chord_capture(CaptureChordReply {
            chord: Some(chord),
            ..Default::default()
        });
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use smithay::input::keyboard::{Keycode, Keysym};
    #[test]
    fn a_modifier_released_alone_is_its_own_chord() {
        let key = |sym: Keysym, mods: ModifiersState| UiKey {
            keycode: Keycode::from(133u32),
            modified: sym,
            raw_latin: Some(sym),
            mods,
            text: None,
        };
        // Released: xkb no longer counts it, whatever the state says.
        assert_eq!(
            lone_modifier(&key(Keysym::Super_L, ModifiersState::default())).as_deref(),
            Some("Super_L")
        );
        let held = ModifiersState {
            logo: true,
            ..Default::default()
        };
        assert_eq!(lone_modifier(&key(Keysym::Super_R, held)).as_deref(), Some("Super_R"));
        let ctrl = ModifiersState {
            ctrl: true,
            ..Default::default()
        };
        assert_eq!(
            lone_modifier(&key(Keysym::Super_L, ctrl)).as_deref(),
            Some("Ctrl+Super_L")
        );
        assert_eq!(lone_modifier(&key(Keysym::a, ctrl)), None);
    }

    #[test]
    fn captured_chords_use_the_binding_vocabulary() {
        let mut key = UiKey {
            keycode: Keycode::from(46u32),
            modified: Keysym::L,
            raw_latin: Some(Keysym::l),
            mods: ModifiersState {
                logo: true,
                shift: true,
                caps_lock: true,
                ..Default::default()
            },
            text: Some('L'),
        };
        assert_eq!(key_result(&key).unwrap().chord.as_deref(), Some("Super+Shift+l"));
        assert_eq!(modifiers(&key.mods), "Super+Shift");
        key.raw_latin = Some(Keysym::Super_L);
        key.modified = Keysym::Super_L;
        assert!(key_result(&key).is_none());
        key.raw_latin = Some(Keysym::Escape);
        key.modified = Keysym::Escape;
        assert_eq!(key_result(&key).unwrap().reason, "cancelled");
        key.raw_latin = Some(Keysym::Delete);
        key.modified = Keysym::Delete;
        assert!(key_result(&key).unwrap().clear);
    }
    #[test]
    fn capture_owns_only_physical_input_and_drains_releases() {
        use crate::{
            config::{parse_bind, Action, BindFlags},
            input::{seat_tests::Harness, InputSource},
        };
        let Some(mut h) = Harness::new() else {
            return;
        };
        let bind = parse_bind(
            "Super+L",
            Action::ToggleFullscreen {},
            BindFlags {
                on_release: true,
                ..Default::default()
            },
        )
        .unwrap();
        h.state.binds = vec![bind];
        assert!(matches!(h.state.ipc_capture_chord(ConnId(900)), Handled::Pending(_)));
        h.key(46, KeyState::Pressed, InputSource::Synthetic(100), false);
        h.key(46, KeyState::Released, InputSource::Synthetic(100), false);
        assert!(h.state.ipc.chord_capture.is_some());
        h.key(133, KeyState::Pressed, InputSource::Physical, true);
        h.key(46, KeyState::Pressed, InputSource::Physical, true);
        assert!(h.state.ipc.chord_capture.is_none());
        assert!(
            h.state.release_binds.is_empty(),
            "capture must not arm a release action"
        );
        assert_eq!(h.state.suppressed_keys.len(), 2);
        h.key(46, KeyState::Released, InputSource::Physical, true);
        h.key(133, KeyState::Released, InputSource::Physical, true);
        assert!(h.state.suppressed_keys.is_empty());
        h.key(133, KeyState::Pressed, InputSource::Physical, true);
        h.key(46, KeyState::Pressed, InputSource::Physical, true);
        assert_eq!(h.state.release_binds.len(), 1);
        assert!(matches!(h.state.ipc_capture_chord(ConnId(901)), Handled::Pending(_)));
        assert!(
            h.state.release_binds.is_empty(),
            "starting capture cancels a held action"
        );
        h.state.on_ipc_connection_closed(ConnId(901));
        assert!(h.state.ipc.chord_capture.is_none());
        h.key(46, KeyState::Released, InputSource::Physical, true);
        h.key(133, KeyState::Released, InputSource::Physical, true);
        assert!(h.state.release_binds.is_empty());
    }
}
