//! Both sides of the remote control half of `skarn_portal_v1` in one process:
//! `skarn_remote_desktop_manager_v1` and `skarn_remote_session_v1`, as `roundtrip.rs` has the
//! rest of the protocol.
//!
//! `every_remote_message_round_trips` sends every request of both interfaces and has the
//! compositor answer with every event, so an argument that does not survive the wire (a fixed,
//! a signed step count, a bitfield of the other interface, the socket of `eis`) or a global
//! shown to the wrong client fails here rather than in a live session. The compositor is a
//! stub: what it answers is scripted, not Skarn's policy.

use std::io::{Read, Write};
use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::sync::Arc;

use skarn_protocols::portal::v1::{client, server};
use wayland_client::protocol::{wl_callback, wl_registry};
use wayland_client::{Connection, EventQueue, Proxy, QueueHandle};
use wayland_server::backend::ClientData;
use wayland_server::{Client, DataInit, Display, DisplayHandle, GlobalDispatch, New, Resource, WEnum};

use client::skarn_remote_desktop_manager_v1::{Device, SkarnRemoteDesktopManagerV1};
use client::skarn_remote_session_v1::{Axis, SkarnRemoteSessionV1, State, Target};
use server::skarn_remote_desktop_manager_v1 as server_manager;
use server::skarn_remote_session_v1 as server_session;

const MANAGER: &str = "skarn_remote_desktop_manager_v1";

/// Stand-in for Skarn's `ClientState`: whether the client is the portal.
struct Role {
    portal: bool,
}

impl ClientData for Role {}

/// A compositor that logs every request and answers from a script: a session for at least one
/// device is `granted` what it asked for and `closed` at its first `touch_up`; one for none is
/// `denied(unavailable)`, one for the keyboard alone `denied(dismissed)`. `connect_eis` is
/// answered `eis` with one end of a socket pair whose other end says "eis", then
/// `eis_unavailable` from the second on.
#[derive(Default)]
struct Compositor {
    requests: Vec<String>,
    connected: usize,
    sockets: Vec<UnixStream>,
}

impl GlobalDispatch<server_manager::SkarnRemoteDesktopManagerV1, ()> for Compositor {
    fn bind(
        _: &mut Self,
        _: &DisplayHandle,
        _: &Client,
        resource: New<server_manager::SkarnRemoteDesktopManagerV1>,
        _: &(),
        data_init: &mut DataInit<'_, Self>,
    ) {
        data_init.init(resource, ());
    }

    fn can_view(client: Client, _: &()) -> bool {
        client.get_data::<Role>().is_some_and(|role| role.portal)
    }
}

impl wayland_server::Dispatch<server_manager::SkarnRemoteDesktopManagerV1, ()> for Compositor {
    fn request(
        state: &mut Self,
        _: &Client,
        _: &server_manager::SkarnRemoteDesktopManagerV1,
        request: server_manager::Request,
        _: &(),
        _: &DisplayHandle,
        data_init: &mut DataInit<'_, Self>,
    ) {
        use server_manager::{Device, Request};
        use server_session::DenyReason;
        match request {
            Request::CreateSession {
                id,
                app_id,
                app_name,
                parent_window,
                devices,
            } => {
                let session = data_init.init(id, ());
                let devices = match devices {
                    WEnum::Value(devices) => devices,
                    WEnum::Unknown(bits) => Device::from_bits_truncate(bits),
                };
                state.requests.push(format!(
                    "manager.create_session {app_id:?} {app_name:?} {parent_window:?} {:#x}",
                    devices.bits()
                ));
                if devices.is_empty() {
                    session.denied(DenyReason::Unavailable);
                } else if devices == Device::Keyboard {
                    session.denied(DenyReason::Dismissed);
                } else {
                    session.granted(devices);
                }
            }
            Request::Destroy => state.requests.push("manager.destroy".into()),
            _ => unreachable!("a request the XML does not have"),
        }
    }
}

impl wayland_server::Dispatch<server_session::SkarnRemoteSessionV1, ()> for Compositor {
    fn request(
        state: &mut Self,
        _: &Client,
        session: &server_session::SkarnRemoteSessionV1,
        request: server_session::Request,
        _: &(),
        _: &DisplayHandle,
        _: &mut DataInit<'_, Self>,
    ) {
        use server_session::Request;
        let line = match request {
            Request::PointerMotion { dx, dy } => format!("pointer_motion {dx} {dy}"),
            Request::PointerMotionAbsolute { target, name, x, y } => {
                format!("pointer_motion_absolute {target:?} {name:?} {x} {y}")
            }
            Request::PointerButton { button, state } => format!("pointer_button {button:#x} {state:?}"),
            Request::PointerAxis { dx, dy, finish } => format!("pointer_axis {dx} {dy} {finish}"),
            Request::PointerAxisDiscrete { axis, steps } => format!("pointer_axis_discrete {axis:?} {steps}"),
            Request::KeyboardKeycode { keycode, state } => format!("keyboard_keycode {keycode} {state:?}"),
            Request::KeyboardKeysym { keysym, state } => format!("keyboard_keysym {keysym:#x} {state:?}"),
            Request::TouchDown {
                target,
                name,
                slot,
                x,
                y,
            } => format!("touch_down {target:?} {name:?} {slot} {x} {y}"),
            Request::TouchMotion {
                target,
                name,
                slot,
                x,
                y,
            } => format!("touch_motion {target:?} {name:?} {slot} {x} {y}"),
            Request::TouchUp { slot } => {
                session.closed();
                format!("touch_up {slot}")
            }
            Request::ConnectEis => {
                state.connected += 1;
                if state.connected == 1 {
                    let (mut ours, theirs) = UnixStream::pair().expect("socket pair");
                    ours.write_all(b"eis").expect("the socket takes three bytes");
                    // The message duplicates the descriptor: theirs closes with this block.
                    session.eis(theirs.as_fd());
                    state.sockets.push(ours);
                } else {
                    session.eis_unavailable();
                }
                "connect_eis".into()
            }
            Request::Destroy => "destroy".into(),
            _ => unreachable!("a request the XML does not have"),
        };
        state.requests.push(format!("session.{line}"));
    }
}

/// The portal's side: what it was told, written out.
#[derive(Default)]
struct Portal {
    globals: Vec<(u32, String, u32)>,
    syncs: usize,
    events: Vec<String>,
    sockets: Vec<OwnedFd>,
}

impl wayland_client::Dispatch<wl_registry::WlRegistry, ()> for Portal {
    fn event(
        state: &mut Self,
        _: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_registry::Event::Global {
            name,
            interface,
            version,
        } = event
        {
            state.globals.push((name, interface, version));
        }
    }
}

impl wayland_client::Dispatch<wl_callback::WlCallback, ()> for Portal {
    fn event(
        state: &mut Self,
        _: &wl_callback::WlCallback,
        _: wl_callback::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        state.syncs += 1;
    }
}

wayland_client::delegate_noop!(Portal: SkarnRemoteDesktopManagerV1);

impl wayland_client::Dispatch<SkarnRemoteSessionV1, &'static str> for Portal {
    fn event(
        state: &mut Self,
        _: &SkarnRemoteSessionV1,
        event: client::skarn_remote_session_v1::Event,
        label: &&'static str,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        use client::skarn_remote_session_v1::Event;
        let line = match event {
            Event::Granted { devices } => format!("granted {devices:?}"),
            Event::Denied { reason } => format!("denied {reason:?}"),
            Event::Closed => "closed".into(),
            Event::Eis { fd } => {
                state.sockets.push(fd);
                "eis".into()
            }
            Event::EisUnavailable => "eis_unavailable".into(),
            _ => unreachable!("an event the XML does not have"),
        };
        state.events.push(format!("{label}.{line}"));
    }
}

struct Peer {
    conn: Connection,
    queue: EventQueue<Portal>,
    registry: wl_registry::WlRegistry,
    state: Portal,
}

struct Server {
    display: Display<Compositor>,
    state: Compositor,
}

impl Server {
    fn new() -> Server {
        let display = Display::new().expect("wayland display");
        display
            .handle()
            .create_global::<Compositor, server_manager::SkarnRemoteDesktopManagerV1, ()>(1, ());
        Server {
            display,
            state: Compositor::default(),
        }
    }

    fn connect(&mut self, portal: bool) -> Peer {
        let (server_end, client_end) = UnixStream::pair().expect("socket pair");
        self.display
            .handle()
            .insert_client(server_end, Arc::new(Role { portal }))
            .expect("insert client");
        let conn = Connection::from_socket(client_end).expect("client connection");
        let queue = conn.new_event_queue();
        let registry = conn.display().get_registry(&queue.handle(), ());
        let mut peer = Peer {
            conn,
            queue,
            registry,
            state: Portal::default(),
        };
        peer.roundtrip(self);
        peer
    }
}

impl Peer {
    /// Sends what is queued and returns once everything the compositor answered has been
    /// dispatched.
    fn roundtrip(&mut self, server: &mut Server) {
        let syncs = self.state.syncs;
        let _callback = self.conn.display().sync(&self.queue.handle(), ());
        for _ in 0..16 {
            self.conn.flush().expect("client flush");
            server
                .display
                .dispatch_clients(&mut server.state)
                .expect("server dispatch");
            server.display.flush_clients().expect("server flush");
            self.queue.blocking_dispatch(&mut self.state).expect("client dispatch");
            if self.state.syncs > syncs {
                return;
            }
        }
        panic!("the compositor never answered wl_display.sync");
    }

    fn global(&self, interface: &str) -> Option<(u32, u32)> {
        self.state
            .globals
            .iter()
            .find(|(_, name, _)| name == interface)
            .map(|(name, _, version)| (*name, *version))
    }
}

#[test]
fn every_remote_message_round_trips() {
    let mut server = Server::new();
    // An ordinary client never sees the global ...
    let regular = server.connect(false);
    assert_eq!(regular.global(MANAGER), None);
    // ... the portal does.
    let mut portal = server.connect(true);
    let (name, version) = portal.global(MANAGER).expect("the remote desktop global");
    assert_eq!(version, 1);
    let qh = portal.queue.handle();
    let manager: SkarnRemoteDesktopManagerV1 = portal.registry.bind(name, 1, &qh, ());

    // Three sessions: every device, none, and the keyboard alone.
    let all = Device::Keyboard | Device::Pointer | Device::Touchscreen;
    let session = manager.create_session(
        "org.example.Remote".into(),
        "Remote".into(),
        "wayland:handle".into(),
        all,
        &qh,
        "all",
    );
    let none = manager.create_session(String::new(), String::new(), String::new(), Device::empty(), &qh, "none");
    let keyboard = manager.create_session("kbd".into(), String::new(), String::new(), Device::Keyboard, &qh, "kbd");
    assert_eq!(session.version(), 1, "a session has its manager's version");
    portal.roundtrip(&mut server);
    assert_eq!(
        std::mem::take(&mut server.state.requests),
        [
            r#"manager.create_session "org.example.Remote" "Remote" "wayland:handle" 0x7"#,
            r#"manager.create_session "" "" "" 0x0"#,
            r#"manager.create_session "kbd" "" "" 0x1"#,
        ]
    );
    assert_eq!(
        std::mem::take(&mut portal.state.events),
        [
            "all.granted Value(Device(Keyboard | Pointer | Touchscreen))",
            "none.denied Value(Unavailable)",
            "kbd.denied Value(Dismissed)",
        ]
    );

    // Every input request, with values that are not whole numbers, negative ones, and an empty
    // and a long name.
    session.pointer_motion(1.5, -2.25);
    session.pointer_motion_absolute(Target::Output, "DP-1".into(), 100.5, 0.0);
    session.pointer_motion_absolute(Target::Toplevel, "f3a9c0de5b7a4e1f8d2c6b9a0e4f7d13".into(), 0.0, 7.75);
    session.pointer_motion_absolute(Target::AllOutputs, String::new(), 4000.0, 2000.0);
    session.pointer_button(0x110, State::Pressed);
    session.pointer_button(0x110, State::Released);
    session.pointer_axis(0.0, -12.5, 0);
    session.pointer_axis(0.0, 0.0, 1);
    session.pointer_axis_discrete(Axis::Vertical, -3);
    session.pointer_axis_discrete(Axis::Horizontal, 2);
    session.keyboard_keycode(30, State::Pressed);
    session.keyboard_keycode(30, State::Released);
    session.keyboard_keysym(0x0100_20ac, State::Pressed);
    session.keyboard_keysym(0x0100_20ac, State::Released);
    session.touch_down(Target::Output, "DP-1".into(), 0, 10.0, 20.0);
    session.touch_motion(Target::Output, "DP-1".into(), 0, 11.5, 21.5);
    session.touch_down(Target::AllOutputs, String::new(), 15, 0.0, 0.0);
    session.connect_eis();
    session.connect_eis();
    session.touch_up(0);
    portal.roundtrip(&mut server);
    assert_eq!(
        std::mem::take(&mut server.state.requests),
        [
            "session.pointer_motion 1.5 -2.25",
            r#"session.pointer_motion_absolute Value(Output) "DP-1" 100.5 0"#,
            r#"session.pointer_motion_absolute Value(Toplevel) "f3a9c0de5b7a4e1f8d2c6b9a0e4f7d13" 0 7.75"#,
            r#"session.pointer_motion_absolute Value(AllOutputs) "" 4000 2000"#,
            "session.pointer_button 0x110 Value(Pressed)",
            "session.pointer_button 0x110 Value(Released)",
            "session.pointer_axis 0 -12.5 0",
            "session.pointer_axis 0 0 1",
            "session.pointer_axis_discrete Value(Vertical) -3",
            "session.pointer_axis_discrete Value(Horizontal) 2",
            "session.keyboard_keycode 30 Value(Pressed)",
            "session.keyboard_keycode 30 Value(Released)",
            "session.keyboard_keysym 0x10020ac Value(Pressed)",
            "session.keyboard_keysym 0x10020ac Value(Released)",
            r#"session.touch_down Value(Output) "DP-1" 0 10 20"#,
            r#"session.touch_motion Value(Output) "DP-1" 0 11.5 21.5"#,
            r#"session.touch_down Value(AllOutputs) "" 15 0 0"#,
            "session.connect_eis",
            "session.connect_eis",
            "session.touch_up 0",
        ]
    );
    assert_eq!(
        std::mem::take(&mut portal.state.events),
        ["all.eis", "all.eis_unavailable", "all.closed"]
    );
    // The descriptor that came is the socket the compositor made.
    let mut socket = UnixStream::from(portal.state.sockets.pop().expect("the socket of eis"));
    let mut said = [0; 3];
    socket.read_exact(&mut said).expect("what the compositor wrote");
    assert_eq!(&said, b"eis");
    assert_eq!(server.state.sockets.len(), 1);

    // The destructors.
    session.destroy();
    none.destroy();
    keyboard.destroy();
    manager.destroy();
    portal.roundtrip(&mut server);
    assert_eq!(
        std::mem::take(&mut server.state.requests),
        ["session.destroy", "session.destroy", "session.destroy", "manager.destroy"]
    );
    assert!(portal.state.events.is_empty());
}

/// Both interfaces are version 1 like the rest of the protocol, and the device bits are those
/// of org.freedesktop.portal.RemoteDesktop.
#[test]
fn versions_and_device_bits_are_fixed() {
    assert_eq!(server_manager::SkarnRemoteDesktopManagerV1::interface().version, 1);
    assert_eq!(server_session::SkarnRemoteSessionV1::interface().version, 1);
    assert_eq!(
        [Device::Keyboard.bits(), Device::Pointer.bits(), Device::Touchscreen.bits()],
        [1, 2, 4]
    );
    assert_eq!(
        [
            server_session::EVT_GRANTED_OPCODE,
            server_session::EVT_DENIED_OPCODE,
            server_session::EVT_CLOSED_OPCODE,
            server_session::EVT_EIS_OPCODE,
            server_session::EVT_EIS_UNAVAILABLE_OPCODE,
        ],
        [0, 1, 2, 3, 4]
    );
}
