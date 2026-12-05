//! Remote control on a whole compositor (the seat harness): who sees the manager, the consent
//! dialog and what its answers do, what each input request does to the surface under the pointer
//! or with the keyboard focus, the gate, the release of what an ended session held, and libei
//! connections with a real libei client (reis) on a thread.
//!
//! The clients here play three parts: the portal (a client with the portal's role, speaking
//! `skarn_remote_session_v1`), an application with a window that writes down what it is sent,
//! and the application that controls the seat through libei. Like the seat tests they need a DRM
//! render node for the backend to name; without one they print why and pass.

use std::{
    os::{fd::OwnedFd, unix::net::UnixStream},
    sync::{mpsc, Mutex},
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use skarn_ipc::Action;
use skarn_protocols::portal::v1::client::{
    skarn_remote_desktop_manager_v1::{Device, SkarnRemoteDesktopManagerV1},
    skarn_remote_session_v1::{self, Axis, SkarnRemoteSessionV1, State, Target},
};
use smithay::{
    backend::input::KeyState,
    reexports::reis::{
        ei,
        event::{DeviceCapability, EiEvent},
    },
    utils::{Logical, Point},
};
use wayland_client::{delegate_noop, Connection, QueueHandle, WEnum};

use super::remote::MAX_EIS_LINKS;
use crate::{
    client::ClientRole,
    input::{
        seat_tests::{Harness, Watchdog},
        InputSource,
    },
    ipc::actions::{ActionContext, ActionStart},
    synthetic::{
        virtual_tests::{add_output, button, compositor, key, App, Peer, Seen, BTN_LEFT, BTN_RIGHT, KEY_A, KEY_B, KEY_SHIFT},
        FLOOD_LIMIT,
    },
    ui::{consent::ConsentOutcome, indicator::Announced, Outcome},
};

const MANAGER: &str = "skarn_remote_desktop_manager_v1";
/// The xkb keycode of Esc.
const XKB_ESC: u32 = 9;
/// The keysyms the tests send.
const XK_A_UPPER: u32 = 0x41;
const XK_A_LOWER: u32 = 0x61;

/// The sockets `eis` events brought, until a test takes them. One compositor runs at a time.
static EIS: Mutex<Vec<OwnedFd>> = Mutex::new(Vec::new());

fn take_eis() -> Option<OwnedFd> {
    EIS.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).pop()
}

/// What the portal's side is told about its sessions, written out (`session.…`).
impl wayland_client::Dispatch<SkarnRemoteSessionV1, ()> for Seen {
    fn event(
        seen: &mut Self,
        _session: &SkarnRemoteSessionV1,
        event: skarn_remote_session_v1::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        use skarn_remote_session_v1::{DenyReason, Event};
        let event = match event {
            Event::Granted { devices } => {
                let bits = match devices {
                    WEnum::Value(devices) => devices.bits(),
                    WEnum::Unknown(bits) => bits,
                };
                format!("session.granted {bits}")
            }
            Event::Denied { reason } => match reason {
                WEnum::Value(DenyReason::Dismissed) => "session.denied dismissed".to_owned(),
                WEnum::Value(DenyReason::Unavailable) => "session.denied unavailable".to_owned(),
                other => format!("session.denied {other:?}"),
            },
            Event::Closed => "session.closed".to_owned(),
            Event::Eis { fd } => {
                EIS.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).push(fd);
                "session.eis".to_owned()
            }
            Event::EisUnavailable => "session.eis_unavailable".to_owned(),
            _ => return,
        };
        seen.events.push(event);
    }
}

delegate_noop!(Seen: SkarnRemoteDesktopManagerV1);

/// The portal's side: a client with the portal's role and the remote desktop manager.
struct Remote {
    peer: Peer,
    manager: SkarnRemoteDesktopManagerV1,
}

impl Remote {
    fn new(harness: &mut Harness) -> Remote {
        let mut peer = Peer::with_role(harness, ClientRole::Portal);
        let manager = peer.bind(MANAGER, 1);
        peer.sync(harness);
        EIS.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).clear();
        Remote { peer, manager }
    }

    /// A session asking for `devices`: the consent dialog is up.
    fn ask(&mut self, harness: &mut Harness, devices: Device) -> SkarnRemoteSessionV1 {
        let session = self.manager.create_session(
            "org.example.Remote".to_owned(),
            "Remote".to_owned(),
            String::new(),
            devices,
            &self.peer.qh,
            (),
        );
        self.peer.sync(harness);
        session
    }

    /// A session the user allowed `devices`.
    fn allowed(&mut self, harness: &mut Harness, devices: Device) -> SkarnRemoteSessionV1 {
        let session = self.ask(harness, devices);
        assert!(harness.state.ui.is_modal(), "the consent dialog is up");
        harness.state.ui_answer_visible(Outcome::Consent(ConsentOutcome::Allow));
        assert!(!harness.state.ui.is_modal());
        assert_eq!(self.events(harness), [format!("session.granted {}", devices.bits())]);
        session
    }

    /// What the sessions were told since the last call.
    fn events(&mut self, harness: &mut Harness) -> Vec<String> {
        self.peer.events_of(harness, "session.")
    }
}

fn point(x: f64, y: f64) -> Point<f64, Logical> {
    Point::from((x, y))
}

/*
 * The libei client
 */

/// What the libei client does next.
enum Step {
    /// Binds every capability of the seat (once) and waits until this many more devices are
    /// ready, which it reports.
    Devices(usize),
    /// Waits until the keyboard is told modifiers with some held down (or none), which it
    /// reports.
    Modifiers { held: bool },
    Key(u32, bool),
    Motion(f32, f32),
    MotionAbsolute(f32, f32),
    Button(u32, bool),
    Scroll(f32, f32),
    ScrollDiscrete(i32, i32),
    ScrollStop,
    TouchDown(u32, f32, f32),
    TouchMotion(u32, f32, f32),
    TouchUp(u32),
}

/// A region of a device: x, y, width, height and the mapping id.
type Region = (u32, u32, u32, u32, String);

/// What the libei client answers a step.
#[derive(Debug, PartialEq)]
enum Report {
    /// The devices that became ready, by name, with their regions.
    Devices(Vec<(String, Vec<Region>)>),
    /// The modifiers held down and the layout group.
    Modifiers(u32, u32),
    /// The input was sent.
    Sent,
}

/// An application with a libei connection, on a thread of its own: reis' client blocks.
struct Ei {
    steps: Option<mpsc::Sender<Step>>,
    reports: mpsc::Receiver<Report>,
    thread: Option<JoinHandle<()>>,
}

impl Ei {
    fn connect(socket: OwnedFd) -> Ei {
        let (steps, todo) = mpsc::channel();
        let (done, reports) = mpsc::channel();
        let thread = thread::spawn(move || ei_client(UnixStream::from(socket), &todo, &done));
        Ei {
            steps: Some(steps),
            reports,
            thread: Some(thread),
        }
    }

    /// Has the client do `step`, turning the compositor until it reports and once more for what
    /// it sent last.
    fn step(&self, harness: &mut Harness, step: Step) -> Report {
        self.steps.as_ref().unwrap().send(step).expect("the libei client runs");
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            turn(harness);
            match self.reports.recv_timeout(Duration::from_millis(2)) {
                Ok(report) => {
                    turn(harness);
                    return report;
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    assert!(Instant::now() < deadline, "the libei client never reported");
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => panic!("the libei client died"),
            }
        }
    }

    fn sent(&self, harness: &mut Harness, step: Step) {
        assert_eq!(self.step(harness, step), Report::Sent);
    }

    /// The application exits: its socket closes.
    fn disconnect(mut self) {
        self.steps = None;
        if let Some(thread) = self.thread.take() {
            thread.join().expect("the libei client ended in order");
        }
    }
}

impl Drop for Ei {
    fn drop(&mut self) {
        self.steps = None;
        if let Some(thread) = self.thread.take() {
            // A failed test takes the client's panic along, not a second one.
            let _ = thread.join();
        }
    }
}

/// A turn of the main loop, with the remote sessions' part of it.
fn turn(harness: &mut Harness) {
    harness.dispatch();
    harness.state.remote_refresh();
    harness.dispatch();
}

/// The libei client's thread: does the steps until their sender goes, then hangs up.
fn ei_client(socket: UnixStream, steps: &mpsc::Receiver<Step>, reports: &mpsc::Sender<Report>) {
    use ei::{button::ButtonState, keyboard::KeyState};
    let context = ei::Context::new(socket).expect("an ei context");
    let (connection, mut events) = context
        .handshake_blocking("skarn-test", ei::handshake::ContextType::Sender)
        .expect("the handshake");
    let mut devices: Vec<smithay::reexports::reis::event::Device> = Vec::new();
    let mut sequence = 0;
    let mut time = 0;
    for step in steps {
        let report = match step {
            Step::Devices(count) => {
                let mut ready = Vec::new();
                while ready.len() < count {
                    match events.next().expect("the connection is open").expect("a valid event") {
                        EiEvent::SeatAdded(added) => {
                            added.seat.bind_capabilities(
                                DeviceCapability::Keyboard
                                    | DeviceCapability::Pointer
                                    | DeviceCapability::PointerAbsolute
                                    | DeviceCapability::Button
                                    | DeviceCapability::Scroll
                                    | DeviceCapability::Touch,
                            );
                            connection.flush().expect("the bind is sent");
                        }
                        EiEvent::DeviceResumed(resumed) => {
                            let device = resumed.device;
                            sequence += 1;
                            device.device().start_emulating(connection.serial(), sequence);
                            connection.flush().expect("the start is sent");
                            let name = device.name().unwrap_or_default().to_owned();
                            let regions = device
                                .regions()
                                .iter()
                                .map(|region| {
                                    let id = region.mapping_id.clone().unwrap_or_default();
                                    (region.x, region.y, region.width, region.height, id)
                                })
                                .collect();
                            ready.push((name.clone(), regions));
                            // A device made anew replaces the one of its name.
                            devices.retain(|known| known.name() != Some(name.as_str()));
                            devices.push(device);
                        }
                        _ => {}
                    }
                }
                ready.sort();
                Report::Devices(ready)
            }
            Step::Modifiers { held } => loop {
                if let EiEvent::KeyboardModifiers(mods) =
                    events.next().expect("the connection is open").expect("a valid event")
                {
                    if (mods.depressed != 0) == held {
                        break Report::Modifiers(mods.depressed, mods.group);
                    }
                }
            },
            input => {
                let with = |capability| {
                    devices
                        .iter()
                        .find(|device| device.has_capability(capability))
                        .unwrap_or_else(|| panic!("no device with {capability:?}"))
                };
                let device = match input {
                    Step::Key(key, pressed) => {
                        let device = with(DeviceCapability::Keyboard);
                        let state = if pressed { KeyState::Press } else { KeyState::Released };
                        device.interface::<ei::Keyboard>().unwrap().key(key, state);
                        device
                    }
                    Step::Motion(dx, dy) => {
                        let device = with(DeviceCapability::Pointer);
                        device.interface::<ei::Pointer>().unwrap().motion_relative(dx, dy);
                        device
                    }
                    Step::MotionAbsolute(x, y) => {
                        let device = with(DeviceCapability::PointerAbsolute);
                        device.interface::<ei::PointerAbsolute>().unwrap().motion_absolute(x, y);
                        device
                    }
                    Step::Button(button, pressed) => {
                        let device = with(DeviceCapability::Pointer);
                        let state = if pressed { ButtonState::Press } else { ButtonState::Released };
                        device.interface::<ei::Button>().unwrap().button(button, state);
                        device
                    }
                    Step::Scroll(dx, dy) => {
                        let device = with(DeviceCapability::Pointer);
                        device.interface::<ei::Scroll>().unwrap().scroll(dx, dy);
                        device
                    }
                    Step::ScrollDiscrete(dx, dy) => {
                        let device = with(DeviceCapability::Pointer);
                        device.interface::<ei::Scroll>().unwrap().scroll_discrete(dx, dy);
                        device
                    }
                    Step::ScrollStop => {
                        let device = with(DeviceCapability::Pointer);
                        device.interface::<ei::Scroll>().unwrap().scroll_stop(1, 1, 0);
                        device
                    }
                    Step::TouchDown(id, x, y) => {
                        let device = with(DeviceCapability::Touch);
                        device.interface::<ei::Touchscreen>().unwrap().down(id, x, y);
                        device
                    }
                    Step::TouchMotion(id, x, y) => {
                        let device = with(DeviceCapability::Touch);
                        device.interface::<ei::Touchscreen>().unwrap().motion(id, x, y);
                        device
                    }
                    Step::TouchUp(id) => {
                        let device = with(DeviceCapability::Touch);
                        device.interface::<ei::Touchscreen>().unwrap().up(id);
                        device
                    }
                    Step::Devices(_) | Step::Modifiers { .. } => unreachable!(),
                };
                time += 1000;
                device.device().frame(connection.serial(), time);
                connection.flush().expect("the input is sent");
                Report::Sent
            }
        };
        if reports.send(report).is_err() {
            break;
        }
    }
}

/*
 * The manager and the consent dialog
 */

#[test]
fn the_manager_is_offered_to_the_portal_alone() {
    let Some(mut harness) = compositor() else {
        return;
    };
    let regular = Peer::with_role(&mut harness, ClientRole::Regular);
    assert_eq!(regular.offered(MANAGER), None);
    let dialog = Peer::with_role(&mut harness, ClientRole::PortalDialog { dialog: 1 });
    assert_eq!(dialog.offered(MANAGER), None);
    let portal = Peer::with_role(&mut harness, ClientRole::Portal);
    assert_eq!(portal.offered(MANAGER), Some(1));
}

#[test]
fn nothing_is_sent_before_the_answer_or_after_a_refusal() {
    let Some(mut harness) = compositor() else {
        return;
    };
    let (mut app, centre) = App::new(&mut harness);
    let mut remote = Remote::new(&mut harness);
    let session = remote.ask(&mut harness, Device::Keyboard | Device::Pointer);
    assert!(harness.state.ui.is_modal(), "the user is asked");
    assert!(remote.events(&mut harness).is_empty(), "no answer yet");
    assert_eq!(harness.state.portal.remote.granted(), 0);
    app.peer.events_of(&mut harness, "");

    // Not allowed yet: nothing moves, nothing is typed, and no libei connection is made.
    session.pointer_motion(50.0, 50.0);
    session.keyboard_keycode(KEY_A, State::Pressed);
    session.connect_eis();
    assert_eq!(remote.events(&mut harness), ["session.eis_unavailable"]);
    assert_eq!(harness.pointer(), centre.into());

    // Esc refuses.
    harness.key(XKB_ESC, KeyState::Pressed, InputSource::Physical, true);
    harness.key(XKB_ESC, KeyState::Released, InputSource::Physical, true);
    assert!(!harness.state.ui.is_modal());
    assert_eq!(remote.events(&mut harness), ["session.denied dismissed"]);

    session.pointer_motion(50.0, 50.0);
    session.keyboard_keycode(KEY_A, State::Pressed);
    session.connect_eis();
    assert_eq!(remote.events(&mut harness), ["session.eis_unavailable"]);
    assert_eq!(harness.pointer(), centre.into());
    assert!(app.peer.events_of(&mut harness, "keyboard.key").is_empty());
    assert_eq!(harness.state.portal.remote.granted(), 0);
    assert!(harness.state.synthetic.sources() == 0, "a refused session is no source of input");
}

#[test]
fn a_session_for_no_device_is_refused_without_a_dialog() {
    let Some(mut harness) = compositor() else {
        return;
    };
    let mut remote = Remote::new(&mut harness);
    let _session = remote.ask(&mut harness, Device::empty());
    assert!(!harness.state.ui.is_modal());
    assert_eq!(remote.events(&mut harness), ["session.denied unavailable"]);
}

#[test]
fn a_session_destroyed_while_the_user_is_asked_takes_its_dialog_along() {
    let Some(mut harness) = compositor() else {
        return;
    };
    let mut remote = Remote::new(&mut harness);
    let session = remote.ask(&mut harness, Device::Pointer);
    assert!(harness.state.ui.is_modal());
    session.destroy();
    remote.peer.sync(&mut harness);
    harness.state.ui_apply();
    assert!(!harness.state.ui.is_modal(), "nobody is left to answer");
    assert!(harness.state.synthetic.sources() == 0);
}

/*
 * The session's requests
 */

#[test]
fn an_allowed_session_points_clicks_scrolls_and_types() {
    let Some(mut harness) = compositor() else {
        return;
    };
    let (mut app, centre) = App::new(&mut harness);
    let mut remote = Remote::new(&mut harness);
    let session = remote.allowed(&mut harness, Device::Keyboard | Device::Pointer);
    assert_eq!(harness.state.portal.remote.granted(), 1);
    assert_eq!(harness.state.ui.indicator.announced(), Announced::Control);
    app.peer.events_of(&mut harness, "");

    // Relative motion, in logical pixels.
    session.pointer_motion(10.0, -5.0);
    remote.peer.sync(&mut harness);
    assert_eq!(harness.pointer(), point(centre.0 + 10.0, centre.1 - 5.0));

    // A click.
    session.pointer_button(BTN_LEFT, State::Pressed);
    session.pointer_button(BTN_LEFT, State::Released);
    // A release of what it does not hold, and a button that is none: nothing.
    session.pointer_button(BTN_RIGHT, State::Released);
    session.pointer_button(0x10_0000, State::Pressed);
    remote.peer.sync(&mut harness);
    assert_eq!(
        app.peer.events_of(&mut harness, "pointer.button"),
        [button(BTN_LEFT, true), button(BTN_LEFT, false)]
    );

    // A finger's scroll, and its end.
    session.pointer_axis(0.0, 12.5, 0);
    remote.peer.sync(&mut harness);
    let scroll = app.peer.events_of(&mut harness, "pointer.axis");
    assert!(scroll.contains(&"pointer.axis_source Value(Finger)".to_owned()), "{scroll:?}");
    assert!(scroll.contains(&"pointer.axis vertical 12.5".to_owned()), "{scroll:?}");
    assert!(!scroll.iter().any(|event| event.starts_with("pointer.axis_stop")), "{scroll:?}");
    session.pointer_axis(-3.0, 0.0, 1);
    remote.peer.sync(&mut harness);
    let scroll = app.peer.events_of(&mut harness, "pointer.axis");
    assert!(scroll.contains(&"pointer.axis horizontal -3".to_owned()), "{scroll:?}");
    assert!(scroll.contains(&"pointer.axis_stop horizontal".to_owned()), "{scroll:?}");
    assert!(scroll.contains(&"pointer.axis_stop vertical".to_owned()), "{scroll:?}");

    // Two notches of a wheel, up.
    session.pointer_axis_discrete(Axis::Vertical, -2);
    remote.peer.sync(&mut harness);
    let scroll = app.peer.events_of(&mut harness, "pointer.axis");
    assert!(scroll.contains(&"pointer.axis_source Value(Wheel)".to_owned()), "{scroll:?}");
    assert!(scroll.contains(&"pointer.axis vertical -30".to_owned()), "{scroll:?}");
    assert!(scroll.contains(&"pointer.axis_discrete vertical -2".to_owned()), "{scroll:?}");

    // A key by its code.
    session.keyboard_keycode(KEY_A, State::Pressed);
    session.keyboard_keycode(KEY_A, State::Released);
    session.keyboard_keycode(KEY_B, State::Released);
    session.keyboard_keycode(0x10_0000, State::Pressed);
    remote.peer.sync(&mut harness);
    assert_eq!(
        app.peer.events_of(&mut harness, "keyboard.key"),
        [key(KEY_A, true), key(KEY_A, false)]
    );

    // A keysym: the key that types it, with the Shift its level needs, which goes up with it.
    session.keyboard_keysym(XK_A_UPPER, State::Pressed);
    session.keyboard_keysym(XK_A_UPPER, State::Released);
    session.keyboard_keysym(XK_A_LOWER, State::Pressed);
    session.keyboard_keysym(XK_A_LOWER, State::Released);
    // No key types this one.
    session.keyboard_keysym(0x0100_4e2d, State::Pressed);
    session.keyboard_keysym(0x0100_4e2d, State::Released);
    remote.peer.sync(&mut harness);
    assert_eq!(
        app.peer.events_of(&mut harness, "keyboard.key"),
        [
            key(KEY_SHIFT, true),
            key(KEY_A, true),
            key(KEY_A, false),
            key(KEY_SHIFT, false),
            key(KEY_A, true),
            key(KEY_A, false),
        ]
    );
    assert!(harness.state.running, "no key of a session fires a bind");
}

#[test]
fn positions_are_inside_an_output_a_window_or_every_output() {
    let Some(mut harness) = compositor() else {
        return;
    };
    add_output(&mut harness, "B", (1280, 720), (1920, 100));
    let (_app, centre) = App::new(&mut harness);
    let mut remote = Remote::new(&mut harness);
    let session = remote.allowed(&mut harness, Device::Pointer);
    let go = |harness: &mut Harness, remote: &mut Remote, target: Target, name: &str, x: f64, y: f64| {
        session.pointer_motion_absolute(target, name.to_owned(), x, y);
        remote.peer.sync(harness);
        harness.pointer()
    };

    assert_eq!(go(&mut harness, &mut remote, Target::Output, "A", 100.5, 200.25), point(100.5, 200.25));
    assert_eq!(go(&mut harness, &mut remote, Target::Output, "B", 10.0, 20.0), point(1930.0, 120.0));
    // What is past the target's edge is its edge.
    assert_eq!(go(&mut harness, &mut remote, Target::Output, "B", 5000.0, -4.0), point(3199.0, 100.0));
    // An output that is gone: nothing.
    assert_eq!(go(&mut harness, &mut remote, Target::Output, "C", 1.0, 1.0), point(3199.0, 100.0));
    // Every output, as laid out: the box around them starts at A's corner.
    assert_eq!(go(&mut harness, &mut remote, Target::AllOutputs, "", 2000.0, 150.0), point(2000.0, 150.0));

    // A window: its client area, wherever it is.
    harness.state.capture_refresh();
    let (identifier, origin, size) = {
        let toplevel = harness.state.capture.toplevels().next().expect("the window is listed");
        let origin = harness.state.space.element_location(toplevel.window).expect("it is mapped");
        (toplevel.identifier.to_string(), origin, toplevel.window.geometry().size)
    };
    assert_eq!(
        point(centre.0, centre.1),
        origin.to_f64() + point(f64::from(size.w / 2), f64::from(size.h / 2)),
        "the application's window"
    );
    assert_eq!(
        go(&mut harness, &mut remote, Target::Toplevel, &identifier, 30.0, 40.0),
        origin.to_f64() + point(30.0, 40.0)
    );
    assert_eq!(
        go(&mut harness, &mut remote, Target::Toplevel, &identifier, 1e6, 1e6),
        origin.to_f64() + point(f64::from(size.w - 1), f64::from(size.h - 1))
    );
    let before = harness.pointer();
    assert_eq!(go(&mut harness, &mut remote, Target::Toplevel, "no such window", 1.0, 1.0), before);
}

#[test]
fn a_session_sends_only_what_it_was_granted() {
    let Some(mut harness) = compositor() else {
        return;
    };
    let (mut app, centre) = App::new(&mut harness);
    let mut remote = Remote::new(&mut harness);
    let session = remote.allowed(&mut harness, Device::Keyboard);
    assert!(harness.state.seat.get_touch().is_none(), "no touchscreen was asked for");
    app.peer.events_of(&mut harness, "");

    session.pointer_motion(40.0, 40.0);
    session.pointer_motion_absolute(Target::Output, "A".to_owned(), 5.0, 5.0);
    session.pointer_button(BTN_LEFT, State::Pressed);
    session.pointer_axis_discrete(Axis::Vertical, 1);
    session.touch_down(Target::Output, "A".to_owned(), 0, centre.0, centre.1);
    session.keyboard_keycode(KEY_A, State::Pressed);
    session.keyboard_keycode(KEY_A, State::Released);
    remote.peer.sync(&mut harness);
    assert_eq!(harness.pointer(), centre.into());
    let events = app.peer.events_of(&mut harness, "");
    assert!(!events.iter().any(|event| event.starts_with("pointer.")), "{events:?}");
    let keys: Vec<&String> = events.iter().filter(|event| event.starts_with("keyboard.key")).collect();
    assert_eq!(keys, [&key(KEY_A, true), &key(KEY_A, false)]);
}

#[test]
fn fingers_of_a_session_touch_the_window() {
    let _watchdog = Watchdog::new("fingers of a session");
    let Some(mut harness) = compositor() else {
        return;
    };
    let mut app = harness.connect();
    let _toplevel = app.window(&mut harness, 300, 200);
    let mapped = harness.state.space.elements().last().cloned().expect("the window is mapped");
    let geometry = harness.state.space.element_geometry(&mapped).expect("it is in the space");
    let centre = point(
        f64::from(geometry.loc.x + geometry.size.w / 2),
        f64::from(geometry.loc.y + geometry.size.h / 2),
    );
    let (_, origin) = harness.state.surface_under(centre).expect("a surface at the centre");
    let local = centre - origin;

    let mut remote = Remote::new(&mut harness);
    assert!(harness.state.seat.get_touch().is_none());
    let session = remote.allowed(&mut harness, Device::Touchscreen);
    assert!(harness.state.seat.get_touch().is_some(), "the seat has a touchscreen while the session runs");
    let _touch = app.touch(&mut harness);
    app.sync(&mut harness);
    app.events();

    session.touch_down(Target::Output, "A".to_owned(), 3, centre.x, centre.y);
    session.touch_motion(Target::Output, "A".to_owned(), 3, centre.x + 10.0, centre.y + 5.0);
    // A finger that is not down does not move, and a seventeenth is none.
    session.touch_motion(Target::Output, "A".to_owned(), 4, centre.x, centre.y);
    session.touch_down(Target::Output, "A".to_owned(), 16, centre.x, centre.y);
    session.touch_up(3);
    session.touch_up(3);
    remote.peer.sync(&mut harness);
    app.sync(&mut harness);
    let touches: Vec<String> = app
        .events()
        .into_iter()
        .filter(|event| event.starts_with("touch.") && event != "touch.frame")
        .collect();
    assert_eq!(touches.len(), 3, "{touches:?}");
    let finger = touches[0].split(' ').nth(1).expect("the finger's id").to_owned();
    assert_eq!(
        touches,
        [
            format!("touch.down {finger} {} {}", local.x, local.y),
            format!("touch.motion {finger} {} {}", local.x + 10.0, local.y + 5.0),
            format!("touch.up {finger}"),
        ]
    );

    // A finger left down when the session ends was no touch.
    session.touch_down(Target::Output, "A".to_owned(), 0, centre.x, centre.y);
    remote.peer.sync(&mut harness);
    app.sync(&mut harness);
    assert!(app.events().iter().any(|event| event.starts_with("touch.down")));
    session.destroy();
    remote.peer.sync(&mut harness);
    app.sync(&mut harness);
    let events = app.events();
    assert!(events.contains(&"touch.cancel".to_owned()), "{events:?}");
    assert!(harness.state.seat.get_touch().is_none(), "the touchscreen went with the session");
    assert_eq!(harness.state.touch.fingers(), 0);
}

/*
 * The gate and the end
 */

#[test]
fn input_is_dropped_while_the_session_is_locked_and_what_was_held_is_released() {
    let Some(mut harness) = compositor() else {
        return;
    };
    let (mut app, centre) = App::new(&mut harness);
    let mut remote = Remote::new(&mut harness);
    let session = remote.allowed(&mut harness, Device::Keyboard | Device::Pointer);
    app.peer.events_of(&mut harness, "");

    session.pointer_button(BTN_LEFT, State::Pressed);
    session.keyboard_keysym(XK_A_UPPER, State::Pressed);
    remote.peer.sync(&mut harness);
    assert_eq!(
        app.peer.events_of(&mut harness, "pointer.button"),
        [button(BTN_LEFT, true)]
    );

    harness.state.on_lock_changed(true);
    let events = app.peer.events_of(&mut harness, "");
    assert!(events.contains(&button(BTN_LEFT, false)), "the closing gate released it: {events:?}");
    session.pointer_motion(50.0, 50.0);
    session.pointer_button(BTN_RIGHT, State::Pressed);
    session.keyboard_keycode(KEY_B, State::Pressed);
    session.keyboard_keysym(XK_A_UPPER, State::Released);
    remote.peer.sync(&mut harness);
    assert_eq!(harness.pointer(), centre.into(), "the pointer did not move");
    let events = app.peer.events_of(&mut harness, "");
    assert!(
        !events
            .iter()
            .any(|event| event.starts_with("pointer.button") || event.ends_with("pressed")),
        "{events:?}"
    );
    assert_eq!(harness.state.portal.remote.granted(), 1, "the session waits for the unlock");

    // Unlocked: it goes on, and a keysym the gate released is pressed anew.
    harness.state.on_lock_changed(false);
    app.peer.events_of(&mut harness, "");
    session.keyboard_keysym(XK_A_UPPER, State::Pressed);
    session.keyboard_keysym(XK_A_UPPER, State::Released);
    remote.peer.sync(&mut harness);
    assert_eq!(
        app.peer.events_of(&mut harness, "keyboard.key"),
        [key(KEY_SHIFT, true), key(KEY_A, true), key(KEY_A, false), key(KEY_SHIFT, false)]
    );
}

#[test]
fn a_destroyed_session_releases_what_it_held() {
    let Some(mut harness) = compositor() else {
        return;
    };
    let (mut app, _) = App::new(&mut harness);
    let mut remote = Remote::new(&mut harness);
    let session = remote.allowed(&mut harness, Device::Keyboard | Device::Pointer);
    app.peer.events_of(&mut harness, "");
    session.pointer_button(BTN_LEFT, State::Pressed);
    session.keyboard_keycode(KEY_A, State::Pressed);
    remote.peer.sync(&mut harness);
    app.peer.events_of(&mut harness, "");

    session.destroy();
    remote.peer.sync(&mut harness);
    let events = app.peer.events_of(&mut harness, "");
    assert!(events.contains(&button(BTN_LEFT, false)), "{events:?}");
    assert!(events.contains(&key(KEY_A, false)), "{events:?}");
    assert_eq!(harness.state.portal.remote.granted(), 0);
    assert!(harness.state.synthetic.sources() == 0);
}

#[test]
fn stop_sharing_ends_remote_control() {
    let Some(mut harness) = compositor() else {
        return;
    };
    let (mut app, centre) = App::new(&mut harness);
    let mut remote = Remote::new(&mut harness);
    let session = remote.allowed(&mut harness, Device::Pointer);
    // A second one the user is still asked about stays with its dialog.
    let _asking = remote.ask(&mut harness, Device::Keyboard);
    harness.state.ui_answer_visible(Outcome::Consent(ConsentOutcome::Allow));
    assert_eq!(remote.events(&mut harness), ["session.granted 1"]);
    assert_eq!(harness.state.portal.remote.granted(), 2);
    app.peer.events_of(&mut harness, "");
    session.pointer_button(BTN_LEFT, State::Pressed);
    remote.peer.sync(&mut harness);

    let start = harness.state.run_action(&Action::StopSharing {}, &ActionContext::bind());
    let ActionStart::Done(Ok(reply)) = start else {
        panic!("stop-sharing answers at once");
    };
    assert_eq!(reply.stopped, Some(2), "both sessions");
    assert_eq!(remote.events(&mut harness), ["session.closed", "session.closed"]);
    assert_eq!(harness.state.portal.remote.granted(), 0);
    assert_eq!(
        app.peer.events_of(&mut harness, "pointer.button"),
        [button(BTN_LEFT, true), button(BTN_LEFT, false)]
    );

    // The object is inert until the portal destroys it.
    session.pointer_motion(30.0, 30.0);
    session.connect_eis();
    assert_eq!(remote.events(&mut harness), ["session.eis_unavailable"]);
    assert_eq!(harness.pointer(), centre.into());
    assert!(harness.state.synthetic.sources() == 0);
}

#[test]
fn a_flood_ends_the_session_and_not_the_portal() {
    let Some(mut harness) = compositor() else {
        return;
    };
    let mut remote = Remote::new(&mut harness);
    let session = remote.allowed(&mut harness, Device::Pointer);
    let mut sent = 0u32;
    let ended = loop {
        for _ in 0..100 {
            session.pointer_motion(0.0, 0.0);
            sent += 1;
        }
        remote.peer.sync(&mut harness);
        if harness.state.portal.remote.granted() == 0 {
            break true;
        }
        if sent >= 100_000 {
            break false;
        }
    };
    assert!(ended, "{sent} events and the session still runs");
    assert!(f64::from(sent) > FLOOD_LIMIT, "ended after {sent} events");
    assert_eq!(remote.events(&mut harness), ["session.closed"]);
    assert!(remote.peer.try_sync(&mut harness).is_ok(), "the portal is still connected");
    assert!(harness.state.synthetic.sources() == 0);
}

/*
 * libei
 */

#[test]
fn a_libei_connection_has_the_devices_granted_and_its_input_reaches_the_seat() {
    let _watchdog = Watchdog::new("a libei connection");
    let Some(mut harness) = compositor() else {
        return;
    };
    let (mut app, centre) = App::new(&mut harness);
    let mut remote = Remote::new(&mut harness);
    let session = remote.allowed(&mut harness, Device::Keyboard | Device::Pointer);
    session.connect_eis();
    assert_eq!(remote.events(&mut harness), ["session.eis"]);
    let ei = Ei::connect(take_eis().expect("the socket came with the event"));
    assert_eq!(harness.state.portal.remote.links(), 1);

    // A keyboard, a pointer and an absolute pointer, which points in the output's region; no
    // touchscreen, which was not asked for.
    let whole = vec![(0, 0, 1920, 1080, "A".to_owned())];
    assert_eq!(
        ei.step(&mut harness, Step::Devices(3)),
        Report::Devices(vec![
            ("Skarn absolute pointer".to_owned(), whole),
            ("Skarn keyboard".to_owned(), Vec::new()),
            ("Skarn pointer".to_owned(), Vec::new()),
        ])
    );
    app.peer.events_of(&mut harness, "");

    ei.sent(&mut harness, Step::Key(KEY_A, true));
    ei.sent(&mut harness, Step::Key(KEY_A, false));
    assert_eq!(
        app.peer.events_of(&mut harness, "keyboard.key"),
        [key(KEY_A, true), key(KEY_A, false)]
    );

    ei.sent(&mut harness, Step::Motion(7.0, 3.0));
    assert_eq!(harness.pointer(), point(centre.0 + 7.0, centre.1 + 3.0));
    ei.sent(&mut harness, Step::MotionAbsolute(400.0, 300.0));
    assert_eq!(harness.pointer(), point(400.0, 300.0));
    ei.sent(&mut harness, Step::MotionAbsolute(centre.0 as f32, centre.1 as f32));
    assert_eq!(harness.pointer(), centre.into());
    app.peer.events_of(&mut harness, "");

    ei.sent(&mut harness, Step::Button(BTN_LEFT, true));
    ei.sent(&mut harness, Step::Button(BTN_LEFT, false));
    assert_eq!(
        app.peer.events_of(&mut harness, "pointer.button"),
        [button(BTN_LEFT, true), button(BTN_LEFT, false)]
    );

    // A notch of a wheel is 120 to libei.
    ei.sent(&mut harness, Step::ScrollDiscrete(0, 120));
    let scroll = app.peer.events_of(&mut harness, "pointer.axis");
    assert!(scroll.contains(&"pointer.axis vertical 15".to_owned()), "{scroll:?}");
    assert!(scroll.contains(&"pointer.axis_discrete vertical 1".to_owned()), "{scroll:?}");
    ei.sent(&mut harness, Step::Scroll(-4.5, 0.0));
    let scroll = app.peer.events_of(&mut harness, "pointer.axis");
    assert!(scroll.contains(&"pointer.axis horizontal -4.5".to_owned()), "{scroll:?}");
    ei.sent(&mut harness, Step::ScrollStop);
    let scroll = app.peer.events_of(&mut harness, "pointer.axis");
    assert!(scroll.contains(&"pointer.axis_stop horizontal".to_owned()), "{scroll:?}");

    // The keyboard is told the seat's modifiers and layout group: when it appears, and when
    // they change (Shift, held on the user's own keyboard).
    assert_eq!(ei.step(&mut harness, Step::Modifiers { held: false }), Report::Modifiers(0, 0));
    harness.key(50, KeyState::Pressed, InputSource::Physical, true);
    let Report::Modifiers(depressed, group) = ei.step(&mut harness, Step::Modifiers { held: true }) else {
        panic!("the modifiers were asked for");
    };
    assert_eq!((depressed & 1, group), (1, 0), "Shift is the first modifier");
    harness.key(50, KeyState::Released, InputSource::Physical, true);
    app.peer.events_of(&mut harness, "");

    // The application exits with a button down: the button comes up, the session stays.
    ei.sent(&mut harness, Step::Button(BTN_RIGHT, true));
    assert_eq!(
        app.peer.events_of(&mut harness, "pointer.button"),
        [button(BTN_RIGHT, true)]
    );
    ei.disconnect();
    let deadline = Instant::now() + Duration::from_secs(10);
    while harness.state.portal.remote.links() > 0 {
        assert!(Instant::now() < deadline, "the closed connection was never noticed");
        turn(&mut harness);
    }
    assert_eq!(
        app.peer.events_of(&mut harness, "pointer.button"),
        [button(BTN_RIGHT, false)]
    );
    assert_eq!(harness.state.portal.remote.granted(), 1);
    assert_eq!(harness.state.synthetic.sources(), 1, "the session's own source is left");
}

#[test]
fn libei_regions_follow_the_layout_and_never_go_negative() {
    let _watchdog = Watchdog::new("libei regions");
    let Some(mut harness) = compositor() else {
        return;
    };
    // An output left of the first: the layout starts at -1280.
    add_output(&mut harness, "B", (1280, 720), (-1280, 0));
    let mut remote = Remote::new(&mut harness);
    let session = remote.allowed(&mut harness, Device::Pointer | Device::Touchscreen);
    session.connect_eis();
    assert_eq!(remote.events(&mut harness), ["session.eis"]);
    let ei = Ei::connect(take_eis().expect("the socket came with the event"));

    // The whole layout is moved to the origin: B first, A after it.
    let moved = vec![(1280, 0, 1920, 1080, "A".to_owned()), (0, 0, 1280, 720, "B".to_owned())];
    assert_eq!(
        ei.step(&mut harness, Step::Devices(3)),
        Report::Devices(vec![
            ("Skarn absolute pointer".to_owned(), moved.clone()),
            ("Skarn pointer".to_owned(), Vec::new()),
            ("Skarn touchscreen".to_owned(), moved),
        ])
    );
    // A position in B's region is on B, one in A's on A.
    ei.sent(&mut harness, Step::MotionAbsolute(10.0, 20.0));
    assert_eq!(harness.pointer(), point(-1270.0, 20.0));
    ei.sent(&mut harness, Step::MotionAbsolute(1380.0, 50.0));
    assert_eq!(harness.pointer(), point(100.0, 50.0));

    // A third output: the absolute devices are made anew with its region.
    add_output(&mut harness, "C", (800, 600), (1920, 0));
    let grown = vec![
        (1280, 0, 1920, 1080, "A".to_owned()),
        (0, 0, 1280, 720, "B".to_owned()),
        (3200, 0, 800, 600, "C".to_owned()),
    ];
    assert_eq!(
        ei.step(&mut harness, Step::Devices(2)),
        Report::Devices(vec![
            ("Skarn absolute pointer".to_owned(), grown.clone()),
            ("Skarn touchscreen".to_owned(), grown),
        ])
    );
    ei.sent(&mut harness, Step::MotionAbsolute(3210.0, 5.0));
    assert_eq!(harness.pointer(), point(1930.0, 5.0));

    // Fingers: libei's touch ids are the application's own, each a slot of the seat's.
    ei.sent(&mut harness, Step::TouchDown(7001, 1290.0, 10.0));
    assert_eq!(harness.state.touch.fingers(), 1);
    ei.sent(&mut harness, Step::TouchMotion(7001, 1300.0, 15.0));
    // A finger that is not down neither moves nor lifts.
    ei.sent(&mut harness, Step::TouchMotion(9, 1300.0, 15.0));
    ei.sent(&mut harness, Step::TouchUp(9));
    assert_eq!(harness.state.touch.fingers(), 1);
    ei.sent(&mut harness, Step::TouchUp(7001));
    assert_eq!(harness.state.touch.fingers(), 0);
    // The session ends with a finger down.
    ei.sent(&mut harness, Step::TouchDown(9, 1400.0, 10.0));
    assert_eq!(harness.state.touch.fingers(), 1);
    session.destroy();
    remote.peer.sync(&mut harness);
    assert_eq!(harness.state.touch.fingers(), 0);
    assert_eq!(harness.state.portal.remote.links(), 0);
    assert!(harness.state.synthetic.sources() == 0);
    assert!(harness.state.seat.get_touch().is_none());
    drop(ei);
}

#[test]
fn a_session_has_only_so_many_libei_connections() {
    let Some(mut harness) = compositor() else {
        return;
    };
    let mut remote = Remote::new(&mut harness);
    let session = remote.allowed(&mut harness, Device::Pointer);
    for _ in 0..MAX_EIS_LINKS {
        session.connect_eis();
    }
    assert_eq!(remote.events(&mut harness), vec!["session.eis"; MAX_EIS_LINKS]);
    session.connect_eis();
    assert_eq!(remote.events(&mut harness), ["session.eis_unavailable"]);
    assert_eq!(harness.state.portal.remote.links(), MAX_EIS_LINKS);
    // Each is a source of its own, beside the session's.
    assert_eq!(harness.state.synthetic.sources(), MAX_EIS_LINKS + 1);
    session.destroy();
    remote.peer.sync(&mut harness);
    assert!(harness.state.synthetic.sources() == 0);
    assert_eq!(harness.state.portal.remote.links(), 0);
}
