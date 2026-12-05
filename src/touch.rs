//! Touchscreens.
//!
//! A touchscreen says where on itself a finger is, so it is laid over one output
//! ([`crate::config::devices::mapped_output`], [`lay_over`], which turns with the output: the
//! glass is glued to the panel). What a finger then does depends on what it lands on
//! ([`landing`]):
//!
//! * **An application's surface.** The finger is the application's, as `wl_touch`: it focuses
//!   and raises the window as a click does, and every finger that joins it goes to the same
//!   surface until the last one lifts (two fingers pinch one window, wherever the second lands),
//!   which is what Smithay's touch grab does.
//! * **Anything of Skarn's own** (the panel, a title bar or border, the bare desktop), or
//!   anything at all while the pointer is held by a grab (a menu, one of Skarn's dialogs, a
//!   window being moved): the finger is the pointer with its left button down. Those take a
//!   pointer, and so a title bar is dragged and a menu dismissed by a finger as by a mouse. One
//!   finger at a time: a pointer has one position, and a second finger does nothing.
//!
//! A client may answer a finger with `xdg_toplevel.move` or `.resize` (a header bar the
//! application draws itself). Moving and resizing are the pointer's grabs, so the finger changes
//! sides ([`Skarn::touch_grab_start`]): the client is told its touches are cancelled, as the
//! protocol has it for a touch the compositor takes for itself, and the finger goes on as the
//! pointer.
//!
//! No cursor is drawn after a finger pointed, until a mouse moves ([`TouchState::hides_cursor`]).
//!
//! The seat has `wl_touch` only while a touchscreen is plugged in ([`Skarn::touch_set_present`]):
//! toolkits take the capability for "this machine is touched" and grow their controls.

use std::collections::HashMap;

use smithay::{
    backend::input::{AbsolutePositionEvent, ButtonState, Device, Event, InputBackend, InputTime, TouchEvent, TouchSlot},
    input::{
        pointer::{ButtonEvent, GrabStartData as PointerGrabStartData, MotionEvent as PointerMotionEvent},
        touch::{DownEvent, MotionEvent, UpEvent},
    },
    output::Output,
    reexports::wayland_server::{protocol::wl_surface::WlSurface, Resource},
    utils::{Logical, Point, Rectangle, Serial, Transform, SERIAL_COUNTER},
};
use tracing::{debug, info};

use crate::{
    config::devices::{mapped_output, AbsoluteKind},
    hooks::ActivityKind,
    input::InputSource,
    state::Skarn,
};

const BTN_LEFT: u32 = 0x110;

/// What libinput is asked to scale a device's own range to, to have it as a fraction.
const RANGE: i32 = 1 << 20;

/// Where the point `at` of a device (0 … 1 across it and down it) is on the outputs, the device
/// being laid over the output at `geometry`, which shows its picture turned by `transform`: the
/// device is not turned with the picture, so its corner is the picture's turned corner.
pub fn lay_over(at: (f64, f64), transform: Transform, geometry: Rectangle<i32, Logical>) -> Point<f64, Logical> {
    let at = (at.0.clamp(0.0, 1.0), at.1.clamp(0.0, 1.0));
    // The panel as it was built, before the output turned it.
    let built = transform.invert().transform_size(geometry.size).to_f64();
    let point = Point::<f64, Logical>::from((at.0 * built.w, at.1 * built.h));
    transform.transform_point_in(point, &built) + geometry.loc.to_f64()
}

/// An event's position as a fraction of its device.
pub(crate) fn fraction<B: InputBackend, E: AbsolutePositionEvent<B>>(event: &E) -> (f64, f64) {
    (
        event.x_transformed(RANGE) / f64::from(RANGE),
        event.y_transformed(RANGE) / f64::from(RANGE),
    )
}

/// Where a finger that goes down goes, see the [module docs](self).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Landing {
    /// To the application, as `wl_touch`.
    Client,
    /// It is the pointer, its left button held.
    Pointer,
    /// Nowhere.
    Dropped,
}

/// Where a finger that goes down goes: `on_client` fingers are an application's already,
/// `as_pointer` says one is the pointer, `pointer_busy` that the pointer is held (a grab, an
/// open menu of the panel's), `over_surface` that the finger is on a client's surface.
pub fn landing(on_client: usize, as_pointer: bool, pointer_busy: bool, over_surface: bool) -> Landing {
    if on_client > 0 {
        Landing::Client
    } else if as_pointer {
        Landing::Dropped
    } else if pointer_busy || !over_surface {
        Landing::Pointer
    } else {
        Landing::Client
    }
}

/// Where a finger that is down goes.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Route {
    /// To the application: the serial it went down with, and where it is.
    Client { serial: Serial, location: Point<f64, Logical> },
    Pointer,
    Dropped,
}

/// The fingers that are down.
#[derive(Debug, Default)]
pub struct TouchState {
    slots: HashMap<TouchSlot, Route>,
    /// A `wl_touch` event went out since the last frame.
    unframed: bool,
    /// A finger was the last thing to point: no cursor is drawn ([`Skarn::refresh_cursor_status`]).
    pub hides_cursor: bool,
    /// A touchscreen is plugged in.
    plugged: bool,
    /// The remote desktop sessions that may touch ([`Skarn::touch_set_virtual`]).
    virtual_screens: usize,
}

impl TouchState {
    fn on_client(&self) -> usize {
        self.slots
            .values()
            .filter(|route| matches!(route, Route::Client { .. }))
            .count()
    }

    /// How many fingers are down, wherever they go.
    #[cfg(test)]
    pub fn fingers(&self) -> usize {
        self.slots.len()
    }
}

impl Skarn {
    /// Touchscreens are there (`present`) or the last one went: the seat has `wl_touch` only
    /// with one, plugged in or a remote desktop session's.
    pub(crate) fn touch_set_present(&mut self, present: bool) {
        self.touch.plugged = present;
        self.touch_offer();
    }

    /// A remote desktop session that may touch began (`added`) or ended: while there is one the
    /// seat has `wl_touch` as with a touchscreen plugged in.
    pub(crate) fn touch_set_virtual(&mut self, added: bool) {
        let screens = &mut self.touch.virtual_screens;
        *screens = if added { *screens + 1 } else { screens.saturating_sub(1) };
        self.touch_offer();
    }

    fn touch_offer(&mut self) {
        let present = self.touch.plugged || self.touch.virtual_screens > 0;
        match (present, self.seat.get_touch().is_some()) {
            (true, false) => {
                self.seat.add_touch();
                info!("the seat has a touchscreen: wl_touch offered");
            }
            (false, true) => {
                self.touch_cancel_all();
                self.seat.remove_touch();
                info!("the last touchscreen is gone: wl_touch withdrawn");
            }
            _ => {}
        }
    }

    /// The output the touchscreen or tablet called `device` is laid over.
    pub(crate) fn absolute_output(&self, device: &str, kind: AbsoluteKind) -> Option<Output> {
        let outputs: Vec<Output> = self.space.outputs().cloned().collect();
        let names: Vec<String> = outputs.iter().map(Output::name).collect();
        let names: Vec<&str> = names.iter().map(String::as_str).collect();
        let name = mapped_output(&self.config.input, device, kind, &names)?.to_owned();
        outputs.into_iter().find(|output| output.name() == name)
    }

    /// Where the point `at` (a fraction) of the touchscreen or tablet called `device` is.
    pub(crate) fn absolute_location(&self, device: &str, kind: AbsoluteKind, at: (f64, f64)) -> Option<Point<f64, Logical>> {
        let output = self.absolute_output(device, kind)?;
        let geometry = self.space.output_geometry(&output)?;
        // A tablet lies on the desk whichever way the screen is turned.
        let transform = match kind {
            AbsoluteKind::Touchscreen => output.current_transform(),
            AbsoluteKind::Tablet => Transform::Normal,
        };
        let location = lay_over(at, transform, geometry);
        Some(match kind {
            // A finger touches what the screen shows under it, which on a zoomed output is not
            // what lies there. A pen moves the pointer, and the zoom follows the pointer.
            AbsoluteKind::Touchscreen => self.zoom_unmap(&output, location),
            AbsoluteKind::Tablet => location,
        })
    }

    pub(crate) fn on_touch_down<B: InputBackend>(&mut self, event: B::TouchDownEvent) {
        let device = event.device().name();
        let Some(location) = self.absolute_location(&device, AbsoluteKind::Touchscreen, fraction::<B, _>(&event)) else {
            return;
        };
        self.touch_down(event.slot(), location, event.time().millis(), InputSource::Physical);
    }

    pub(crate) fn on_touch_motion<B: InputBackend>(&mut self, event: B::TouchMotionEvent) {
        let device = event.device().name();
        let Some(location) = self.absolute_location(&device, AbsoluteKind::Touchscreen, fraction::<B, _>(&event)) else {
            return;
        };
        self.touch_motion(event.slot(), location, event.time().millis(), InputSource::Physical);
    }

    pub(crate) fn on_touch_up<B: InputBackend>(&mut self, event: B::TouchUpEvent) {
        self.touch_up(event.slot(), event.time().millis(), InputSource::Physical);
    }

    pub(crate) fn on_touch_cancel<B: InputBackend>(&mut self, event: B::TouchCancelEvent) {
        self.touch_cancel(event.slot(), event.time().millis(), InputSource::Physical);
    }

    /// Whether the pointer is not free to be left alone by a finger or a pen: something holds
    /// it, or a menu of the panel's waits for the click outside that closes it.
    pub(crate) fn pointer_busy(&self) -> bool {
        self.pointer.is_grabbed() || self.panel.host.dragging() || self.panel.host.closes_on_outside_press()
    }

    /// A finger (`slot`) went down at `location` (global logical coordinates).
    pub(crate) fn touch_down(&mut self, slot: TouchSlot, location: Point<f64, Logical>, time_msec: u32, source: InputSource) {
        if !self.pointer_input_allowed(source, ActivityKind::Pointer) {
            return;
        }
        let Some(touch) = self.seat.get_touch() else {
            return;
        };
        // A finger that is down twice lifted in between.
        if self.touch.slots.contains_key(&slot) {
            self.touch_up(slot, time_msec, source);
        }
        let location = self.clamp_to_layout(location);
        if !self.touch.hides_cursor {
            self.touch.hides_cursor = true;
            self.refresh_cursor_status();
        }
        // What the finger hits is what the panel shows now.
        self.panel_before_pointer(source);
        let as_pointer = self.touch.slots.values().any(|route| *route == Route::Pointer);
        let landing = landing(
            self.touch.on_client(),
            as_pointer,
            self.pointer_busy(),
            self.surface_under(location).is_some(),
        );
        debug!(?slot, ?location, ?landing, "finger down");
        match landing {
            Landing::Client => {
                let serial = SERIAL_COUNTER.next_serial();
                // The first finger on a window is a click on it.
                if self.touch.on_client() == 0 {
                    self.update_keyboard_focus(location, serial);
                }
                let focus = self.surface_under(location);
                self.touch.slots.insert(slot, Route::Client { serial, location });
                touch.down(
                    self,
                    focus,
                    &DownEvent {
                        slot,
                        location,
                        serial,
                        time: InputTime::from_millis(time_msec),
                    },
                );
                self.touch.unframed = true;
                self.finish_seat_input();
            }
            Landing::Pointer => {
                self.touch.slots.insert(slot, Route::Pointer);
                // (A pointer a client holds locked stays where it is, and is clicked there.)
                let _ = self.move_pointer_to(location, time_msec);
                self.pointer_button(BTN_LEFT, ButtonState::Pressed, time_msec, source);
            }
            Landing::Dropped => {
                self.touch.slots.insert(slot, Route::Dropped);
            }
        }
    }

    /// The finger `slot` moved to `location`.
    pub(crate) fn touch_motion(&mut self, slot: TouchSlot, location: Point<f64, Logical>, time_msec: u32, source: InputSource) {
        if !self.pointer_input_allowed(source, ActivityKind::Pointer) {
            return;
        }
        let location = self.clamp_to_layout(location);
        match self.touch.slots.get_mut(&slot) {
            Some(Route::Client { location: at, .. }) => {
                *at = location;
                let Some(touch) = self.seat.get_touch() else {
                    return;
                };
                // (The finger stays its surface's; what is under it now is where a drag drops.)
                let focus = self.surface_under(location);
                touch.motion(
                    self,
                    focus,
                    &MotionEvent {
                        slot,
                        location,
                        time: InputTime::from_millis(time_msec),
                    },
                );
                self.touch.unframed = true;
                // A drag's icon is drawn at the pointer, which a finger's drag carries along.
                let carries = self.dnd_icon.is_some()
                    && !self.pointer.is_grabbed()
                    && touch.grab_start_data().is_some_and(|start| start.slot == slot);
                if carries {
                    self.touch_carry_pointer(location, time_msec);
                }
            }
            Some(Route::Pointer) => {
                self.panel_before_pointer(source);
                let _ = self.move_pointer_to(location, time_msec);
                self.finish_seat_input();
            }
            Some(Route::Dropped) | None => {}
        }
    }

    /// The finger `slot` lifted.
    pub(crate) fn touch_up(&mut self, slot: TouchSlot, time_msec: u32, source: InputSource) {
        match self.touch.slots.remove(&slot) {
            Some(Route::Client { .. }) => {
                // A release is always delivered; a person's is something they did.
                let _ = self.pointer_input_allowed(source, ActivityKind::Pointer);
                if let Some(touch) = self.seat.get_touch() {
                    touch.up(
                        self,
                        &UpEvent {
                            slot,
                            serial: SERIAL_COUNTER.next_serial(),
                            time: InputTime::from_millis(time_msec),
                        },
                    );
                    self.touch.unframed = true;
                }
                self.finish_seat_input();
            }
            Some(Route::Pointer) => self.pointer_button(BTN_LEFT, ButtonState::Released, time_msec, source),
            Some(Route::Dropped) | None => {}
        }
    }

    /// What the fingers did since the last frame belongs together.
    pub(crate) fn touch_frame(&mut self) {
        if !std::mem::take(&mut self.touch.unframed) {
            return;
        }
        if let Some(touch) = self.seat.get_touch() {
            touch.frame(self);
        }
    }

    /// The finger `slot` is no finger after all (a palm). `wl_touch` has one cancel, for every
    /// finger its client has, so the others of the application's go with it.
    pub(crate) fn touch_cancel(&mut self, slot: TouchSlot, time_msec: u32, source: InputSource) {
        match self.touch.slots.get(&slot).copied() {
            Some(Route::Client { .. }) => {
                self.touch_cancel_clients();
                self.touch.slots.remove(&slot);
            }
            Some(Route::Pointer) => {
                self.touch.slots.remove(&slot);
                self.pointer_button(BTN_LEFT, ButtonState::Released, time_msec, source);
            }
            Some(Route::Dropped) | None => {
                self.touch.slots.remove(&slot);
            }
        }
    }

    /// The applications hear no more of the fingers they have; the fingers do nothing until
    /// they lift.
    fn touch_cancel_clients(&mut self) {
        let fingers: Vec<(TouchSlot, Point<f64, Logical>)> = self
            .touch
            .slots
            .iter()
            .filter_map(|(slot, route)| match route {
                Route::Client { location, .. } => Some((*slot, *location)),
                _ => None,
            })
            .collect();
        if fingers.is_empty() {
            return;
        }
        for route in self.touch.slots.values_mut() {
            if matches!(route, Route::Client { .. }) {
                *route = Route::Dropped;
            }
        }
        self.touch.unframed = false;
        let Some(touch) = self.seat.get_touch() else {
            return;
        };
        // Smithay cancels what has happened since the last frame, in place of that frame: a
        // finger that rests is first said to be where it is.
        let time = InputTime::from_millis(self.clock.now().as_millis());
        for (slot, location) in fingers {
            touch.motion(self, None, &MotionEvent { slot, location, time });
        }
        touch.cancel(self);
    }

    /// Every finger is forgotten (the session locked, the last touchscreen went): the
    /// applications' are cancelled, the pointer's lets its button go.
    pub(crate) fn touch_cancel_all(&mut self) {
        self.touch_cancel_clients();
        let was_pointer = self.touch.slots.values().any(|route| *route == Route::Pointer);
        for route in self.touch.slots.values_mut() {
            *route = Route::Dropped;
        }
        if was_pointer {
            let time = self.clock.now().as_millis();
            self.pointer_button(BTN_LEFT, ButtonState::Released, time, InputSource::Physical);
        }
    }

    /// The pointer goes to `location` unseen by any client.
    fn touch_carry_pointer(&mut self, location: Point<f64, Logical>, time_msec: u32) {
        let pointer = self.pointer.clone();
        pointer.motion(
            self,
            None,
            &PointerMotionEvent {
                location,
                serial: SERIAL_COUNTER.next_serial(),
                time: InputTime::from_millis(time_msec),
            },
        );
        pointer.frame(self);
        self.schedule_repaint_all();
    }

    /// A client asks with `serial` to have `surface`'s window moved or resized, and `serial` is
    /// no click's: if it is a finger's going down on that client, the finger becomes the pointer
    /// with its left button held (see the [module docs](self)), and what a pointer's grab starts
    /// from is returned.
    pub(crate) fn touch_grab_start(&mut self, surface: &WlSurface, serial: Serial) -> Option<PointerGrabStartData<Skarn>> {
        let touch = self.seat.get_touch()?;
        let (slot, location) = self.touch.slots.iter().find_map(|(slot, route)| match route {
            Route::Client { serial: down, location } if *down == serial => Some((*slot, *location)),
            _ => None,
        })?;
        let start = touch.grab_start_data()?;
        let (focus, _) = start.focus.as_ref()?;
        if !focus.id().same_client_as(&surface.id()) || self.pointer.is_grabbed() {
            return None;
        }
        debug!(?slot, ?location, "a finger takes the pointer for a move or resize");
        self.touch_cancel_clients();
        self.touch.slots.insert(slot, Route::Pointer);
        let time = self.clock.now().as_millis();
        self.touch_carry_pointer(location, time);
        // The pointer holds the button the grab ends with; no client has the pointer to see it.
        let pointer = self.pointer.clone();
        pointer.button(
            self,
            &ButtonEvent {
                button: BTN_LEFT,
                state: ButtonState::Pressed,
                serial: SERIAL_COUNTER.next_serial(),
                time: InputTime::from_millis(time),
            },
        );
        pointer.frame(self);
        Some(PointerGrabStartData {
            focus: None,
            button: BTN_LEFT,
            location,
        })
    }

    /// The cursor a finger hid shows again.
    pub(crate) fn touch_show_cursor(&mut self) {
        if self.touch.hides_cursor {
            self.touch.hides_cursor = false;
            self.refresh_cursor_status();
        }
    }

    /// A mouse, or anything else that is a pointer, was used: the cursor a finger hid shows
    /// again, and the pointer has its focus back from a pen ([`crate::tablet`]).
    pub(crate) fn pointer_taken_back(&mut self) {
        self.touch_show_cursor();
        if self.tablet.over_client() {
            self.tablet_set_over_client(false);
            // (A button of the mouse's is pressed on what is under the pointer.)
            self.refresh_pointer_focus();
        }
    }
}

#[cfg(test)]
mod tests;
