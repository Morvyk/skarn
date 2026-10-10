//! The dialogs' hold on the seat as clients see it, in one process: what [`grab::take_keyboard`]
//! and [`grab::take_pointer`] send and leave, what the keyboard filter ([`KeyFilter`]) does with
//! a modifier held while the dialogs are up, and what minimizing a window does to their grab
//! ([`crate::shell::end_grab_for_hidden_window`]).
//!
//! [`TestState`] is a compositor with surfaces, a seat with a pointer and a keyboard, and data
//! devices, all Smithay's own; [`Held`] and [`HeldKeys`] stand in for the dialogs' grabs, which
//! work on the whole compositor, and do what they do with input: nothing reaches a client. The
//! client is a wayland-client connection over a socket pair, run on the test thread in turns
//! with the compositor until the answer to a `wl_display.sync` arrives, as in the other
//! protocol harnesses (`src/portal/tests.rs`); it writes down every event it gets.
//!
//! What is covered: the serial the grabs hold is never sent to a client, so no client can start
//! a drag with it and take the pointer; a drag in progress is cancelled rather than dropped on
//! the window that took its offer; a modifier held when the dialogs close comes up in the client
//! that gets the focus back; minimizing a window does not end the dialogs' pointer grab.

use std::os::unix::net::UnixStream;

use skarn_protocols::portal::v1::server::skarn_shortcut_v1::SkarnShortcutV1;
use smithay::{
    backend::input::{ButtonState, KeyState},
    input::{
        keyboard::{
            FilterResult, GrabStartData as KeyboardGrabStartData, KeyboardGrab, KeyboardHandle, KeyboardInnerHandle,
            Keycode, ModifiersState, XkbConfig,
        },
        pointer::{
            AxisFrame, ButtonEvent, Focus, GestureHoldBeginEvent, GestureHoldEndEvent, GesturePinchBeginEvent,
            GesturePinchEndEvent, GesturePinchUpdateEvent, GestureSwipeBeginEvent, GestureSwipeEndEvent,
            GestureSwipeUpdateEvent, GrabStartData as PointerGrabStartData, MotionEvent, PointerGrab, PointerHandle,
            PointerInnerHandle, RelativeMotionEvent,
        },
        dnd::{DnDGrab, DndGrabHandler, DndTarget, GrabType, Source},
        Seat, SeatHandler, SeatState,
    },
    reexports::wayland_server::{protocol::wl_surface::WlSurface as ServerSurface, Client, Display, DisplayHandle},
    utils::{Logical, Point, Serial, SERIAL_COUNTER},
    wayland::{
        compositor::{CompositorClientState, CompositorHandler, CompositorState},
        selection::{
            data_device::{DataDeviceHandler, DataDeviceState, WaylandDndGrabHandler},
            SelectionHandler,
        },
    },
};
use wayland_client::{
    delegate_noop, event_created_child,
    protocol::{
        wl_callback::WlCallback,
        wl_compositor::WlCompositor,
        wl_data_device::{self, WlDataDevice},
        wl_data_device_manager::{DndAction, WlDataDeviceManager},
        wl_data_offer::WlDataOffer,
        wl_data_source::{self, WlDataSource},
        wl_keyboard::{self, WlKeyboard},
        wl_pointer::{self, WlPointer},
        wl_registry::{self, WlRegistry},
        wl_seat::WlSeat,
        wl_surface::WlSurface,
    },
    Connection, EventQueue, Proxy, QueueHandle, WEnum,
};

use super::grab;
use crate::{
    client::{test_client, ClientState},
    config::{default_binds, Keybind},
    input::{KeyAction, KeyFilter},
    portal::shortcuts::ShortcutGrabs,
    shell::end_grab_for_hidden_window,
    ui::UiKey,
};

/// Key codes (evdev codes + 8, as xkb has them) of the keys the tests press.
const KEY_CTRL: u32 = 37;
const KEY_RETURN: u32 = 36;
const KEY_W: u32 = 25;

/// The Linux input code of the left mouse button.
const BTN_LEFT: u32 = 0x110;

/// The Control modifier in the default keymap's modifier masks.
const CONTROL_MASK: u32 = 4;

/*
 * The compositor
 */

/// A compositor with surfaces, a seat and data devices.
struct TestState {
    dh: DisplayHandle,
    compositor: CompositorState,
    seat_state: SeatState<TestState>,
    data_device: DataDeviceState,
    /// How many drags clients started.
    drags: usize,
    /// How every drop ended: whether its data went to the window under it.
    drops: Vec<bool>,
    /// How many drags were cancelled without a drop.
    cancels: usize,
}

impl CompositorHandler for TestState {
    fn compositor_state(&mut self) -> &mut CompositorState {
        &mut self.compositor
    }

    fn client_compositor_state<'a>(&self, client: &'a Client) -> &'a CompositorClientState {
        &client
            .get_data::<ClientState>()
            .expect("a client with a ClientState")
            .compositor_state
    }

    fn commit(&mut self, _surface: &ServerSurface) {}
}
crate::dispatch::delegate_compositor!(TestState);

impl smithay::wayland::pointer_constraints::PointerConstraintsHandler for TestState {}

impl SeatHandler for TestState {
    type KeyboardFocus = ServerSurface;
    type PointerFocus = ServerSurface;
    type TouchFocus = ServerSurface;

    fn seat_state(&mut self) -> &mut SeatState<Self> {
        &mut self.seat_state
    }
}
crate::dispatch::delegate_seat!(TestState);

impl SelectionHandler for TestState {
    type SelectionUserData = ();
}

impl DataDeviceHandler for TestState {
    fn data_device_state(&mut self) -> &mut DataDeviceState {
        &mut self.data_device
    }
}

impl WaylandDndGrabHandler for TestState {
    fn dnd_requested<S: Source>(
        &mut self,
        source: S,
        _icon: Option<ServerSurface>,
        seat: Seat<Self>,
        serial: Serial,
        _type: GrabType,
    ) {
        self.drags += 1;
        let pointer = seat.get_pointer().unwrap();
        let start_data = pointer.grab_start_data().unwrap();
        let grab = DnDGrab::new_pointer(&self.dh, start_data, source, seat);
        pointer.set_grab(self, grab, serial, Focus::Keep);
    }
}

impl DndGrabHandler for TestState {
    fn dropped(&mut self, _target: Option<DndTarget<'_, Self>>, validated: bool, _seat: Seat<Self>, _location: Point<f64, Logical>) {
        self.drops.push(validated);
    }

    fn cancelled(&mut self, _seat: Seat<Self>, _location: Point<f64, Logical>) {
        self.cancels += 1;
    }
}
crate::dispatch::delegate_data_device!(TestState);

/// Stands in for the dialogs' pointer grab (`UiPointerGrab`): the pointer moves and its buttons
/// are counted, and no client has it.
struct Held(PointerGrabStartData<TestState>);

impl Held {
    fn new(location: Point<f64, Logical>) -> Held {
        Held(PointerGrabStartData {
            focus: None,
            button: 0,
            location,
        })
    }
}

impl PointerGrab<TestState> for Held {
    fn motion(
        &mut self,
        data: &mut TestState,
        handle: &mut PointerInnerHandle<'_, TestState>,
        _focus: Option<(ServerSurface, Point<f64, Logical>)>,
        event: &MotionEvent,
    ) {
        handle.motion(data, None, event);
    }

    fn relative_motion(
        &mut self,
        _data: &mut TestState,
        _handle: &mut PointerInnerHandle<'_, TestState>,
        _focus: Option<(ServerSurface, Point<f64, Logical>)>,
        _event: &RelativeMotionEvent,
    ) {
    }

    fn button(&mut self, data: &mut TestState, handle: &mut PointerInnerHandle<'_, TestState>, event: &ButtonEvent) {
        handle.button(data, event);
    }

    fn axis(&mut self, _data: &mut TestState, _handle: &mut PointerInnerHandle<'_, TestState>, _details: AxisFrame) {}

    fn frame(&mut self, data: &mut TestState, handle: &mut PointerInnerHandle<'_, TestState>) {
        handle.frame(data);
    }

    fn gesture_swipe_begin(
        &mut self,
        _data: &mut TestState,
        _handle: &mut PointerInnerHandle<'_, TestState>,
        _event: &GestureSwipeBeginEvent,
    ) {
    }

    fn gesture_swipe_update(
        &mut self,
        _data: &mut TestState,
        _handle: &mut PointerInnerHandle<'_, TestState>,
        _event: &GestureSwipeUpdateEvent,
    ) {
    }

    fn gesture_swipe_end(
        &mut self,
        _data: &mut TestState,
        _handle: &mut PointerInnerHandle<'_, TestState>,
        _event: &GestureSwipeEndEvent,
    ) {
    }

    fn gesture_pinch_begin(
        &mut self,
        _data: &mut TestState,
        _handle: &mut PointerInnerHandle<'_, TestState>,
        _event: &GesturePinchBeginEvent,
    ) {
    }

    fn gesture_pinch_update(
        &mut self,
        _data: &mut TestState,
        _handle: &mut PointerInnerHandle<'_, TestState>,
        _event: &GesturePinchUpdateEvent,
    ) {
    }

    fn gesture_pinch_end(
        &mut self,
        _data: &mut TestState,
        _handle: &mut PointerInnerHandle<'_, TestState>,
        _event: &GesturePinchEndEvent,
    ) {
    }

    fn gesture_hold_begin(
        &mut self,
        _data: &mut TestState,
        _handle: &mut PointerInnerHandle<'_, TestState>,
        _event: &GestureHoldBeginEvent,
    ) {
    }

    fn gesture_hold_end(
        &mut self,
        _data: &mut TestState,
        _handle: &mut PointerInnerHandle<'_, TestState>,
        _event: &GestureHoldEndEvent,
    ) {
    }

    fn start_data(&self) -> &PointerGrabStartData<TestState> {
        &self.0
    }

    fn unset(&mut self, _data: &mut TestState) {}
}

/// Stands in for the dialogs' keyboard grab (`UiKeyboardGrab`): what reaches it goes to no
/// client, and a focus asked for waits.
struct HeldKeys(KeyboardGrabStartData<TestState>);

impl Default for HeldKeys {
    fn default() -> Self {
        HeldKeys(KeyboardGrabStartData { focus: None })
    }
}

impl KeyboardGrab<TestState> for HeldKeys {
    fn input(
        &mut self,
        _data: &mut TestState,
        _handle: &mut KeyboardInnerHandle<'_, TestState>,
        _keycode: Keycode,
        _state: KeyState,
        _modifiers: Option<ModifiersState>,
        _serial: Serial,
        _time: smithay::backend::input::InputTime,
    ) {
    }

    fn set_focus(
        &mut self,
        _data: &mut TestState,
        _handle: &mut KeyboardInnerHandle<'_, TestState>,
        _focus: Option<ServerSurface>,
        _serial: Serial,
    ) {
    }

    fn start_data(&self) -> &KeyboardGrabStartData<TestState> {
        &self.0
    }

    fn unset(&mut self, _data: &mut TestState) {}
}

/// The display serving [`TestState`], its seat, and Skarn's key bindings and global shortcuts
/// (none) for the keyboard filter.
struct Harness {
    display: Display<TestState>,
    state: TestState,
    _seat: Seat<TestState>,
    pointer: PointerHandle<TestState>,
    keyboard: KeyboardHandle<TestState>,
    binds: Vec<Keybind>,
    grabs: ShortcutGrabs<SkarnShortcutV1>,
    /// The keys whose releases the keyboard filter swallows.
    suppressed: Vec<Keycode>,
}

impl Harness {
    fn new() -> Harness {
        let display = Display::<TestState>::new().unwrap();
        let dh = display.handle();
        let mut seat_state = SeatState::new();
        let mut seat = seat_state.new_wl_seat(&dh, "seat0");
        let pointer = seat.add_pointer();
        let keyboard = seat
            .add_keyboard(XkbConfig::default(), 600, 25)
            .expect("the default keymap");
        let state = TestState {
            dh: dh.clone(),
            compositor: CompositorState::new::<TestState>(&dh),
            seat_state,
            data_device: DataDeviceState::new::<TestState>(&dh),
            drags: 0,
            drops: Vec::new(),
            cancels: 0,
        };
        Harness {
            display,
            state,
            _seat: seat,
            pointer,
            keyboard,
            binds: default_binds(),
            grabs: ShortcutGrabs::default(),
            suppressed: Vec::new(),
        }
    }

    /// A client with a pointer, a keyboard, a data device and two surfaces.
    fn connect(&mut self) -> Peer {
        let (client, stream) = test_client(&self.display, ClientState::default());
        let mut peer = Peer::new(client, stream);
        peer.sync(self);
        peer.bind_globals();
        peer.sync(self);
        peer
    }

    /// Handles what the clients sent and sends the answers.
    fn dispatch(&mut self) {
        self.display.dispatch_clients(&mut self.state).unwrap();
        self.display.flush_clients().unwrap();
    }

    /// The compositor's object for `peer`'s `surface`.
    fn surface(&self, peer: &Peer, surface: &WlSurface) -> ServerSurface {
        peer.client
            .object_from_protocol_id(&self.display.handle(), surface.id().protocol_id())
            .expect("a live surface")
    }

    /// The pointer moves to `location`, over `surface`, whose top-left corner is at `origin`.
    fn pointer_over(&mut self, surface: &ServerSurface, origin: (f64, f64), location: (f64, f64)) {
        let event = MotionEvent {
            location: location.into(),
            serial: SERIAL_COUNTER.next_serial(),
            time: smithay::backend::input::InputTime::from_millis(0),
        };
        let pointer = self.pointer.clone();
        pointer.motion(&mut self.state, Some((surface.clone(), origin.into())), &event);
        pointer.frame(&mut self.state);
    }

    /// The left button goes down; its serial.
    fn press(&mut self) -> Serial {
        let serial = SERIAL_COUNTER.next_serial();
        let event = ButtonEvent {
            serial,
            time: smithay::backend::input::InputTime::from_millis(0),
            button: BTN_LEFT,
            state: ButtonState::Pressed,
        };
        let pointer = self.pointer.clone();
        pointer.button(&mut self.state, &event);
        pointer.frame(&mut self.state);
        serial
    }

    /// The keyboard focus goes to `surface`.
    fn focus(&mut self, surface: Option<&ServerSurface>) {
        let keyboard = self.keyboard.clone();
        keyboard.set_focus(&mut self.state, surface.cloned(), SERIAL_COUNTER.next_serial());
    }

    /// What `Skarn::ui_start_session` does with the seat: the dialogs' grabs take the keyboard
    /// and the pointer. The serial the clients were sent the leaves with, and the one the grabs
    /// hold.
    fn take_seat(&mut self) -> (Serial, Serial) {
        let leave = SERIAL_COUNTER.next_serial();
        let serial = SERIAL_COUNTER.next_serial();
        let keyboard = self.keyboard.clone();
        grab::take_keyboard(&mut self.state, &keyboard, HeldKeys::default(), leave, serial);
        let pointer = self.pointer.clone();
        let location = pointer.current_location();
        grab::take_pointer(&mut self.state, &pointer, || Held::new(location), leave, serial, 0);
        (leave, serial)
    }

    /// What `Skarn::ui_end_session` does with the keyboard: the dialogs' grab goes, and the focus
    /// goes to `surface`.
    fn give_keyboard_back(&mut self, surface: &ServerSurface) {
        let keyboard = self.keyboard.clone();
        keyboard.unset_grab(&mut self.state);
        keyboard.set_focus(&mut self.state, Some(surface.clone()), SERIAL_COUNTER.next_serial());
    }

    /// Whether the dialogs' grab ([`Held`]) holds the pointer.
    fn pointer_held(&self) -> bool {
        self.pointer.with_grab(|_, grab| grab.is::<Held>()).unwrap_or(false)
    }

    /// The key `keycode` goes down or up as Skarn's keyboard handling has it
    /// (`Skarn::on_keyboard_key`): through the keyboard filter, with dialogs up if `modal`.
    /// What the filter intercepted, or `None` when the key went on to the keyboard's grab or
    /// the focused client.
    fn key(&mut self, keycode: u32, state: KeyState, modal: bool) -> Option<KeyAction> {
        let keyboard = self.keyboard.clone();
        let (binds, grabs) = (&self.binds, &self.grabs);
        let suppressed = &mut self.suppressed;
        let serial = SERIAL_COUNTER.next_serial();
        let keycode = Keycode::new(keycode);
        keyboard.input(&mut self.state, keycode, state, serial, smithay::backend::input::InputTime::from_millis(0), |_, mods, handle| {
            let filter = KeyFilter {
                binds,
                switcher: &[],
                modal,
                runtime: &crate::ipc::binds::ClientBinds::default(),
                grabs,
                locked: false,
                lock_focused: false,
                inhibited: false,
                shell: crate::input::ShellKeys::None,
            };
            let action = match state {
                KeyState::Pressed => filter.press(UiKey::new(keycode, mods, &handle), suppressed),
                KeyState::Released => filter.release(keycode, suppressed),
            };
            match action {
                Some(action) => FilterResult::Intercept(action),
                None => FilterResult::Forward,
            }
        })
    }
}

/*
 * The client
 */

/// What the client received: the globals, every event written out, every serial an event
/// carried.
#[derive(Default)]
struct Seen {
    globals: Vec<(u32, String, u32)>,
    syncs: usize,
    events: Vec<String>,
    serials: Vec<u32>,
    /// Whether a drag that enters a surface of the client is taken: text, copied.
    takes_drags: bool,
}

impl Seen {
    fn event(&mut self, event: String) {
        self.events.push(event);
    }
}

impl wayland_client::Dispatch<WlRegistry, ()> for Seen {
    fn event(
        seen: &mut Self,
        _registry: &WlRegistry,
        event: wl_registry::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        if let wl_registry::Event::Global {
            name,
            interface,
            version,
        } = event
        {
            seen.globals.push((name, interface, version));
        }
    }
}

impl wayland_client::Dispatch<WlCallback, ()> for Seen {
    fn event(
        seen: &mut Self,
        _callback: &WlCallback,
        _event: wayland_client::protocol::wl_callback::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        seen.syncs += 1;
    }
}

impl wayland_client::Dispatch<WlPointer, ()> for Seen {
    fn event(
        seen: &mut Self,
        _pointer: &WlPointer,
        event: wl_pointer::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        match event {
            wl_pointer::Event::Enter { serial, .. } => {
                seen.serials.push(serial);
                seen.event(format!("pointer.enter {serial}"));
            }
            wl_pointer::Event::Leave { serial, .. } => {
                seen.serials.push(serial);
                seen.event(format!("pointer.leave {serial}"));
            }
            wl_pointer::Event::Button { serial, .. } => {
                seen.serials.push(serial);
                seen.event(format!("pointer.button {serial}"));
            }
            _ => {}
        }
    }
}

impl wayland_client::Dispatch<WlKeyboard, ()> for Seen {
    fn event(
        seen: &mut Self,
        _keyboard: &WlKeyboard,
        event: wl_keyboard::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        match event {
            wl_keyboard::Event::Enter { serial, keys, .. } => {
                seen.serials.push(serial);
                let keys: Vec<u32> = keys
                    .chunks_exact(4)
                    .map(|key| u32::from_ne_bytes([key[0], key[1], key[2], key[3]]))
                    .collect();
                seen.event(format!("keyboard.enter {serial} {keys:?}"));
            }
            wl_keyboard::Event::Leave { serial, .. } => {
                seen.serials.push(serial);
                seen.event(format!("keyboard.leave {serial}"));
            }
            wl_keyboard::Event::Key { serial, key, state, .. } => {
                seen.serials.push(serial);
                let state = match state {
                    WEnum::Value(wl_keyboard::KeyState::Pressed) => "pressed",
                    _ => "released",
                };
                seen.event(format!("keyboard.key {key} {state}"));
            }
            wl_keyboard::Event::Modifiers {
                serial, mods_depressed, ..
            } => {
                seen.serials.push(serial);
                seen.event(format!("keyboard.modifiers {mods_depressed}"));
            }
            _ => {}
        }
    }
}

impl wayland_client::Dispatch<WlDataDevice, ()> for Seen {
    fn event(
        seen: &mut Self,
        _device: &WlDataDevice,
        event: wl_data_device::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        match event {
            wl_data_device::Event::Enter { serial, id, .. } => {
                seen.serials.push(serial);
                seen.event("device.enter".into());
                if let (true, Some(offer)) = (seen.takes_drags, id) {
                    offer.accept(serial, Some("text/plain".into()));
                    offer.set_actions(DndAction::Copy, DndAction::Copy);
                }
            }
            wl_data_device::Event::Leave => seen.event("device.leave".into()),
            wl_data_device::Event::Drop => seen.event("device.drop".into()),
            _ => {}
        }
    }

    event_created_child!(Seen, WlDataDevice, [
        wl_data_device::EVT_DATA_OFFER_OPCODE => (WlDataOffer, ()),
    ]);
}

impl wayland_client::Dispatch<WlDataSource, ()> for Seen {
    fn event(
        seen: &mut Self,
        _source: &WlDataSource,
        event: wl_data_source::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        match event {
            wl_data_source::Event::Cancelled => seen.event("source.cancelled".into()),
            wl_data_source::Event::DndDropPerformed => seen.event("source.dnd_drop_performed".into()),
            _ => {}
        }
    }
}

delegate_noop!(Seen: WlCompositor);
delegate_noop!(Seen: WlDataDeviceManager);
delegate_noop!(Seen: ignore WlSurface);
delegate_noop!(Seen: ignore WlSeat);
delegate_noop!(Seen: ignore WlDataOffer);

/// What the client made of the globals.
struct Globals {
    compositor: WlCompositor,
    manager: WlDataDeviceManager,
    device: WlDataDevice,
    _pointer: WlPointer,
    _keyboard: WlKeyboard,
}

/// The client: its connection, what it received and its two surfaces.
struct Peer {
    client: Client,
    conn: Connection,
    queue: EventQueue<Seen>,
    qh: QueueHandle<Seen>,
    registry: WlRegistry,
    seen: Seen,
    globals: Option<Globals>,
}

impl Peer {
    fn new(client: Client, stream: UnixStream) -> Peer {
        let conn = Connection::from_socket(stream).expect("client connection");
        let queue = conn.new_event_queue();
        let qh = queue.handle();
        let registry = conn.display().get_registry(&qh, ());
        Peer {
            client,
            conn,
            queue,
            qh,
            registry,
            seen: Seen::default(),
            globals: None,
        }
    }

    /// Sends what is queued and returns once everything the compositor answered has been
    /// dispatched.
    fn sync(&mut self, harness: &mut Harness) {
        let syncs = self.seen.syncs;
        let _callback = self.conn.display().sync(&self.qh, ());
        for _ in 0..16 {
            self.conn.flush().expect("the connection lasts");
            harness.dispatch();
            self.queue.blocking_dispatch(&mut self.seen).expect("client dispatch");
            if self.seen.syncs > syncs {
                return;
            }
        }
        panic!("the compositor never answered wl_display.sync");
    }

    /// Binds the compositor, the seat (its pointer and keyboard) and the data device manager
    /// (its data device).
    fn bind_globals(&mut self) {
        let name = |interface: &str| {
            self.seen
                .globals
                .iter()
                .find(|(_, other, _)| other == interface)
                .unwrap_or_else(|| panic!("{interface} is not listed"))
                .0
        };
        let (registry, qh) = (&self.registry, &self.qh);
        let compositor: WlCompositor = registry.bind(name("wl_compositor"), 4, qh, ());
        let seat: WlSeat = registry.bind(name("wl_seat"), 5, qh, ());
        let manager: WlDataDeviceManager = registry.bind(name("wl_data_device_manager"), 3, qh, ());
        let device = manager.get_data_device(&seat, qh, ());
        self.globals = Some(Globals {
            compositor,
            _pointer: seat.get_pointer(qh, ()),
            _keyboard: seat.get_keyboard(qh, ()),
            manager,
            device,
        });
    }

    fn globals(&self) -> &Globals {
        self.globals.as_ref().expect("the globals are bound")
    }

    /// A surface without a role.
    fn surface(&self) -> WlSurface {
        self.globals().compositor.create_surface(&self.qh, ())
    }

    /// A data source of text that can be copied.
    fn source(&self) -> WlDataSource {
        let source = self.globals().manager.create_data_source(&self.qh, ());
        source.offer("text/plain".into());
        source.set_actions(DndAction::Copy);
        source
    }

    /// Starts a drag of `source` from `origin` with `serial`.
    fn start_drag(&self, source: &WlDataSource, origin: &WlSurface, serial: u32) {
        self.globals().device.start_drag(Some(source), origin, None, serial);
    }

    /// The events received since the last call.
    fn events(&mut self) -> Vec<String> {
        std::mem::take(&mut self.seen.events)
    }
}

/*
 * The tests
 */

#[test]
fn no_client_is_sent_the_serial_the_dialogs_hold_the_seat_under() {
    let mut harness = Harness::new();
    let mut app = harness.connect();
    let window = app.surface();
    app.sync(&mut harness);
    let surface = harness.surface(&app, &window);
    harness.pointer_over(&surface, (0.0, 0.0), (10.0, 10.0));
    harness.focus(Some(&surface));
    app.sync(&mut harness);

    let (leave, serial) = harness.take_seat();
    app.sync(&mut harness);
    let (leave, serial) = (u32::from(leave), u32::from(serial));
    let events = app.events();
    assert!(events.contains(&format!("pointer.leave {leave}")), "{events:?}");
    assert!(events.contains(&format!("keyboard.leave {leave}")), "{events:?}");
    assert!(!app.seen.serials.contains(&serial), "{:?}", app.seen.serials);

    // The client tries to start a drag, which would take the pointer, with every serial it was
    // sent: none is the grab's.
    for sent in app.seen.serials.clone() {
        let source = app.source();
        app.start_drag(&source, &window, sent);
    }
    app.sync(&mut harness);
    assert_eq!(harness.state.drags, 0);
    assert!(harness.pointer_held());
    assert!(harness.pointer.has_grab(serial.into()));
}

#[test]
fn a_drag_under_way_is_cancelled_not_dropped() {
    let mut harness = Harness::new();
    let mut app = harness.connect();
    app.seen.takes_drags = true;
    let (origin, target) = (app.surface(), app.surface());
    app.sync(&mut harness);
    let (from, to) = (harness.surface(&app, &origin), harness.surface(&app, &target));

    // A drag from one surface to the other, which takes the text.
    harness.pointer_over(&from, (0.0, 0.0), (10.0, 10.0));
    let press = harness.press();
    app.sync(&mut harness);
    let source = app.source();
    app.start_drag(&source, &origin, press.into());
    app.sync(&mut harness);
    assert_eq!(harness.state.drags, 1);
    harness.pointer_over(&to, (400.0, 0.0), (410.0, 10.0));
    app.sync(&mut harness);
    app.sync(&mut harness);
    assert!(app.events().contains(&"device.enter".to_owned()));

    // A dialog appears while the button is still down: nothing is dropped.
    harness.take_seat();
    app.sync(&mut harness);
    let events = app.events();
    assert!(events.contains(&"source.cancelled".to_owned()), "{events:?}");
    assert!(!events.contains(&"device.drop".to_owned()), "{events:?}");
    assert!(!events.contains(&"source.dnd_drop_performed".to_owned()), "{events:?}");
    assert!(harness.state.drops.is_empty());
    assert_eq!(harness.state.cancels, 1);
    assert!(harness.pointer_held());
}

#[test]
fn a_modifier_held_when_the_dialogs_close_comes_up_in_the_client_that_gets_the_focus() {
    let mut harness = Harness::new();
    let mut app = harness.connect();
    let window = app.surface();
    app.sync(&mut harness);
    let surface = harness.surface(&app, &window);
    harness.focus(Some(&surface));
    harness.take_seat();

    // Ctrl+Enter shares from the picker: Ctrl goes on to the dialogs' grab, Enter to the
    // dialog, which answers on the press and closes while both keys are down.
    assert_eq!(harness.key(KEY_CTRL, KeyState::Pressed, true), None);
    let enter = harness.key(KEY_RETURN, KeyState::Pressed, true);
    assert!(matches!(enter, Some(KeyAction::Ui(_))), "{enter:?}");
    harness.give_keyboard_back(&surface);
    app.sync(&mut harness);
    app.events();

    // The user lets go of Enter, then of Ctrl, and types.
    let release = harness.key(KEY_RETURN, KeyState::Released, false);
    assert_eq!(release, Some(KeyAction::Release(Keycode::new(KEY_RETURN))));
    assert_eq!(harness.key(KEY_CTRL, KeyState::Released, false), None);
    assert!(!harness.keyboard.modifier_state().ctrl);
    assert_eq!(harness.key(KEY_W, KeyState::Pressed, false), None);
    app.sync(&mut harness);
    let events = app.events();
    let typed = events
        .iter()
        .position(|event| *event == format!("keyboard.key {} pressed", KEY_W - 8))
        .expect("the client gets w");
    let modifiers = events[..typed]
        .iter()
        .rev()
        .find_map(|event| event.strip_prefix("keyboard.modifiers "))
        .expect("the client was told the modifiers changed");
    let depressed: u32 = modifiers.parse().unwrap();
    assert_eq!(
        depressed & CONTROL_MASK,
        0,
        "Ctrl is still down for the client: {events:?}"
    );
    assert!(
        events.contains(&format!("keyboard.key {} released", KEY_CTRL - 8)),
        "{events:?}"
    );
}

#[test]
fn minimizing_a_window_leaves_the_dialogs_pointer_grab_alone() {
    let mut harness = Harness::new();
    let mut app = harness.connect();
    let window = app.surface();
    app.sync(&mut harness);
    let surface = harness.surface(&app, &window);
    harness.pointer_over(&surface, (0.0, 0.0), (10.0, 10.0));
    harness.take_seat();
    app.sync(&mut harness);
    app.events();

    // A client minimizes one of its windows (xdg_toplevel.set_minimized, an X11 iconify).
    let pointer = harness.pointer.clone();
    end_grab_for_hidden_window(&mut harness.state, &pointer, true, SERIAL_COUNTER.next_serial(), 0);
    app.sync(&mut harness);
    assert!(harness.pointer_held());
    assert!(app.events().is_empty(), "the window under the pointer does not get it");

    // Without dialogs a grab ends (a move, a resize), and the pointer enters what it is over.
    end_grab_for_hidden_window(&mut harness.state, &pointer, false, SERIAL_COUNTER.next_serial(), 0);
    app.sync(&mut harness);
    assert!(!harness.pointer.is_grabbed());
    let events = app.events();
    assert!(
        events.iter().any(|event| event.starts_with("pointer.enter")),
        "{events:?}"
    );
}
