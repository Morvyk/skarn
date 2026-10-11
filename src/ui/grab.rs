//! The keyboard and pointer grabs of a session of dialogs ([`super`]): while one of Skarn's
//! dialogs is up, every key and pointer event is the dialogs', and no client has the keyboard
//! focus or the pointer.
//!
//! The grabs replace whatever held the seat when the first dialog appeared: an interactive move
//! or resize ends where it is, a drag is cancelled, a menu loses its grab (the menu itself is
//! closed when the session starts). A focus change asked for while they hold the keyboard (a
//! window that maps, a launcher, the window under one that closed) is not applied but kept, and
//! applied when the last dialog closes. Clients cannot take the seat back: menus cannot grab and
//! interactive moves and resizes do not start while dialogs are up ([`crate::shell`]), minimizing
//! a window leaves the grabs alone, a drag cannot start (the grabs hold serials no client is
//! sent, see [`take_pointer`]), and should anything else replace one of the grabs,
//! `Skarn::ui_apply` sets it again at once.
//!
//! # Locks
//!
//! Smithay calls every grab callback with the keyboard's or the pointer's internal lock held,
//! so a call on a `KeyboardHandle` or a `PointerHandle` from one would deadlock. The callbacks
//! keep the pointer's position and buttons up to date through the inner handles they are given
//! and otherwise only change the [`Ui`](super::Ui); what that leaves to do waits for
//! `Skarn::ui_apply` (see [`in_grab`]).

use smithay::{
    backend::input::KeyState,
    input::{
        keyboard::{
            GrabStartData as KeyboardGrabStartData, KeyboardGrab, KeyboardHandle, KeyboardInnerHandle, Keycode,
            ModifiersState,
        },
        pointer::{
            AxisFrame, ButtonEvent, Focus, GestureHoldBeginEvent, GestureHoldEndEvent, GesturePinchBeginEvent,
            GesturePinchEndEvent, GesturePinchUpdateEvent, GestureSwipeBeginEvent, GestureSwipeEndEvent,
            GestureSwipeUpdateEvent, GrabStartData as PointerGrabStartData, MotionEvent, PointerGrab, PointerHandle,
            PointerInnerHandle, RelativeMotionEvent,
        },
        dnd::{DnDGrab, DndFocus, DndGrabHandler},
        SeatHandler,
    },
    reexports::wayland_server::protocol::{wl_data_source::WlDataSource, wl_surface::WlSurface},
    utils::{Logical, Point, Serial},
    wayland::{
        seat::WaylandFocus,
        selection::data_device::DataDeviceHandler,
    },
};

use super::{RepeatInfo, UiKey};
use crate::state::{KeyboardFocusTarget, Skarn};

/// Takes the keyboard from the clients with `grab`: whatever grab held it ends (a menu's), the
/// client with the focus is sent `leave` with the serial `leave`, and `grab` holds the keyboard
/// under `serial`, which no client is sent (see [`take_pointer`]).
pub(crate) fn take_keyboard<D, G>(data: &mut D, keyboard: &KeyboardHandle<D>, grab: G, leave: Serial, serial: Serial)
where
    D: SeatHandler + 'static,
    G: KeyboardGrab<D> + 'static,
{
    keyboard.unset_grab(data);
    keyboard.set_focus(data, None, leave);
    keyboard.set_grab(data, grab, serial);
}

/// Takes the pointer from the clients with a grab `grab` makes, at `time`.
///
/// A drag in progress is cancelled first. Replacing its grab ends it as a released button
/// would, which drops what is dragged on the window under the pointer when that window took
/// the offer; with no window under it any more, there is nothing to drop on.
///
/// The client with the pointer is sent `leave` with the serial `leave`, and the grab holds the
/// pointer under `serial`, which no client is sent. A client may start a drag, which takes the
/// pointer, with the serial of the pointer's grab (`wl_data_device.start_drag` asks for no
/// more), and a client learns every serial it is sent an event with: the leave's must not be
/// the grab's. So the grab takes the pointer twice: under `leave`, which sends the leave, then
/// under `serial`. The first one's end is the end of a dialogs' grab like any other (`Ui` asks
/// for a regrab, which finds the second in place).
pub(crate) fn take_pointer<D, G>(
    data: &mut D,
    pointer: &PointerHandle<D>,
    grab: impl Fn() -> G,
    leave: Serial,
    serial: Serial,
    time: u32,
) where
    D: DataDeviceHandler + DndGrabHandler + 'static,
    <D as SeatHandler>::PointerFocus: WaylandFocus + DndFocus<D>,
    G: PointerGrab<D> + 'static,
{
    // A client's drag: its source is the client's data source, or its surface for a drag
    // within the client.
    let dragging = |grab: &dyn PointerGrab<D>| {
        grab.is::<DnDGrab<D, WlDataSource, D::PointerFocus>>() || grab.is::<DnDGrab<D, WlSurface, D::PointerFocus>>()
    };
    if pointer.with_grab(|_, grab| dragging(grab)).unwrap_or(false) {
        let location = pointer.current_location();
        pointer.motion(
            data,
            None,
            &MotionEvent {
                location,
                serial: leave,
                time: smithay::backend::input::InputTime::from_millis(time),
            },
        );
    }
    pointer.set_grab(data, grab(), leave, Focus::Clear);
    pointer.set_grab(data, grab(), serial, Focus::Keep);
}

/// How much further than a client the wheel scrolls a dialog: a notch moves a client 15
/// logical pixels ([`crate::input`]), a dialog 45, a third of a window tile.
const WHEEL_SCALE: f64 = 3.0;

/// Runs `f`, the part of a grab callback that concerns the dialogs. `f` may only change the
/// `Ui`; what it leaves to do, `Skarn::ui_apply` does once the seat's lock is free: right after
/// the input event, or from the Ui's ping when the callback came from elsewhere.
fn in_grab(data: &mut Skarn, f: impl FnOnce(&mut Skarn)) {
    data.ui.in_grab = true;
    f(data);
    data.ui.in_grab = false;
    data.ui.wake();
}

/// The dialogs' keyboard grab.
pub struct UiKeyboardGrab {
    start_data: KeyboardGrabStartData<Skarn>,
}

impl Default for UiKeyboardGrab {
    fn default() -> Self {
        UiKeyboardGrab {
            start_data: KeyboardGrabStartData { focus: None },
        }
    }
}

impl KeyboardGrab<Skarn> for UiKeyboardGrab {
    fn input(
        &mut self,
        data: &mut Skarn,
        handle: &mut KeyboardInnerHandle<'_, Skarn>,
        keycode: Keycode,
        state: KeyState,
        _modifiers: Option<ModifiersState>,
        _serial: Serial,
        _time: smithay::backend::input::InputTime,
    ) {
        // The keyboard filter hands the dialogs the keys pressed while they are up itself
        // (crate::input); what comes here is a modifier going down, which the filter leaves to
        // the keyboard so that its release reaches a client once the dialogs are gone, and the
        // release of a key that went down before. Neither goes to a client.
        let now = data.clock.now().into();
        match state {
            KeyState::Pressed => {
                let key = UiKey::new(keycode, &handle.modifier_state(), &handle.keysym_handle(keycode));
                let general = &data.config.general;
                let repeat = RepeatInfo::new(general.repeat_delay, general.repeat_rate);
                in_grab(data, |data| data.ui.key(&key, now, repeat));
            }
            KeyState::Released => {
                let mods = handle.modifier_state();
                in_grab(data, |data| {
                    data.ui.key_released(keycode);
                    data.ui.modifiers_changed(&mods);
                });
            }
        }
    }

    fn set_focus(
        &mut self,
        data: &mut Skarn,
        _handle: &mut KeyboardInnerHandle<'_, Skarn>,
        focus: Option<KeyboardFocusTarget>,
        _serial: Serial,
    ) {
        // Not while dialogs are up: the focus goes there when the last one closes.
        in_grab(data, |data| data.ui.focus_requested(focus));
    }

    fn start_data(&self) -> &KeyboardGrabStartData<Skarn> {
        &self.start_data
    }

    fn unset(&mut self, data: &mut Skarn) {
        in_grab(data, |data| data.ui.grab_ended());
    }
}

/// The dialogs' pointer grab.
pub struct UiPointerGrab {
    start_data: PointerGrabStartData<Skarn>,
}

impl UiPointerGrab {
    /// A grab of the pointer at `location`.
    pub fn new(location: Point<f64, Logical>) -> Self {
        UiPointerGrab {
            start_data: PointerGrabStartData {
                focus: None,
                button: 0,
                location,
            },
        }
    }
}

impl PointerGrab<Skarn> for UiPointerGrab {
    fn motion(
        &mut self,
        data: &mut Skarn,
        handle: &mut PointerInnerHandle<'_, Skarn>,
        _focus: Option<(WlSurface, Point<f64, Logical>)>,
        event: &MotionEvent,
    ) {
        // No client has the pointer, but it still moves.
        handle.motion(data, None, event);
        in_grab(data, |data| {
            let area = data.ui.host().and_then(|host| data.space.output_geometry(&host));
            data.ui.pointer_motion(event.location, area);
            let spot = data.ui_pointer_spot(event.location);
            data.ui.pointer_spot(spot);
        });
    }

    fn relative_motion(
        &mut self,
        _data: &mut Skarn,
        _handle: &mut PointerInnerHandle<'_, Skarn>,
        _focus: Option<(WlSurface, Point<f64, Logical>)>,
        _event: &RelativeMotionEvent,
    ) {
        // Nowhere: a game under the dialog must not turn its camera.
    }

    fn button(&mut self, data: &mut Skarn, handle: &mut PointerInnerHandle<'_, Skarn>, event: &ButtonEvent) {
        // Reaches no client; keeps the pressed buttons counted.
        handle.button(data, event);
        let now = data.clock.now().into();
        in_grab(data, |data| data.ui.pointer_button(event.button, event.state, now));
    }

    fn axis(&mut self, data: &mut Skarn, _handle: &mut PointerInnerHandle<'_, Skarn>, details: AxisFrame) {
        let delta = details.axis.1 * if details.v120.is_some() { WHEEL_SCALE } else { 1.0 };
        if delta != 0.0 {
            in_grab(data, |data| data.ui.pointer_axis(delta));
        }
    }

    fn frame(&mut self, data: &mut Skarn, handle: &mut PointerInnerHandle<'_, Skarn>) {
        handle.frame(data);
    }

    // Gestures go nowhere while dialogs are up.

    fn gesture_swipe_begin(
        &mut self,
        _data: &mut Skarn,
        _handle: &mut PointerInnerHandle<'_, Skarn>,
        _event: &GestureSwipeBeginEvent,
    ) {
    }

    fn gesture_swipe_update(
        &mut self,
        _data: &mut Skarn,
        _handle: &mut PointerInnerHandle<'_, Skarn>,
        _event: &GestureSwipeUpdateEvent,
    ) {
    }

    fn gesture_swipe_end(
        &mut self,
        _data: &mut Skarn,
        _handle: &mut PointerInnerHandle<'_, Skarn>,
        _event: &GestureSwipeEndEvent,
    ) {
    }

    fn gesture_pinch_begin(
        &mut self,
        _data: &mut Skarn,
        _handle: &mut PointerInnerHandle<'_, Skarn>,
        _event: &GesturePinchBeginEvent,
    ) {
    }

    fn gesture_pinch_update(
        &mut self,
        _data: &mut Skarn,
        _handle: &mut PointerInnerHandle<'_, Skarn>,
        _event: &GesturePinchUpdateEvent,
    ) {
    }

    fn gesture_pinch_end(
        &mut self,
        _data: &mut Skarn,
        _handle: &mut PointerInnerHandle<'_, Skarn>,
        _event: &GesturePinchEndEvent,
    ) {
    }

    fn gesture_hold_begin(
        &mut self,
        _data: &mut Skarn,
        _handle: &mut PointerInnerHandle<'_, Skarn>,
        _event: &GestureHoldBeginEvent,
    ) {
    }

    fn gesture_hold_end(
        &mut self,
        _data: &mut Skarn,
        _handle: &mut PointerInnerHandle<'_, Skarn>,
        _event: &GestureHoldEndEvent,
    ) {
    }

    fn start_data(&self) -> &PointerGrabStartData<Skarn> {
        &self.start_data
    }

    fn unset(&mut self, data: &mut Skarn) {
        in_grab(data, |data| data.ui.grab_ended());
    }
}
