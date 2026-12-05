//! Remote control: `skarn_remote_desktop_manager_v1` and `skarn_remote_session_v1`, the
//! compositor's side of `org.freedesktop.portal.RemoteDesktop`.
//!
//! An application (a remote desktop server, an input sharer, an assistive tool) asks the portal
//! to type, point and touch as the user does. The portal creates one `skarn_remote_session_v1`
//! for it, and Skarn asks the user itself, in a dialog no client can cover or answer
//! ([`crate::ui::consent`]). Nothing is remembered: every session is asked for.
//!
//! # What a session is
//!
//! A session the user allowed is a source of the synthetic-input core
//! ([`SourceKind::Remote`]), so what it sends reaches the seat through the same functions as a
//! virtual keyboard's or pointer's, behind the same gate: while the session is locked or one of
//! Skarn's dialogs is up, presses, motion and scrolling are dropped, and what it held is
//! released. Its keys never fire `[binds]`, and what passes is user activity (someone at a
//! remote desktop is a user, contract A8). Only the devices the user was asked about are
//! served; a request for another is ignored.
//!
//! The portal sends input in two ways. The requests of the session object carry
//! RemoteDesktop's `Notify*` methods. `connect_eis` hands out the socket of a libei connection
//! (`ConnectToEIS`): Skarn is the EIS server on it ([`EiInput`]), offers the devices the session
//! was granted, and feeds what they send to the seat as a source of its own
//! ([`SourceKind::RemoteEis`]), so that a connection that goes releases what it held and
//! nothing else.
//!
//! # Positions
//!
//! Absolute positions of the session's requests are logical pixels inside a target (an output,
//! a window, every output), which is what a screencast stream of the same session shows. A libei
//! connection gets one region for each output instead: its rectangle in the layout, its scale,
//! and the output's name as the mapping id, which is the `mapping_id` of the stream showing that
//! output. Regions cannot be negative, so a layout that reaches left of or above the origin is
//! moved as a whole ([`Skarn::remote_eis_origin`]). The regions follow the layout
//! ([`Skarn::remote_refresh`]), as the keyboard device follows the seat's modifiers and layout
//! group.
//!
//! # Ending
//!
//! The application ends its session (the object is destroyed), or the user does: `stop-sharing`
//! ends every remote control session with every capture ([`Skarn::remote_stop_all`]), and the
//! portal hears `closed`. More than [`FLOOD_LIMIT`](crate::synthetic::FLOOD_LIMIT) events
//! within a second end the session (or the libei connection they came on) too. While a session
//! is allowed, the sharing indicator says so ([`crate::ui::indicator`]).

use std::{
    collections::HashMap,
    os::{fd::AsFd, unix::net::UnixStream},
};

use skarn_protocols::portal::v1::server::{
    skarn_remote_desktop_manager_v1::{self, Device, SkarnRemoteDesktopManagerV1},
    skarn_remote_session_v1::{self, DenyReason, SkarnRemoteSessionV1},
};
use smithay::{
    backend::{
        input::InputEvent,
        libei::{EiInput, EiInputConnection, EiInputEvent, EiInputSeat, EiRegion, ScrollEvent},
    },
    input::keyboard::{Keycode, Keysym, SerializedMods},
    reexports::{
        calloop::RegistrationToken,
        reis::{eis, request::DeviceCapability},
        wayland_server::{
            backend::{ClientId, GlobalId, ObjectId},
            Client, DataInit, Dispatch, DisplayHandle, GlobalDispatch, New, Resource, WEnum,
        },
    },
    utils::{Logical, Point, Rectangle},
};
use tracing::{debug, error, info, trace, warn};

use super::{
    protocol::{strings_fit, ManagerGlobalData},
    ALLOW_UNPRIVILEGED_ENV,
};
use crate::{
    client::{is_portal_client, ClientState},
    hooks::ActivityKind,
    state::Skarn,
    synthetic::{keymap, SourceKind, SynthError, SyntheticId, MAX_TOUCHES},
    ui::{
        consent::{ConsentOutcome, ConsentSpec},
        Cancel, ModalOwner,
    },
};

/// Version of both interfaces, which stays 1 like every interface of the protocol.
const VERSION: u32 = 1;

/// The libei connections one session may have at a time: an application needs one.
pub const MAX_EIS_LINKS: usize = 8;

/// The last key and button codes there are (`KEY_MAX` of the kernel's input event codes): what
/// lies past it is no key, and is ignored.
const CODE_MAX: u32 = 0x2ff;

/// The names of the devices a libei connection is offered.
const EIS_SEAT: &str = "default";
const EIS_KEYBOARD: &str = "Skarn keyboard";
const EIS_POINTER: &str = "Skarn pointer";
const EIS_POINTER_ABSOLUTE: &str = "Skarn absolute pointer";
const EIS_TOUCH: &str = "Skarn touchscreen";

/// Creates the `skarn_remote_desktop_manager_v1` global, for the clients that see the manager.
/// `allow_unprivileged` is the development switch ([`super::allow_unprivileged_portal`]).
pub fn create_remote_global(dh: &DisplayHandle, allow_unprivileged: bool) -> GlobalId {
    dh.create_global::<Skarn, SkarnRemoteDesktopManagerV1, _>(VERSION, ManagerGlobalData { allow_unprivileged })
}

/// The remote control sessions the portal created, by object.
#[derive(Debug, Default)]
pub struct RemoteSessions {
    sessions: HashMap<ObjectId, Session>,
    /// The number of the last libei connection made, for [`SourceKind::RemoteEis`].
    last_link: u32,
    /// The event sources of libei connections that ended from inside their own callback (a
    /// flood): removed by the next [`Skarn::remote_refresh`].
    doomed: Vec<RegistrationToken>,
}

/// One `skarn_remote_session_v1`.
#[derive(Debug)]
struct Session {
    resource: SkarnRemoteSessionV1,
    phase: Phase,
}

/// How far a session is.
#[derive(Debug)]
enum Phase {
    /// The consent dialog is up, or queued, for these devices.
    Asking(Device),
    /// The user allowed it.
    Granted(Granted),
    /// Refused, or ended by Skarn: every request is ignored.
    Over,
}

/// A session the user allowed.
#[derive(Debug)]
struct Granted {
    devices: Device,
    /// The source of what the session's own requests send.
    source: SyntheticId,
    /// The keysyms down (`keyboard_keysym`): each with its key, and the modifiers pressed for
    /// it, which go up with it.
    strokes: Vec<(u32, Keycode, Vec<Keycode>)>,
    /// Its libei connections.
    links: Vec<EisLink>,
}

/// One libei connection of a session.
#[derive(Debug)]
struct EisLink {
    /// Its number ([`SourceKind::RemoteEis`]).
    link: u32,
    /// The source of what it sends.
    source: SyntheticId,
    /// Its event source in the loop.
    token: RegistrationToken,
    /// Its seat, once the handshake is done.
    seat: Option<EiInputSeat>,
    /// The regions its absolute devices were last given.
    regions: Vec<EiRegion>,
    /// Its seat has a keyboard.
    keyboard: bool,
    /// The modifiers and layout group its keyboard was last told; `None` when a keyboard device
    /// was just made, which is told with the next refresh.
    mods: Option<SerializedMods>,
    /// The fingers it has down: the touch id of each, at the index of its slot.
    touches: [Option<u32>; MAX_TOUCHES as usize],
}

impl EisLink {
    /// The slot of the finger `touch_id`, if it is down.
    fn slot(&self, touch_id: u32) -> Option<u32> {
        self.touches
            .iter()
            .position(|held| *held == Some(touch_id))
            .map(|slot| slot as u32)
    }

    /// The slot of the finger `touch_id`: its own while it is down, else the first free one.
    /// `None` when every slot is taken.
    fn take_slot(&mut self, touch_id: u32) -> Option<u32> {
        if let Some(slot) = self.slot(touch_id) {
            return Some(slot);
        }
        let free = self.touches.iter().position(Option::is_none)?;
        self.touches[free] = Some(touch_id);
        Some(free as u32)
    }

    /// The finger `touch_id` is no longer down: the slot it had.
    fn free_slot(&mut self, touch_id: u32) -> Option<u32> {
        let slot = self.slot(touch_id)?;
        self.touches[slot as usize] = None;
        Some(slot)
    }
}

impl RemoteSessions {
    /// The sessions the user allowed and that still run: what the sharing indicator counts.
    pub fn granted(&self) -> usize {
        self.sessions
            .values()
            .filter(|session| matches!(session.phase, Phase::Granted(_)))
            .count()
    }

    /// The source and devices of `session`, if the user allowed it and it still runs.
    fn source(&self, session: &ObjectId) -> Option<(SyntheticId, Device)> {
        match &self.sessions.get(session)?.phase {
            Phase::Granted(granted) => Some((granted.source, granted.devices)),
            _ => None,
        }
    }

    fn granted_mut(&mut self, session: &ObjectId) -> Option<&mut Granted> {
        match &mut self.sessions.get_mut(session)?.phase {
            Phase::Granted(granted) => Some(granted),
            _ => None,
        }
    }

    fn link_mut(&mut self, session: &ObjectId, link: u32) -> Option<&mut EisLink> {
        self.granted_mut(session)?
            .links
            .iter_mut()
            .find(|candidate| candidate.link == link)
    }

    /// Every libei connection there is.
    fn links_mut(&mut self) -> impl Iterator<Item = &mut EisLink> {
        self.sessions
            .values_mut()
            .filter_map(|session| match &mut session.phase {
                Phase::Granted(granted) => Some(granted.links.iter_mut()),
                _ => None,
            })
            .flatten()
    }

    /// The libei connections of every session, for the tests.
    #[cfg(test)]
    pub(crate) fn links(&self) -> usize {
        self.sessions
            .values()
            .map(|session| match &session.phase {
                Phase::Granted(granted) => granted.links.len(),
                _ => 0,
            })
            .sum()
    }
}

impl GlobalDispatch<SkarnRemoteDesktopManagerV1, ManagerGlobalData> for Skarn {
    fn bind(
        _state: &mut Skarn,
        _dh: &DisplayHandle,
        client: &Client,
        resource: New<SkarnRemoteDesktopManagerV1>,
        _data: &ManagerGlobalData,
        init: &mut DataInit<'_, Skarn>,
    ) {
        let manager = init.init(resource, ());
        if is_portal_client(client) {
            debug!(client = ?client.id(), manager = ?manager.id(), "remote desktop manager bound");
        } else {
            let program = client
                .get_data::<ClientState>()
                .and_then(|data| data.program.as_deref());
            error!(
                client = ?client.id(),
                program,
                "{ALLOW_UNPRIVILEGED_ENV}=1: a client other than the portal bound the remote desktop manager"
            );
        }
    }

    fn can_view(client: Client, data: &ManagerGlobalData) -> bool {
        data.can_view(&client)
    }
}

impl Dispatch<SkarnRemoteDesktopManagerV1, ()> for Skarn {
    fn request(
        state: &mut Skarn,
        _client: &Client,
        manager: &SkarnRemoteDesktopManagerV1,
        request: skarn_remote_desktop_manager_v1::Request,
        _data: &(),
        _dh: &DisplayHandle,
        init: &mut DataInit<'_, Skarn>,
    ) {
        use skarn_remote_desktop_manager_v1::{Error, Request};
        let Request::CreateSession {
            id,
            app_id,
            app_name,
            parent_window,
            devices,
        } = request
        else {
            // `destroy`: its sessions stay.
            return;
        };
        let resource = init.init(id, ());
        let strings = [
            ("app_id", app_id.as_str()),
            ("app_name", app_name.as_str()),
            ("parent_window", parent_window.as_str()),
        ];
        if !strings_fit(manager, Error::InvalidString, &strings) {
            return;
        }
        // Unknown bits are ignored, never an error.
        let devices = match devices {
            WEnum::Value(devices) => devices,
            WEnum::Unknown(bits) => Device::from_bits_truncate(bits),
        };
        let session = resource.id();
        if devices.is_empty() {
            debug!(?session, app_id, "a remote control session for no device: refused");
            resource.denied(DenyReason::Unavailable);
            let phase = Phase::Over;
            state.portal.remote.sessions.insert(session, Session { resource, phase });
            return;
        }
        let phase = Phase::Asking(devices);
        state
            .portal
            .remote
            .sessions
            .insert(session.clone(), Session { resource, phase });
        let spec = ConsentSpec {
            app_id,
            app_name,
            parent_window,
            devices,
        };
        state.show_consent_dialog(session, &spec);
    }
}

impl Dispatch<SkarnRemoteSessionV1, ()> for Skarn {
    fn request(
        state: &mut Skarn,
        _client: &Client,
        session: &SkarnRemoteSessionV1,
        request: skarn_remote_session_v1::Request,
        _data: &(),
        _dh: &DisplayHandle,
        _init: &mut DataInit<'_, Skarn>,
    ) {
        use skarn_remote_session_v1::Request;
        match request {
            // The session ends in `destroyed`, which a disconnect reaches as well.
            Request::Destroy => {}
            Request::ConnectEis => state.remote_connect_eis(session),
            input => state.remote_request(session, input),
        }
    }

    fn destroyed(state: &mut Skarn, _client: ClientId, session: &SkarnRemoteSessionV1, _data: &()) {
        let key = session.id();
        state.remote_end(&key, false);
        state.portal.remote.sessions.remove(&key);
        debug!(session = ?key, "remote control session gone");
    }
}

/// `state` as pressed or released, or `None` after the protocol error `invalid_value`.
fn is_pressed(session: &SkarnRemoteSessionV1, state: WEnum<skarn_remote_session_v1::State>) -> Option<bool> {
    match state {
        WEnum::Value(skarn_remote_session_v1::State::Pressed) => Some(true),
        WEnum::Value(skarn_remote_session_v1::State::Released) => Some(false),
        _ => {
            session.post_error(
                skarn_remote_session_v1::Error::InvalidValue,
                format!("{state:?} is not a skarn_remote_session_v1.state"),
            );
            None
        }
    }
}

/// The kind of target a position is in and the target's name, or `None` after a protocol error
/// (`invalid_value` for a kind that does not exist, `invalid_string` for a name too long).
fn checked_target(
    session: &SkarnRemoteSessionV1,
    target: WEnum<skarn_remote_session_v1::Target>,
    name: &str,
) -> Option<skarn_remote_session_v1::Target> {
    use skarn_remote_session_v1::Error;
    let WEnum::Value(target) = target else {
        session.post_error(
            Error::InvalidValue,
            format!("{target:?} is not a skarn_remote_session_v1.target"),
        );
        return None;
    };
    strings_fit(session, Error::InvalidString, &[("name", name)]).then_some(target)
}

impl Skarn {
    /// The user answered the consent dialog of `session` ([`crate::ui::consent`]), or it could
    /// not be shown.
    pub(crate) fn remote_consent_answered(&mut self, session: &ObjectId, outcome: ConsentOutcome) {
        let Some(entry) = self.portal.remote.sessions.get(session) else {
            return;
        };
        let Phase::Asking(devices) = entry.phase else {
            return;
        };
        let resource = entry.resource.clone();
        let phase = match outcome {
            ConsentOutcome::Allow => {
                let source = self.synthetic_register(SourceKind::Remote(session.clone()));
                if devices.contains(Device::Touchscreen) {
                    // Applications create their wl_touch when the seat has one.
                    self.touch_set_virtual(true);
                }
                info!(?session, ?devices, "remote control allowed");
                resource.granted(devices);
                Phase::Granted(Granted {
                    devices,
                    source,
                    strokes: Vec::new(),
                    links: Vec::new(),
                })
            }
            ConsentOutcome::Deny(reason) => {
                info!(?session, ?reason, "remote control refused");
                resource.denied(match reason {
                    Cancel::Dismissed | Cancel::ParentClosed => DenyReason::Dismissed,
                    Cancel::Unavailable => DenyReason::Unavailable,
                });
                Phase::Over
            }
        };
        if let Some(entry) = self.portal.remote.sessions.get_mut(session) {
            entry.phase = phase;
        }
        self.ui_sharing_changed();
    }

    /// Ends `session`, whatever it was doing: its dialog closes without an answer, what it
    /// holds is released and its libei connections are closed. With `closed` the portal is told
    /// that Skarn ended a session the user had allowed. The object stays, inert.
    fn remote_end(&mut self, session: &ObjectId, closed: bool) {
        let Some(entry) = self.portal.remote.sessions.get_mut(session) else {
            return;
        };
        let resource = entry.resource.clone();
        match std::mem::replace(&mut entry.phase, Phase::Over) {
            Phase::Asking(_) => self.ui.remove_owner(ModalOwner::Remote(session.clone())),
            Phase::Granted(granted) => {
                self.synthetic_unregister(granted.source);
                for link in granted.links {
                    self.synthetic_unregister(link.source);
                    // The socket closes with its event source: the application sees the end.
                    self.handle.remove(link.token);
                }
                if granted.devices.contains(Device::Touchscreen) {
                    self.touch_set_virtual(false);
                }
                if closed {
                    resource.closed();
                }
                info!(?session, by_skarn = closed, "remote control ended");
                self.ui_sharing_changed();
            }
            Phase::Over => {}
        }
    }

    /// Ends every remote control session the user allowed (`stop-sharing`), and returns how many
    /// there were. Sessions still asking are left to their dialogs.
    pub(crate) fn remote_stop_all(&mut self) -> usize {
        let granted: Vec<ObjectId> = self
            .portal
            .remote
            .sessions
            .iter()
            .filter(|(_, session)| matches!(session.phase, Phase::Granted(_)))
            .map(|(id, _)| id.clone())
            .collect();
        for session in &granted {
            self.remote_end(session, true);
        }
        granted.len()
    }

    /// One input request of `session`.
    fn remote_request(&mut self, session: &SkarnRemoteSessionV1, request: skarn_remote_session_v1::Request) {
        use skarn_remote_session_v1::Request;
        let key = session.id();
        // Before the answer, after a refusal and after the end nothing is sent, and that is no
        // error: the answer and the requests travel apart.
        let Some((source, devices)) = self.portal.remote.source(&key) else {
            return;
        };
        if self.synthetic_flooded(source) {
            warn!(
                session = ?key,
                "a remote control session sent more than {} events within a second: ending it",
                crate::synthetic::FLOOD_LIMIT
            );
            self.remote_end(&key, true);
            return;
        }
        let allowed = |device: Device| devices.contains(device);
        let (result, activity) = match request {
            Request::PointerMotion { dx, dy } if allowed(Device::Pointer) => {
                (self.synthetic_motion(source, (dx, dy).into()), ActivityKind::Pointer)
            }
            Request::PointerMotionAbsolute {
                target: kind,
                name,
                x,
                y,
            } if allowed(Device::Pointer) => {
                let Some(kind) = checked_target(session, kind, &name) else {
                    return;
                };
                let Some(to) = self.remote_position(kind, &name, (x, y)) else {
                    return;
                };
                (self.synthetic_motion_absolute(source, to), ActivityKind::Pointer)
            }
            Request::PointerButton { button, state } if allowed(Device::Pointer) => {
                let Some(pressed) = is_pressed(session, state) else {
                    return;
                };
                if button > CODE_MAX {
                    return;
                }
                (self.synthetic_button(source, button, pressed), ActivityKind::Pointer)
            }
            Request::PointerAxis { dx, dy, finish } if allowed(Device::Pointer) => {
                let mut result = Ok(());
                if dx != 0.0 || dy != 0.0 {
                    result = self.synthetic_scroll(source, dx, dy, false);
                }
                if finish != 0 && result.is_ok() {
                    result = self.synthetic_scroll_stop(source);
                }
                (result, ActivityKind::Pointer)
            }
            Request::PointerAxisDiscrete { axis, steps } if allowed(Device::Pointer) => {
                let steps = f64::from(steps);
                let (dx, dy) = match axis {
                    WEnum::Value(skarn_remote_session_v1::Axis::Vertical) => (0.0, steps),
                    WEnum::Value(skarn_remote_session_v1::Axis::Horizontal) => (steps, 0.0),
                    _ => {
                        session.post_error(
                            skarn_remote_session_v1::Error::InvalidValue,
                            format!("{axis:?} is not a skarn_remote_session_v1.axis"),
                        );
                        return;
                    }
                };
                (self.synthetic_scroll(source, dx, dy, true), ActivityKind::Pointer)
            }
            Request::KeyboardKeycode { keycode, state } if allowed(Device::Keyboard) => {
                let Some(pressed) = is_pressed(session, state) else {
                    return;
                };
                if keycode > CODE_MAX {
                    return;
                }
                // An xkb keycode is the kernel's code and 8.
                let keycode = Keycode::from(keycode + 8);
                (self.synthetic_key(source, keycode, pressed, false), ActivityKind::Key)
            }
            Request::KeyboardKeysym { keysym, state } if allowed(Device::Keyboard) => {
                let Some(pressed) = is_pressed(session, state) else {
                    return;
                };
                (self.remote_keysym(&key, source, keysym, pressed), ActivityKind::Key)
            }
            Request::TouchDown {
                target: kind,
                name,
                slot,
                x,
                y,
            } if allowed(Device::Touchscreen) => {
                let Some(kind) = checked_target(session, kind, &name) else {
                    return;
                };
                let Some(at) = self.remote_position(kind, &name, (x, y)) else {
                    return;
                };
                let result = self.synthetic_touch(source, slot, at);
                self.touch_frame();
                (result, ActivityKind::Pointer)
            }
            Request::TouchMotion {
                target: kind,
                name,
                slot,
                x,
                y,
            } if allowed(Device::Touchscreen) => {
                let Some(kind) = checked_target(session, kind, &name) else {
                    return;
                };
                // A finger that is not down does not move.
                if !self.synthetic.holds_touch(source, slot) {
                    return;
                }
                let Some(at) = self.remote_position(kind, &name, (x, y)) else {
                    return;
                };
                let result = self.synthetic_touch(source, slot, at);
                self.touch_frame();
                (result, ActivityKind::Pointer)
            }
            Request::TouchUp { slot } if allowed(Device::Touchscreen) => {
                let result = self.synthetic_touch_up(source, slot);
                self.touch_frame();
                (result, ActivityKind::Pointer)
            }
            other => {
                trace!(session = ?key, ?other, "input for a device the session was not granted: ignored");
                return;
            }
        };
        self.remote_delivered(source, result, activity);
    }

    /// What became of one event of `source`: user activity when it reached the seat, a line in
    /// the log (once for each burst) when it was dropped.
    fn remote_delivered(&mut self, source: SyntheticId, result: Result<(), SynthError>, activity: ActivityKind) {
        match result {
            Ok(()) => {
                self.synthetic_delivered(source);
                self.on_user_activity(activity);
            }
            Err(err) => self.synthetic_dropped(source, err),
        }
    }

    /// Presses or releases the key that types `keysym` in the seat's layout now, with the
    /// modifiers its level needs that the session does not hold already; they go up again with
    /// the key. A keysym no key types is ignored.
    fn remote_keysym(
        &mut self,
        session: &ObjectId,
        source: SyntheticId,
        keysym: u32,
        pressed: bool,
    ) -> Result<(), SynthError> {
        let stroke = self.portal.remote.granted_mut(session).and_then(|granted| {
            let index = granted.strokes.iter().position(|(held, ..)| *held == keysym)?;
            Some(granted.strokes.remove(index))
        });
        if !pressed {
            let Some((_, keycode, mods)) = stroke else {
                return Ok(());
            };
            self.synthetic_key(source, keycode, false, false)?;
            for modifier in mods.into_iter().rev() {
                self.synthetic_key(source, modifier, false, false)?;
            }
            return Ok(());
        }
        if let Some(stroke) = stroke {
            if self.synthetic.holds_key(source, stroke.1) {
                // Pressed again while down: nothing new.
                if let Some(granted) = self.portal.remote.granted_mut(session) {
                    granted.strokes.push(stroke);
                }
                return Ok(());
            }
            // Released for it when the gate closed: it is pressed anew.
        }
        let found = self
            .with_seat_keymap(|keymap, layout| keymap::keycode_for(keymap, layout, Keysym::new(keysym)))
            .flatten();
        let Some(found) = found else {
            trace!(?session, keysym, "no key of the layout types the keysym: ignored");
            return Ok(());
        };
        let mods: Vec<Keycode> = found
            .mods
            .into_iter()
            .filter(|modifier| !self.synthetic.holds_key(source, *modifier))
            .collect();
        for modifier in &mods {
            self.synthetic_key(source, *modifier, true, false)?;
        }
        self.synthetic_key(source, found.keycode, true, false)?;
        if let Some(granted) = self.portal.remote.granted_mut(session) {
            granted.strokes.push((keysym, found.keycode, mods));
        }
        Ok(())
    }

    /// The place of `at` (logical pixels inside the target `name` of kind `kind`) in the global
    /// space, kept inside the target. `None` when the target is gone, or not on any output.
    fn remote_position(
        &self,
        kind: skarn_remote_session_v1::Target,
        name: &str,
        at: (f64, f64),
    ) -> Option<Point<f64, Logical>> {
        use skarn_remote_session_v1::Target;
        let area: Rectangle<i32, Logical> = match kind {
            Target::Output => {
                let output = self.space.outputs().find(|output| output.name() == name)?;
                self.space.output_geometry(output)?
            }
            Target::Toplevel => {
                // The client area, as a stream of the window shows it.
                let window = self.capture.toplevel(name)?.window;
                Rectangle::new(self.space.element_location(window)?, window.geometry().size)
            }
            Target::AllOutputs => self.remote_layout()?,
            _ => return None,
        };
        let inside = |at: f64, size: i32| at.clamp(0.0, f64::from((size - 1).max(0)));
        Some(area.loc.to_f64() + Point::from((inside(at.0, area.size.w), inside(at.1, area.size.h))))
    }

    /// The box around every output, as laid out.
    fn remote_layout(&self) -> Option<Rectangle<i32, Logical>> {
        self.space
            .outputs()
            .filter_map(|output| self.space.output_geometry(output))
            .reduce(|all, geometry| all.merge(geometry))
    }

    // ---- libei --------------------------------------------------------------------------------

    /// `connect_eis`: makes a socket pair, serves EIS on one end and sends the other.
    fn remote_connect_eis(&mut self, session: &SkarnRemoteSessionV1) {
        let key = session.id();
        let links = match self.portal.remote.granted_mut(&key) {
            Some(granted) => granted.links.len(),
            None => {
                debug!(session = ?key, "a libei connection for a session that is not allowed: none");
                session.eis_unavailable();
                return;
            }
        };
        if links >= MAX_EIS_LINKS {
            warn!(session = ?key, "a remote control session has {MAX_EIS_LINKS} libei connections already: no more");
            session.eis_unavailable();
            return;
        }
        let made = UnixStream::pair().and_then(|(ours, theirs)| Ok((eis::Context::new(ours)?, theirs)));
        let (context, theirs) = match made {
            Ok(made) => made,
            Err(err) => {
                warn!(session = ?key, "no libei connection: {err}");
                session.eis_unavailable();
                return;
            }
        };
        self.portal.remote.last_link = self.portal.remote.last_link.wrapping_add(1);
        let link = self.portal.remote.last_link;
        let source = self.synthetic_register(SourceKind::RemoteEis(key.clone(), link));
        let owner = key.clone();
        let inserted = self
            .handle
            .insert_source(EiInput::new(context), move |event, connection, state| {
                state.remote_eis_event(&owner, link, event, connection);
            });
        let token = match inserted {
            Ok(token) => token,
            Err(err) => {
                warn!(session = ?key, "no libei connection: {}", err.error);
                self.synthetic_unregister(source);
                session.eis_unavailable();
                return;
            }
        };
        let Some(granted) = self.portal.remote.granted_mut(&key) else {
            return;
        };
        granted.links.push(EisLink {
            link,
            source,
            token,
            seat: None,
            regions: Vec::new(),
            keyboard: false,
            mods: None,
            touches: [None; MAX_TOUCHES as usize],
        });
        debug!(session = ?key, link, "libei connection made");
        // The descriptor is duplicated into the message: ours closes here.
        session.eis(theirs.as_fd());
    }

    /// Something happened on libei connection `link` of `session`.
    fn remote_eis_event(
        &mut self,
        session: &ObjectId,
        link: u32,
        event: EiInputEvent,
        connection: &mut EiInputConnection,
    ) {
        let Some((_, devices)) = self.portal.remote.source(session) else {
            return;
        };
        let Some(source) = self.portal.remote.link_mut(session, link).map(|link| link.source) else {
            // It flooded: its event source goes with the next refresh.
            return;
        };
        match event {
            EiInputEvent::Connected => {
                let regions = self.remote_eis_regions();
                let seat = connection.add_seat(EIS_SEAT);
                let mut keyboard = false;
                if devices.contains(Device::Keyboard) {
                    match seat.add_keyboard(EIS_KEYBOARD, self.keyboard_settings.xkb_config()) {
                        Ok(()) => keyboard = true,
                        Err(err) => warn!(?session, link, "the libei connection gets no keyboard: {err}"),
                    }
                }
                if devices.contains(Device::Pointer) {
                    seat.add_pointer(EIS_POINTER);
                    seat.add_pointer_absolute(EIS_POINTER_ABSOLUTE, &regions);
                }
                if devices.contains(Device::Touchscreen) {
                    seat.add_touch(EIS_TOUCH, &regions);
                }
                debug!(?session, link, ?devices, regions = regions.len(), "libei connection ready");
                if let Some(entry) = self.portal.remote.link_mut(session, link) {
                    entry.seat = Some(seat);
                    entry.regions = regions;
                    entry.keyboard = keyboard;
                }
            }
            EiInputEvent::Disconnected => {
                // Its event source removes itself.
                self.synthetic_unregister(source);
                if let Some(granted) = self.portal.remote.granted_mut(session) {
                    granted.links.retain(|candidate| candidate.link != link);
                }
                debug!(?session, link, "libei connection closed");
            }
            EiInputEvent::Event(event) => {
                if self.synthetic_flooded(source) {
                    warn!(
                        ?session,
                        link,
                        "a libei connection sent more than {} events within a second: closing it",
                        crate::synthetic::FLOOD_LIMIT
                    );
                    self.synthetic_unregister(source);
                    let remote = &mut self.portal.remote;
                    if let Some(granted) = remote.granted_mut(session) {
                        if let Some(index) = granted.links.iter().position(|candidate| candidate.link == link) {
                            let ended = granted.links.remove(index);
                            // Not from inside its own callback.
                            remote.doomed.push(ended.token);
                        }
                    }
                    return;
                }
                self.remote_eis_input(session, link, source, devices, event);
            }
            // No text device is offered: nothing sends these.
            EiInputEvent::TextKeysym { .. } | EiInputEvent::TextUtf8 { .. } => {}
        }
    }

    /// One event of a device of libei connection `link`.
    fn remote_eis_input(
        &mut self,
        session: &ObjectId,
        link: u32,
        source: SyntheticId,
        devices: Device,
        event: InputEvent<EiInput>,
    ) {
        // The devices exist only for what was granted; the check costs nothing.
        let allowed = |device: Device| devices.contains(device);
        let (result, activity) = match event {
            InputEvent::Keyboard { event } if allowed(Device::Keyboard) => {
                if event.key > CODE_MAX {
                    return;
                }
                let pressed = matches!(event.state, eis::keyboard::KeyState::Press);
                let keycode = Keycode::from(event.key + 8);
                (self.synthetic_key(source, keycode, pressed, false), ActivityKind::Key)
            }
            InputEvent::PointerMotion { event } if allowed(Device::Pointer) => {
                let delta = (f64::from(event.dx), f64::from(event.dy)).into();
                (self.synthetic_motion(source, delta), ActivityKind::Pointer)
            }
            InputEvent::PointerMotionAbsolute { event } if allowed(Device::Pointer) => {
                let to = self.remote_eis_place(event.dx_absolute, event.dy_absolute);
                (self.synthetic_motion_absolute(source, to), ActivityKind::Pointer)
            }
            InputEvent::PointerButton { event } if allowed(Device::Pointer) => {
                if event.button > CODE_MAX {
                    return;
                }
                let pressed = matches!(event.state, eis::button::ButtonState::Press);
                (self.synthetic_button(source, event.button, pressed), ActivityKind::Pointer)
            }
            InputEvent::PointerAxis { event } if allowed(Device::Pointer) => {
                let result = match event {
                    ScrollEvent::Delta(scroll) => {
                        self.synthetic_scroll(source, f64::from(scroll.dx), f64::from(scroll.dy), false)
                    }
                    // A notch is 120.
                    ScrollEvent::Discrete(scroll) => self.synthetic_scroll(
                        source,
                        f64::from(scroll.discrete_dx) / 120.0,
                        f64::from(scroll.discrete_dy) / 120.0,
                        true,
                    ),
                    ScrollEvent::Stop(_) | ScrollEvent::Cancel(_) => self.synthetic_scroll_stop(source),
                };
                (result, ActivityKind::Pointer)
            }
            InputEvent::TouchDown { event } if allowed(Device::Touchscreen) => {
                let at = self.remote_eis_place(event.x, event.y);
                let slot = self
                    .portal
                    .remote
                    .link_mut(session, link)
                    .and_then(|link| link.take_slot(event.touch_id));
                let Some(slot) = slot else {
                    trace!(?session, link, "more fingers than slots: ignored");
                    return;
                };
                (self.synthetic_touch(source, slot, at), ActivityKind::Pointer)
            }
            InputEvent::TouchMotion { event } if allowed(Device::Touchscreen) => {
                let at = self.remote_eis_place(event.x, event.y);
                let slot = self
                    .portal
                    .remote
                    .link_mut(session, link)
                    .and_then(|link| link.slot(event.touch_id));
                let Some(slot) = slot.filter(|slot| self.synthetic.holds_touch(source, *slot)) else {
                    return;
                };
                (self.synthetic_touch(source, slot, at), ActivityKind::Pointer)
            }
            InputEvent::TouchUp { event } if allowed(Device::Touchscreen) => {
                let slot = self
                    .portal
                    .remote
                    .link_mut(session, link)
                    .and_then(|link| link.free_slot(event.touch_id));
                let Some(slot) = slot else {
                    return;
                };
                (self.synthetic_touch_up(source, slot), ActivityKind::Pointer)
            }
            InputEvent::TouchCancel { event } if allowed(Device::Touchscreen) => {
                let slot = self
                    .portal
                    .remote
                    .link_mut(session, link)
                    .and_then(|link| link.free_slot(event.touch_id));
                let Some(slot) = slot else {
                    return;
                };
                (self.synthetic_touch_cancel(source, slot), ActivityKind::Pointer)
            }
            InputEvent::TouchFrame { .. } => {
                self.touch_frame();
                return;
            }
            InputEvent::DeviceAdded { device } => {
                // The application bound the keyboard (or got it anew with another keymap): it
                // is told the seat's modifiers and layout group with the next refresh.
                if device.has_capability(DeviceCapability::Keyboard) {
                    if let Some(entry) = self.portal.remote.link_mut(session, link) {
                        entry.mods = None;
                    }
                }
                return;
            }
            // Devices going, and what no device of ours sends.
            _ => return,
        };
        self.remote_delivered(source, result, activity);
    }

    /// How far the regions of the libei connections are moved from the layout: regions cannot be
    /// negative, so a layout that reaches left of or above the origin is moved to it as a whole.
    fn remote_eis_origin(&self) -> Point<i32, Logical> {
        self.remote_layout()
            .map(|layout| Point::from((layout.loc.x.min(0), layout.loc.y.min(0))))
            .unwrap_or_default()
    }

    /// A position a libei device sent (in its regions) in the global space.
    fn remote_eis_place(&self, x: f32, y: f32) -> Point<f64, Logical> {
        Point::from((f64::from(x), f64::from(y))) + self.remote_eis_origin().to_f64()
    }

    /// The regions absolute libei devices point in: one for each output, where it is in the
    /// layout, with its scale and its name (the `mapping_id` of the stream that shows it).
    fn remote_eis_regions(&self) -> Vec<EiRegion> {
        let origin = self.remote_eis_origin();
        let mut regions: Vec<EiRegion> = self
            .space
            .outputs()
            .filter_map(|output| {
                let mut rect = self.space.output_geometry(output)?;
                rect.loc -= origin;
                Some(EiRegion {
                    rect,
                    scale: output.current_scale().fractional_scale() as f32,
                    mapping_id: Some(output.name()),
                })
            })
            .collect();
        // The space lists outputs in the order they were last mapped: by name, the regions only
        // change when the layout does.
        regions.sort_by(|a, b| a.mapping_id.cmp(&b.mapping_id));
        regions
    }

    /// Once per loop turn: the libei connections follow the layout of the outputs (their
    /// regions) and the seat's keyboard (its modifiers and layout group), and those that ended
    /// from inside their own callback leave the loop.
    pub(crate) fn remote_refresh(&mut self) {
        for token in std::mem::take(&mut self.portal.remote.doomed) {
            self.handle.remove(token);
        }
        if self.portal.remote.links_mut().next().is_none() {
            return;
        }
        let regions = self.remote_eis_regions();
        let mods = self
            .seat
            .get_keyboard()
            .map(|keyboard| keyboard.modifier_state().serialized);
        for link in self.portal.remote.links_mut() {
            let Some(seat) = &link.seat else {
                continue;
            };
            if link.regions != regions {
                seat.update_regions(&regions);
                link.regions.clone_from(&regions);
            }
            if !link.keyboard {
                continue;
            }
            if let Some(mods) = mods.filter(|mods| link.mods != Some(*mods)) {
                // Nothing goes out before the application bound the keyboard: the device's
                // arrival asks for it again.
                seat.keyboard_modifiers(mods.depressed, mods.locked, mods.latched, mods.layout_effective);
                link.mods = Some(mods);
            }
        }
    }

    /// The configured keyboard layout changed: the keyboards of the libei connections get the
    /// new keymap (each as a new device, as libei has it).
    pub(crate) fn remote_keymap_changed(&mut self) {
        let config = self.keyboard_settings.xkb_config();
        for link in self.portal.remote.links_mut() {
            let Some(seat) = link.seat.as_ref().filter(|_| link.keyboard) else {
                continue;
            };
            if let Err(err) = seat.add_keyboard(EIS_KEYBOARD, config.clone()) {
                warn!(link = link.link, "a libei keyboard keeps its old keymap: {err}");
            }
        }
    }
}
