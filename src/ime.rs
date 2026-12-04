//! Input methods: `zwp_text_input_v3` for applications and `zwp_input_method_v2` for the input
//! method (fcitx5, ibus), with the keyboard grab and the virtual keyboard it types through.
//!
//! Smithay implements both protocols and ties them to the keyboard focus: the text input of the
//! focused surface is the one the input method serves. What is Skarn's:
//!
//! * **Who may be the input method.** The manager is offered to unsandboxed clients, like the
//!   virtual devices ([`crate::synthetic::may_use_virtual_devices`]), while
//!   `[input] input_method` is on. `zwp_text_input_manager_v3` is offered to every client.
//! * **The keyboard grab.** An input method takes the keyboard while a text field is active, and
//!   every key goes to it instead of the application. Skarn's bindings are matched before the
//!   grab, so they keep working. A menu's grab, Skarn's own dialogs and the lock screen come
//!   first: the input method never takes the keyboard from them (a patch to the vendored
//!   Smithay, see `vendor/smithay/SKARN.md`), it gets it back when they are done, and it loses
//!   it while the session is locked or a dialog of Skarn's is up ([`Skarn::ime_refresh`], run
//!   each turn of the loop and before every key).
//! * **The keys it hands on.** What the input method does not use it types again on a virtual
//!   keyboard of its own. Those keys are the seat's own keys coming back: they go to the
//!   focused application past the grab (which would hand them to the input method for ever)
//!   and without touching the seat's key state, which has them already
//!   ([`Skarn::ime_forward`]).
//! * **The candidate window** (`zwp_input_popup_surface_v2`) is a popup of the surface that has
//!   the text field, placed under the text cursor, or over it where there is no room below,
//!   and kept on the output ([`place_popup`]).

use smithay::{
    backend::input::{InputTime, KeyState, Keycode},
    desktop::{layer_map_for_output, PopupKind, PopupManager},
    input::keyboard::KeyboardHandle,
    reexports::{
        wayland_protocols::wp::text_input::zv3::server::{
            zwp_text_input_manager_v3::ZwpTextInputManagerV3, zwp_text_input_v3::ZwpTextInputV3,
        },
        wayland_protocols_misc::{
            zwp_input_method_v2::server::{
                zwp_input_method_keyboard_grab_v2::ZwpInputMethodKeyboardGrabV2,
                zwp_input_method_manager_v2::{self, ZwpInputMethodManagerV2},
                zwp_input_method_v2::ZwpInputMethodV2,
                zwp_input_popup_surface_v2::ZwpInputPopupSurfaceV2,
            },
            zwp_virtual_keyboard_v1::server::zwp_virtual_keyboard_v1,
        },
        wayland_server::{
            backend::ClientId, protocol::wl_surface::WlSurface, Client, DataInit, Dispatch, DisplayHandle,
        },
    },
    utils::{Logical, Point, Rectangle, Size, SERIAL_COUNTER},
    wayland::{
        input_method::{
            InputMethodHandler, InputMethodKeyboardGrab, InputMethodKeyboardUserData, InputMethodManagerGlobalData,
            InputMethodManagerState, InputMethodPopupSurfaceUserData, InputMethodSeat, InputMethodUserData,
            PopupSurface,
        },
        text_input::{TextInputActivation, TextInputManagerState, TextInputUserData},
        Dispatch2, GlobalData,
    },
};
use tracing::{debug, info, warn};

use crate::{state::Skarn, synthetic::may_use_virtual_devices};

/// The gap between the text cursor and the candidate window, in logical pixels.
const POPUP_GAP: i32 = 2;

/// What Skarn keeps about the seat's input method.
#[derive(Debug, Default)]
pub struct ImeState {
    /// The globals, while `[input] input_method` is on.
    globals: Option<(TextInputManagerState, InputMethodManagerState)>,
    /// The client that asked to be the seat's input method last: its virtual keyboard types the
    /// keys the input method hands on.
    client: Option<ClientId>,
}

crate::dispatch::forward_global_dispatch!(Skarn: [
    ZwpTextInputManagerV3: GlobalData,
    ZwpInputMethodManagerV2: InputMethodManagerGlobalData,
]);
crate::dispatch::forward_dispatch!(Skarn: [
    ZwpTextInputManagerV3: GlobalData,
    ZwpTextInputV3: TextInputUserData,
    ZwpInputMethodV2: InputMethodUserData<Skarn>,
    ZwpInputPopupSurfaceV2: InputMethodPopupSurfaceUserData,
    ZwpInputMethodKeyboardGrabV2: InputMethodKeyboardUserData<Skarn>,
]);

/// The manager is Skarn's to dispatch so that it knows which client is the input method.
impl Dispatch<ZwpInputMethodManagerV2, GlobalData> for Skarn {
    fn request(
        state: &mut Skarn,
        client: &Client,
        manager: &ZwpInputMethodManagerV2,
        request: zwp_input_method_manager_v2::Request,
        data: &GlobalData,
        dh: &DisplayHandle,
        init: &mut DataInit<'_, Skarn>,
    ) {
        if matches!(request, zwp_input_method_manager_v2::Request::GetInputMethod { .. }) {
            let had = state.seat.input_method().has_instance();
            // A second input method is told it is unavailable (Smithay): the first one stays.
            if !had {
                debug!(client = ?client.id(), "a client is the seat's input method");
                state.ime.client = Some(client.id());
            }
        }
        <GlobalData as Dispatch2<ZwpInputMethodManagerV2, Skarn>>::request(data, state, client, manager, request, dh, init);
    }
}

impl TextInputActivation for Skarn {}

impl InputMethodHandler for Skarn {
    fn new_popup(&mut self, surface: PopupSurface) {
        self.ime_place_popup(&surface);
        if let Err(err) = self.popups.track_popup(PopupKind::from(surface)) {
            warn!("failed to track an input method's popup: {err}");
        }
        self.schedule_repaint_all();
    }

    fn dismiss_popup(&mut self, surface: PopupSurface) {
        if let Some(parent) = surface.get_parent().map(|parent| parent.surface.clone()) {
            let _ = PopupManager::dismiss_popup(&parent, &PopupKind::from(surface));
        }
        self.schedule_repaint_all();
    }

    fn popup_repositioned(&mut self, surface: PopupSurface) {
        self.ime_place_popup(&surface);
        self.schedule_repaint_all();
    }

    fn parent_geometry(&self, parent: &WlSurface) -> Rectangle<i32, Logical> {
        // What a popup's place is measured from: the window's geometry within its surface.
        match self.window_for_surface_tree(parent) {
            Some(window) => window.geometry(),
            None => Rectangle::default(),
        }
    }
}

/// Where a candidate window of `size` goes, from its parent surface's corner: under the text
/// cursor `cursor` (in the surface), or over it when it would leave `area` (the output, in the
/// same coordinates) at the bottom and there is room above; moved left or up as far as `area`
/// needs.
pub fn place_popup(cursor: Rectangle<i32, Logical>, size: Size<i32, Logical>, area: Rectangle<i32, Logical>) -> Point<i32, Logical> {
    let below = cursor.loc.y + cursor.size.h + POPUP_GAP;
    let above = cursor.loc.y - POPUP_GAP - size.h;
    let bottom = area.loc.y + area.size.h;
    let y = if below + size.h <= bottom || above < area.loc.y {
        below.min((bottom - size.h).max(area.loc.y))
    } else {
        above
    };
    let right = area.loc.x + area.size.w;
    let x = cursor.loc.x.min(right - size.w).max(area.loc.x);
    Point::from((x, y))
}

impl Skarn {
    /// Offers or withdraws the text input and input method managers (`[input] input_method`).
    pub fn ime_set_enabled(&mut self, enabled: bool) {
        match (&self.ime.globals, enabled) {
            (None, true) => {
                let dh = &self.display_handle;
                let text_input = TextInputManagerState::new::<Skarn>(dh);
                let input_method = InputMethodManagerState::new::<Skarn, _>(dh, may_use_virtual_devices);
                self.ime.globals = Some((text_input, input_method));
                info!("input methods are offered: text-input-v3 to applications, input-method-v2 to unsandboxed clients");
            }
            (Some(_), false) => {
                if let Some((text_input, input_method)) = self.ime.globals.take() {
                    self.display_handle.remove_global::<Skarn>(text_input.global());
                    self.display_handle.remove_global::<Skarn>(input_method.global());
                }
                info!("input methods are no longer offered");
            }
            _ => {}
        }
    }

    /// Whether something other than the input method has grabbed the keyboard: a menu, or one
    /// of Skarn's own dialogs. An input method holds the keyboard for as long as a text field
    /// is active, which is no reason to treat the keyboard as taken.
    pub(crate) fn keyboard_held(&self) -> bool {
        self.seat.get_keyboard().is_some_and(|keyboard| {
            keyboard
                .with_grab(|_, grab| !grab.is::<InputMethodKeyboardGrab>())
                .unwrap_or(false)
        })
    }

    /// Whether the input method's grab holds the keyboard now.
    fn ime_has_keyboard(keyboard: &KeyboardHandle<Skarn>) -> bool {
        keyboard
            .with_grab(|_, grab| grab.is::<InputMethodKeyboardGrab>())
            .unwrap_or(false)
    }

    /// The input method has the keyboard exactly when it asked for it, nothing else holds it,
    /// and neither the lock screen nor a dialog of Skarn's is up (see the [module docs](self)).
    /// Cheap when no input method holds a grab object.
    pub(crate) fn ime_refresh(&mut self) {
        let Some(keyboard) = self.seat.get_keyboard() else {
            return;
        };
        let input_method = self.seat.input_method().clone();
        if !input_method.keyboard_grabbed() {
            return;
        }
        let allowed = self.synthetic_gate().is_ok();
        if Self::ime_has_keyboard(&keyboard) {
            if !allowed {
                debug!("the input method loses the keyboard: the session is locked or a dialog is up");
                keyboard.unset_grab(self);
            }
        } else if allowed && input_method.restore_keyboard_grab(&keyboard, self) {
            debug!("the input method has the keyboard again");
        }
    }

    /// Whether `request` of a virtual keyboard of `client` is the input method handing a key
    /// on, and was handled as that: the key, or the modifiers, went to the focused application
    /// past the input method's grab. `false` for anything else (another client's keyboard, an
    /// input method without the keyboard, a keymap), which takes the usual way.
    pub(crate) fn ime_forward(&mut self, client: &Client, request: &zwp_virtual_keyboard_v1::Request) -> bool {
        if self.ime.client.as_ref() != Some(&client.id()) {
            return false;
        }
        let Some(keyboard) = self.seat.get_keyboard() else {
            return false;
        };
        if !Self::ime_has_keyboard(&keyboard) {
            return false;
        }
        match *request {
            zwp_virtual_keyboard_v1::Request::Key { time, key, state } => {
                let state = if state == 1 { KeyState::Pressed } else { KeyState::Released };
                let input_method = self.seat.input_method().clone();
                // Past the grab: with it set, the key would go back to the input method.
                keyboard.unset_grab(self);
                keyboard.input_forward(
                    self,
                    Keycode::new(key + 8),
                    state,
                    SERIAL_COUNTER.next_serial(),
                    InputTime::from_millis(time),
                    false,
                );
                input_method.restore_keyboard_grab(&keyboard, self);
                true
            }
            zwp_virtual_keyboard_v1::Request::Modifiers { .. } => {
                // The modifiers it reports are the seat's, which the application has not been
                // told while the input method had the keys.
                keyboard.advertise_modifier_state(self);
                true
            }
            _ => false,
        }
    }

    /// Puts the candidate window `popup` where [`place_popup`] says, on the output its parent
    /// is on.
    fn ime_place_popup(&mut self, popup: &PopupSurface) {
        let Some(parent) = popup.get_parent() else {
            return;
        };
        let cursor = popup.text_input_rectangle();
        let size = smithay::desktop::utils::bbox_from_surface_tree(popup.wl_surface(), (0, 0)).size;
        // The parent surface's corner, and its output, in the layout.
        let (origin, output) = if let Some(window) = self.window_for_surface_tree(&parent.surface) {
            let Some(location) = self.space.element_location(&window) else {
                return;
            };
            let output = self.space.outputs_for_element(&window).into_iter().next();
            (location - window.geometry().loc, output)
        } else if let Some((output, layer)) = self.layer_for_surface(&parent.surface) {
            let corner = layer_map_for_output(&output)
                .layer_geometry(&layer)
                .map(|geometry| geometry.loc)
                .unwrap_or_default();
            let at = self.space.output_geometry(&output).map(|area| area.loc).unwrap_or_default();
            (at + corner, Some(output))
        } else {
            return;
        };
        let Some(area) = output.and_then(|output| self.space.output_geometry(&output)) else {
            return;
        };
        // The output, seen from the parent surface's corner.
        let area = Rectangle::new(area.loc - origin, area.size);
        popup.set_location(place_popup(cursor, size, area));
    }
}

#[cfg(test)]
mod tests {
    use std::os::{fd::AsFd, unix::net::UnixStream};

    use smithay::backend::input::KeyState as Key;
    use wayland_client::{
        delegate_noop,
        protocol::{
            wl_callback::WlCallback,
            wl_registry::{self, WlRegistry},
            wl_seat::WlSeat,
        },
        Connection, EventQueue, QueueHandle, WEnum,
    };
    use wayland_protocols_misc::{
        zwp_input_method_v2::client::{
            zwp_input_method_keyboard_grab_v2::{self, ZwpInputMethodKeyboardGrabV2},
            zwp_input_method_manager_v2::ZwpInputMethodManagerV2,
            zwp_input_method_v2::{self, ZwpInputMethodV2},
        },
        zwp_virtual_keyboard_v1::client::{
            zwp_virtual_keyboard_manager_v1::ZwpVirtualKeyboardManagerV1, zwp_virtual_keyboard_v1::ZwpVirtualKeyboardV1,
        },
    };

    use super::*;
    use crate::{
        client::ClientRole,
        input::{
            seat_tests::{Harness, Watchdog},
            InputSource,
        },
    };

    /// xkb keycodes (evdev + 8), as the harness presses them, and the evdev codes clients see.
    const KEY_A: u32 = 38;
    const KEY_B: u32 = 56;
    const EV_A: u32 = 30;
    const EV_B: u32 = 48;

    #[test]
    fn a_candidate_window_goes_under_the_cursor_or_over_it_and_stays_on_the_output() {
        let area = Rectangle::new(Point::from((-100, -50)), Size::from((1920, 1080)));
        let size = Size::from((300, 200));
        let cursor = |x: i32, y: i32| Rectangle::new(Point::from((x, y)), Size::from((2, 20)));
        // Room below: under the cursor, at its left edge.
        assert_eq!(place_popup(cursor(400, 300), size, area), Point::from((400, 322)));
        // None below, room above: over the cursor.
        assert_eq!(place_popup(cursor(400, 900), size, area), Point::from((400, 900 - 2 - 200)));
        // Too far right: moved left to end at the output's edge; too far left: starts at it.
        assert_eq!(place_popup(cursor(1800, 300), size, area).x, 1920 - 100 - 300);
        assert_eq!(place_popup(cursor(-500, 300), size, area).x, -100);
        // Room neither below nor above (an output lower than the popup twice over): as low as
        // the output lets it be, never above its top.
        let low = Rectangle::new(Point::from((0, 0)), Size::from((1920, 300)));
        assert_eq!(place_popup(cursor(10, 150), size, low), Point::from((10, 100)));
        let tiny = Rectangle::new(Point::from((0, 0)), Size::from((1920, 150)));
        assert_eq!(place_popup(cursor(10, 100), size, tiny), Point::from((10, 0)));
    }

    /// What the input method received, written out.
    #[derive(Default)]
    struct Seen {
        globals: Vec<(u32, String, u32)>,
        syncs: usize,
        events: Vec<String>,
        /// The keymap the grab was sent: what the input method gives its virtual keyboard.
        keymap: Option<(std::os::fd::OwnedFd, u32)>,
        /// `done` events so far: the serial `commit` takes.
        done: u32,
    }

    impl wayland_client::Dispatch<WlRegistry, ()> for Seen {
        fn event(seen: &mut Self, _: &WlRegistry, event: wl_registry::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
            if let wl_registry::Event::Global { name, interface, version } = event {
                seen.globals.push((name, interface, version));
            }
        }
    }

    impl wayland_client::Dispatch<WlCallback, ()> for Seen {
        fn event(
            seen: &mut Self,
            _: &WlCallback,
            _: wayland_client::protocol::wl_callback::Event,
            _: &(),
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
            seen.syncs += 1;
        }
    }

    impl wayland_client::Dispatch<ZwpInputMethodV2, ()> for Seen {
        fn event(seen: &mut Self, _: &ZwpInputMethodV2, event: zwp_input_method_v2::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
            let event = match event {
                zwp_input_method_v2::Event::Activate => "activate",
                zwp_input_method_v2::Event::Deactivate => "deactivate",
                zwp_input_method_v2::Event::Unavailable => "unavailable",
                zwp_input_method_v2::Event::Done => {
                    seen.done += 1;
                    "done"
                }
                _ => return,
            };
            seen.events.push(event.to_owned());
        }
    }

    impl wayland_client::Dispatch<ZwpInputMethodKeyboardGrabV2, ()> for Seen {
        fn event(
            seen: &mut Self,
            _: &ZwpInputMethodKeyboardGrabV2,
            event: zwp_input_method_keyboard_grab_v2::Event,
            _: &(),
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
            match event {
                zwp_input_method_keyboard_grab_v2::Event::Keymap { fd, size, .. } => seen.keymap = Some((fd, size)),
                zwp_input_method_keyboard_grab_v2::Event::Key { key, state, .. } => {
                    let state = match state {
                        WEnum::Value(wayland_client::protocol::wl_keyboard::KeyState::Pressed) => "pressed",
                        _ => "released",
                    };
                    seen.events.push(format!("grab.key {key} {state}"));
                }
                _ => {}
            }
        }
    }

    delegate_noop!(Seen: ignore WlSeat);
    delegate_noop!(Seen: ZwpInputMethodManagerV2);
    delegate_noop!(Seen: ZwpVirtualKeyboardManagerV1);
    delegate_noop!(Seen: ZwpVirtualKeyboardV1);

    /// An input method: a client with the seat's `zwp_input_method_v2` and a virtual keyboard.
    struct Ime {
        conn: Connection,
        queue: EventQueue<Seen>,
        qh: QueueHandle<Seen>,
        seen: Seen,
        input_method: ZwpInputMethodV2,
        keyboard: ZwpVirtualKeyboardV1,
    }

    impl Ime {
        fn connect(harness: &mut Harness) -> Ime {
            let (server, client) = UnixStream::pair().expect("a socket pair");
            harness.state.accept_client(server, ClientRole::Regular);
            let conn = Connection::from_socket(client).expect("client connection");
            let mut queue = conn.new_event_queue();
            let qh = queue.handle();
            let registry = conn.display().get_registry(&qh, ());
            let mut seen = Seen::default();
            Self::roundtrip(&conn, &mut queue, &mut seen, harness);
            let name = |seen: &Seen, interface: &str| {
                seen.globals
                    .iter()
                    .find(|(_, other, _)| other == interface)
                    .unwrap_or_else(|| panic!("{interface} is not listed"))
                    .0
            };
            let seat: WlSeat = registry.bind(name(&seen, "wl_seat"), 5, &qh, ());
            let manager: ZwpInputMethodManagerV2 = registry.bind(name(&seen, "zwp_input_method_manager_v2"), 1, &qh, ());
            let keyboards: ZwpVirtualKeyboardManagerV1 =
                registry.bind(name(&seen, "zwp_virtual_keyboard_manager_v1"), 1, &qh, ());
            let input_method = manager.get_input_method(&seat, &qh, ());
            let keyboard = keyboards.create_virtual_keyboard(&seat, &qh, ());
            let mut ime = Ime { conn, queue, qh, seen, input_method, keyboard };
            ime.sync(harness);
            ime
        }

        fn roundtrip(conn: &Connection, queue: &mut EventQueue<Seen>, seen: &mut Seen, harness: &mut Harness) {
            let syncs = seen.syncs;
            let _callback = conn.display().sync(&queue.handle(), ());
            for _ in 0..16 {
                conn.flush().expect("the connection lasts");
                harness.dispatch();
                queue.blocking_dispatch(seen).expect("client dispatch");
                if seen.syncs > syncs {
                    return;
                }
            }
            panic!("the compositor never answered wl_display.sync");
        }

        fn sync(&mut self, harness: &mut Harness) {
            Self::roundtrip(&self.conn, &mut self.queue, &mut self.seen, harness);
        }

        fn events(&mut self) -> Vec<String> {
            std::mem::take(&mut self.seen.events)
        }

        /// Takes the keyboard, and gives the virtual keyboard the keymap that came with it, as
        /// fcitx5 does.
        fn grab(&mut self, harness: &mut Harness) -> ZwpInputMethodKeyboardGrabV2 {
            let grab = self.input_method.grab_keyboard(&self.qh, ());
            self.sync(harness);
            if let Some((fd, size)) = self.seen.keymap.take() {
                self.keyboard.keymap(1, fd.as_fd(), size);
                self.sync(harness);
            }
            grab
        }

        /// Hands a key on to the application: evdev code `key`, down then up.
        fn tap(&mut self, harness: &mut Harness, key: u32) {
            self.keyboard.key(0, key, 1);
            self.keyboard.key(0, key, 0);
            self.sync(harness);
        }
    }

    fn keys(events: &[String]) -> Vec<&str> {
        events
            .iter()
            .map(String::as_str)
            .filter(|event| event.starts_with("keyboard.key") || event.starts_with("grab.key") || event.starts_with("text."))
            .collect()
    }

    #[test]
    fn an_input_method_has_the_keys_of_a_text_field_and_types_into_it() {
        let _watchdog = Watchdog::new("input methods");
        let Some(mut harness) = Harness::new() else {
            return;
        };
        harness.add_output("A", (1920, 1080), (0, 0));
        // What `[input] virtual_devices` and `input_method` do when the config is applied.
        harness.state.synthetic_set_virtual_devices(true);
        harness.state.ime_set_enabled(true);
        let mut app = harness.connect();
        let _window = app.window(&mut harness, 400, 300);
        let field = app.text_input(&mut harness);
        app.events();
        let keyboard = harness.state.seat.get_keyboard().expect("a keyboard");

        // An input method arrives: the focused window's text field is entered.
        let mut ime = Ime::connect(&mut harness);
        app.sync(&mut harness);
        assert_eq!(keys(&app.events()), ["text.enter"]);
        // No text field is active yet: the keys are the application's.
        harness.key(KEY_A, Key::Pressed, InputSource::Physical, true);
        harness.key(KEY_A, Key::Released, InputSource::Physical, true);
        app.sync(&mut harness);
        ime.sync(&mut harness);
        assert_eq!(keys(&app.events()), [format!("keyboard.key {EV_A} pressed"), format!("keyboard.key {EV_A} released")]);
        assert!(ime.events().is_empty());

        // The application enables its field; the input method is activated and takes the
        // keyboard.
        field.enable();
        field.commit();
        app.sync(&mut harness);
        ime.sync(&mut harness);
        assert_eq!(ime.events(), ["activate", "done"]);
        let grab = ime.grab(&mut harness);
        assert!(keyboard.is_grabbed());
        assert!(!harness.state.keyboard_held(), "an input method's grab is no menu's");

        // Now the keys go to the input method and not to the application.
        harness.key(KEY_A, Key::Pressed, InputSource::Physical, true);
        app.sync(&mut harness);
        ime.sync(&mut harness);
        assert_eq!(keys(&ime.events()), [format!("grab.key {EV_A} pressed")]);
        assert!(keys(&app.events()).is_empty());
        // It makes text of them.
        ime.input_method.set_preedit_string("a".into(), 0, 1);
        ime.input_method.commit(ime.seen.done);
        ime.input_method.commit_string("あ".into());
        ime.input_method.commit(ime.seen.done);
        ime.sync(&mut harness);
        app.sync(&mut harness);
        assert_eq!(keys(&app.events()), ["text.preedit a", "text.done", "text.commit あ", "text.done"]);
        harness.key(KEY_A, Key::Released, InputSource::Physical, true);
        ime.sync(&mut harness);
        ime.events();

        // A key it has no use for it types on its virtual keyboard: that reaches the
        // application, and does not come back to the input method.
        harness.key(KEY_B, Key::Pressed, InputSource::Physical, true);
        ime.sync(&mut harness);
        assert_eq!(keys(&ime.events()), [format!("grab.key {EV_B} pressed")]);
        ime.tap(&mut harness, EV_B);
        app.sync(&mut harness);
        ime.sync(&mut harness);
        assert_eq!(keys(&app.events()), [format!("keyboard.key {EV_B} pressed"), format!("keyboard.key {EV_B} released")]);
        assert!(keys(&ime.events()).is_empty(), "its own key did not come back to it");
        assert!(keyboard.is_grabbed() && !harness.state.keyboard_held(), "and it still has the keyboard");
        harness.key(KEY_B, Key::Released, InputSource::Physical, true);
        ime.sync(&mut harness);
        ime.events();
        app.sync(&mut harness);
        app.events();

        // The input method's grab is no menu's: a click on another window focuses it, and
        // coming back gives the text field, and the input method, the keyboard again.
        let other = app.window(&mut harness, 200, 200);
        let windows: Vec<smithay::desktop::Window> = harness.state.space.elements().cloned().collect();
        let (first, second) = (windows[0].clone(), windows[1].clone());
        let _ = other;
        // Beside the first, which comes back on top with the keyboard.
        harness.state.map_window(&second, Point::from((1200, 700)), false);
        harness.state.focus_window(&first, SERIAL_COUNTER.next_serial());
        ime.sync(&mut harness);
        app.sync(&mut harness);
        assert!(keyboard.is_grabbed() && !harness.state.keyboard_held());
        let centre = |harness: &Harness, window: &smithay::desktop::Window| {
            let at = harness.state.space.element_location(window).expect("on screen");
            Point::<f64, Logical>::from((f64::from(at.x) + 5.0, f64::from(at.y) + 5.0))
        };
        let at = centre(&harness, &second);
        harness.state.pointer_motion_absolute(at, 0, InputSource::Physical).expect("no pointer lock");
        harness.state.pointer_button(0x110, smithay::backend::input::ButtonState::Pressed, 0, InputSource::Physical);
        harness.state.pointer_button(0x110, smithay::backend::input::ButtonState::Released, 0, InputSource::Physical);
        assert_eq!(harness.state.focused_window().as_ref(), Some(&second), "the click took the keyboard to it");
        harness.state.focus_window(&first, SERIAL_COUNTER.next_serial());
        ime.sync(&mut harness);
        app.sync(&mut harness);
        ime.events();
        app.events();
        assert!(keyboard.is_grabbed() && !harness.state.keyboard_held());

        // The session locks: the next key is not the input method's.
        harness.state.synthetic_lock_changed(true);
        harness.key(KEY_A, Key::Pressed, InputSource::Physical, true);
        harness.key(KEY_A, Key::Released, InputSource::Physical, true);
        ime.sync(&mut harness);
        assert!(keys(&ime.events()).is_empty(), "no key on the lock screen reaches the input method");
        assert!(!keyboard.is_grabbed());
        // Unlocked, it has the keyboard back without asking again.
        harness.state.synthetic_lock_changed(false);
        harness.state.ime_refresh();
        assert!(keyboard.is_grabbed() && !harness.state.keyboard_held());
        app.sync(&mut harness);
        app.events();
        harness.key(KEY_A, Key::Pressed, InputSource::Physical, true);
        harness.key(KEY_A, Key::Released, InputSource::Physical, true);
        ime.sync(&mut harness);
        app.sync(&mut harness);
        assert_eq!(keys(&ime.events()), [format!("grab.key {EV_A} pressed"), format!("grab.key {EV_A} released")]);
        assert!(keys(&app.events()).is_empty());

        // Something else takes the keyboard (a menu): the input method waits, and gets it back.
        keyboard.unset_grab(&mut harness.state);
        harness.state.ime_refresh();
        assert!(keyboard.is_grabbed() && !harness.state.keyboard_held());

        // It lets go: the keys are the application's again.
        grab.release();
        ime.sync(&mut harness);
        assert!(!keyboard.is_grabbed());
        harness.state.ime_refresh();
        assert!(!keyboard.is_grabbed(), "nothing to give back");
        harness.key(KEY_B, Key::Pressed, InputSource::Physical, true);
        harness.key(KEY_B, Key::Released, InputSource::Physical, true);
        app.sync(&mut harness);
        assert_eq!(keys(&app.events()), [format!("keyboard.key {EV_B} pressed"), format!("keyboard.key {EV_B} released")]);
    }

    #[test]
    fn the_managers_follow_the_config_and_only_unsandboxed_clients_may_be_the_input_method() {
        let _watchdog = Watchdog::new("input method globals");
        let Some(mut harness) = Harness::new() else {
            return;
        };
        harness.add_output("A", (1920, 1080), (0, 0));
        harness.state.ime_set_enabled(true);
        let listed = |harness: &mut Harness, role: ClientRole| -> Vec<String> {
            let (server, client) = UnixStream::pair().expect("a socket pair");
            harness.state.accept_client(server, role);
            let conn = Connection::from_socket(client).expect("client connection");
            let mut queue = conn.new_event_queue();
            let _registry = conn.display().get_registry(&queue.handle(), ());
            let mut seen = Seen::default();
            Ime::roundtrip(&conn, &mut queue, &mut seen, harness);
            seen.globals.into_iter().map(|(_, interface, _)| interface).collect()
        };
        let has = |globals: &[String], interface: &str| globals.iter().any(|global| global == interface);
        let regular = listed(&mut harness, ClientRole::Regular);
        assert!(has(&regular, "zwp_text_input_manager_v3") && has(&regular, "zwp_input_method_manager_v2"));
        // The portal is no input method, and neither is anything that is not a regular client.
        let portal = listed(&mut harness, ClientRole::Portal);
        assert!(has(&portal, "zwp_text_input_manager_v3") && !has(&portal, "zwp_input_method_manager_v2"));

        let mut config = crate::config::Config::default();
        config.input.input_method = false;
        harness.state.apply_input_config(&config);
        let off = listed(&mut harness, ClientRole::Regular);
        assert!(!has(&off, "zwp_text_input_manager_v3") && !has(&off, "zwp_input_method_manager_v2"));
        config.input.input_method = true;
        harness.state.apply_input_config(&config);
        let on = listed(&mut harness, ClientRole::Regular);
        assert!(has(&on, "zwp_text_input_manager_v3") && has(&on, "zwp_input_method_manager_v2"));
    }
}
