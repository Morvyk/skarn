//! The virtual keyboard and pointer on a whole compositor (the seat harness of
//! [`crate::input`]'s tests): which clients see their managers, what their input does to the
//! surface under the pointer or with the keyboard focus, the gate, the release of what a
//! destroyed device held, the protocol errors and the flood guard.
//!
//! The clients here play both parts: an application with a window that writes down what it is
//! sent, and a tool (wtype, wlrctl) that makes virtual devices. Like the seat tests they need a
//! DRM render node for the backend to name; without one they print why and pass.

use std::{
    io::Write,
    os::{fd::AsFd, unix::net::UnixStream},
    sync::Arc,
};

use smithay::{
    backend::input::ButtonState,
    input::keyboard::xkb,
    reexports::wayland_server::{backend::ClientData, Client},
    wayland::security_context::SecurityContext,
};
use wayland_client::{
    delegate_noop, event_created_child,
    protocol::{
        wl_buffer::WlBuffer,
        wl_callback::WlCallback,
        wl_compositor::WlCompositor,
        wl_data_device::{self, WlDataDevice},
        wl_data_device_manager::WlDataDeviceManager,
        wl_data_offer::WlDataOffer,
        wl_keyboard::{self, WlKeyboard},
        wl_output::WlOutput,
        wl_pointer::{self, WlPointer},
        wl_registry::{self, WlRegistry},
        wl_seat::WlSeat,
        wl_shm::{self, WlShm},
        wl_shm_pool::WlShmPool,
        wl_surface::WlSurface,
    },
    Connection, EventQueue, Proxy, QueueHandle, WEnum,
};
use wayland_protocols::xdg::shell::client::{
    xdg_surface::{self, XdgSurface},
    xdg_toplevel::XdgToplevel,
    xdg_wm_base::{self, XdgWmBase},
};
use wayland_protocols_misc::zwp_virtual_keyboard_v1::client::{
    zwp_virtual_keyboard_manager_v1::ZwpVirtualKeyboardManagerV1, zwp_virtual_keyboard_v1::ZwpVirtualKeyboardV1,
};
use wayland_protocols_wlr::virtual_pointer::v1::client::{
    zwlr_virtual_pointer_manager_v1::ZwlrVirtualPointerManagerV1,
    zwlr_virtual_pointer_v1::{self, ZwlrVirtualPointerV1},
};

use crate::{
    client::{ClientRole, ClientState},
    input::{seat_tests::Harness, InputSource},
    selection::CompositorSelection,
    ui::{color_picker::ColorPicker, Modal, ModalOwner},
};

const VK_MANAGER: &str = "zwp_virtual_keyboard_manager_v1";
const VP_MANAGER: &str = "zwlr_virtual_pointer_manager_v1";

/// Evdev codes of the keys and buttons the tests press.
const KEY_A: u32 = 30;
const KEY_B: u32 = 48;
const KEY_E: u32 = 18;
const KEY_SHIFT: u32 = 42;
const KEY_SUPER: u32 = 125;
const BTN_LEFT: u32 = 0x110;
const BTN_RIGHT: u32 = 0x111;

/*
 * The client
 */

/// What the client received, written out.
#[derive(Default)]
struct Seen {
    globals: Vec<(u32, String, u32)>,
    removed: Vec<u32>,
    syncs: usize,
    events: Vec<String>,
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
        match event {
            wl_registry::Event::Global {
                name,
                interface,
                version,
            } => seen.globals.push((name, interface, version)),
            // A name is reused once its global is gone.
            wl_registry::Event::GlobalRemove { name } => {
                seen.globals.retain(|(listed, _, _)| *listed != name);
                seen.removed.push(name);
            }
            _ => {}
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
        let axis = |axis: WEnum<wl_pointer::Axis>| match axis {
            WEnum::Value(wl_pointer::Axis::VerticalScroll) => "vertical",
            WEnum::Value(wl_pointer::Axis::HorizontalScroll) => "horizontal",
            _ => "unknown",
        };
        let event = match event {
            wl_pointer::Event::Enter {
                surface_x, surface_y, ..
            } => format!("pointer.enter {surface_x} {surface_y}"),
            wl_pointer::Event::Leave { .. } => "pointer.leave".into(),
            wl_pointer::Event::Motion {
                surface_x, surface_y, ..
            } => format!("pointer.motion {surface_x} {surface_y}"),
            wl_pointer::Event::Button { button, state, .. } => {
                let state = match state {
                    WEnum::Value(wl_pointer::ButtonState::Pressed) => "pressed",
                    _ => "released",
                };
                format!("pointer.button {button} {state}")
            }
            wl_pointer::Event::Axis { axis: which, value, .. } => format!("pointer.axis {} {value}", axis(which)),
            wl_pointer::Event::AxisSource { axis_source } => format!("pointer.axis_source {axis_source:?}"),
            wl_pointer::Event::AxisStop { axis: which, .. } => format!("pointer.axis_stop {}", axis(which)),
            wl_pointer::Event::AxisDiscrete { axis: which, discrete } => {
                format!("pointer.axis_discrete {} {discrete}", axis(which))
            }
            wl_pointer::Event::AxisValue120 { axis: which, value120 } => {
                format!("pointer.axis_value120 {} {value120}", axis(which))
            }
            wl_pointer::Event::Frame => "pointer.frame".into(),
            _ => return,
        };
        seen.events.push(event);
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
        let event = match event {
            wl_keyboard::Event::Enter { keys, .. } => format!("keyboard.enter {}", keys.len() / 4),
            wl_keyboard::Event::Leave { .. } => "keyboard.leave".into(),
            wl_keyboard::Event::Key { key, state, .. } => {
                let state = match state {
                    WEnum::Value(wl_keyboard::KeyState::Pressed) => "pressed",
                    _ => "released",
                };
                format!("keyboard.key {key} {state}")
            }
            wl_keyboard::Event::Modifiers { mods_depressed, .. } => format!("keyboard.modifiers {mods_depressed}"),
            _ => return,
        };
        seen.events.push(event);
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
        if let wl_data_device::Event::Selection { id } = event {
            let offer = if id.is_some() { "offer" } else { "none" };
            seen.events.push(format!("data_device.selection {offer}"));
        }
    }

    event_created_child!(Seen, WlDataDevice, [
        wl_data_device::EVT_DATA_OFFER_OPCODE => (WlDataOffer, ()),
    ]);
}

impl wayland_client::Dispatch<XdgWmBase, ()> for Seen {
    fn event(
        _seen: &mut Self,
        wm_base: &XdgWmBase,
        event: xdg_wm_base::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        if let xdg_wm_base::Event::Ping { serial } = event {
            wm_base.pong(serial);
        }
    }
}

impl wayland_client::Dispatch<XdgSurface, ()> for Seen {
    fn event(
        _seen: &mut Self,
        xdg_surface: &XdgSurface,
        event: xdg_surface::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        if let xdg_surface::Event::Configure { serial } = event {
            xdg_surface.ack_configure(serial);
        }
    }
}

delegate_noop!(Seen: WlCompositor);
delegate_noop!(Seen: ignore WlSurface);
delegate_noop!(Seen: ignore WlSeat);
delegate_noop!(Seen: ignore WlOutput);
delegate_noop!(Seen: ignore WlShm);
delegate_noop!(Seen: WlShmPool);
delegate_noop!(Seen: ignore WlBuffer);
delegate_noop!(Seen: ignore XdgToplevel);
delegate_noop!(Seen: WlDataDeviceManager);
delegate_noop!(Seen: ignore WlDataOffer);
delegate_noop!(Seen: ZwpVirtualKeyboardManagerV1);
delegate_noop!(Seen: ZwpVirtualKeyboardV1);
delegate_noop!(Seen: ZwlrVirtualPointerManagerV1);
delegate_noop!(Seen: ZwlrVirtualPointerV1);

/// Client data of a client without Skarn's, as XWayland has: the least privileged.
struct Roleless;
impl ClientData for Roleless {}

/// A client: an application, a tool, or both.
struct Peer {
    conn: Connection,
    queue: EventQueue<Seen>,
    qh: QueueHandle<Seen>,
    registry: WlRegistry,
    seen: Seen,
    /// Its server side.
    client: Client,
    /// The connection's socket, for [`Peer::disconnect`].
    socket: UnixStream,
}

impl Peer {
    /// A client inserted with `data` (Skarn's [`ClientState`] with a role, or none), which has
    /// listed the globals.
    fn connect(harness: &mut Harness, data: Arc<dyn ClientData>) -> Peer {
        let (server, client) = UnixStream::pair().expect("a socket pair");
        let server = harness
            .state
            .display_handle
            .insert_client(server, data)
            .expect("the client is inserted");
        let socket = client.try_clone().expect("a second handle on the socket");
        let conn = Connection::from_socket(client).expect("client connection");
        let queue = conn.new_event_queue();
        let qh = queue.handle();
        let registry = conn.display().get_registry(&qh, ());
        let mut peer = Peer {
            conn,
            queue,
            qh,
            registry,
            seen: Seen::default(),
            client: server,
            socket,
        };
        peer.sync(harness);
        peer
    }

    /// Ends the connection, as a client that exits does. Shut down, not only dropped: a child
    /// another test forks holds a copy of the socket until it executes its program, and until
    /// then a dropped end is still open to the display, which sees no disconnect.
    fn disconnect(self) {
        self.socket.shutdown(std::net::Shutdown::Both).unwrap();
    }

    fn with_role(harness: &mut Harness, role: ClientRole) -> Peer {
        Peer::connect(harness, Arc::new(ClientState::with_role(role)))
    }

    /// Sends what is queued and returns once everything the compositor answered has been
    /// dispatched; `Err` once the compositor has disconnected the client.
    fn try_sync(&mut self, harness: &mut Harness) -> Result<(), String> {
        let syncs = self.seen.syncs;
        let _callback = self.conn.display().sync(&self.qh, ());
        for _ in 0..16 {
            self.conn.flush().map_err(|err| err.to_string())?;
            harness.dispatch();
            self.queue
                .blocking_dispatch(&mut self.seen)
                .map_err(|err| err.to_string())?;
            if self.seen.syncs > syncs {
                return Ok(());
            }
        }
        panic!("the compositor never answered wl_display.sync");
    }

    fn sync(&mut self, harness: &mut Harness) {
        self.try_sync(harness).expect("the client is connected");
    }

    /// The version of `interface` the client is offered (listed and not told it is gone).
    fn offered(&self, interface: &str) -> Option<u32> {
        self.seen
            .globals
            .iter()
            .find(|(_, other, _)| other == interface)
            .map(|(_, _, version)| *version)
    }

    fn bind<I: Proxy + 'static>(&self, interface: &str, version: u32) -> I
    where
        Seen: wayland_client::Dispatch<I, ()>,
    {
        let name = self
            .seen
            .globals
            .iter()
            .find(|(_, other, _)| other == interface)
            .unwrap_or_else(|| panic!("{interface} is not listed"))
            .0;
        self.registry.bind(name, version, &self.qh, ())
    }

    /// The events received since the last call.
    fn events(&mut self) -> Vec<String> {
        std::mem::take(&mut self.seen.events)
    }

    /// The events received since the last call whose name starts with `prefix`.
    fn events_of(&mut self, harness: &mut Harness, prefix: &str) -> Vec<String> {
        self.sync(harness);
        self.events()
            .into_iter()
            .filter(|event| event.starts_with(prefix))
            .collect()
    }
}

/// An application with a window, its keyboard and pointer, and a data device.
struct App {
    peer: Peer,
    _surface: WlSurface,
    _xdg: (XdgSurface, XdgToplevel),
    _devices: (WlPointer, WlKeyboard, WlDataDevice),
}

impl App {
    /// A regular client with a 300 × 200 window, mapped; a person clicked it, so it has the
    /// keyboard focus and the pointer is over its centre. Returns the centre too.
    fn new(harness: &mut Harness) -> (App, (f64, f64)) {
        let mut peer = Peer::with_role(harness, ClientRole::Regular);
        let seat: WlSeat = peer.bind("wl_seat", 5);
        let compositor: WlCompositor = peer.bind("wl_compositor", 4);
        let wm_base: XdgWmBase = peer.bind("xdg_wm_base", 1);
        let shm: WlShm = peer.bind("wl_shm", 1);
        let data_manager: WlDataDeviceManager = peer.bind("wl_data_device_manager", 3);
        let qh = peer.qh.clone();
        let devices = (
            seat.get_pointer(&qh, ()),
            seat.get_keyboard(&qh, ()),
            data_manager.get_data_device(&seat, &qh, ()),
        );

        let surface = compositor.create_surface(&qh, ());
        let xdg_surface = wm_base.get_xdg_surface(&surface, &qh, ());
        let toplevel = xdg_surface.get_toplevel(&qh, ());
        surface.commit();
        peer.sync(harness);
        let (width, height) = (300, 200);
        let fd = rustix::fs::memfd_create("skarn-test-shm", rustix::fs::MemfdFlags::CLOEXEC).unwrap();
        let size = width * height * 4;
        rustix::fs::ftruncate(&fd, size as u64).unwrap();
        let pool = shm.create_pool(fd.as_fd(), size, &qh, ());
        let buffer = pool.create_buffer(0, width, height, width * 4, wl_shm::Format::Argb8888, &qh, ());
        pool.destroy();
        surface.attach(Some(&buffer), 0, 0);
        surface.damage_buffer(0, 0, width, height);
        surface.commit();
        peer.sync(harness);
        peer.sync(harness);

        let mapped = harness
            .state
            .space
            .elements()
            .next()
            .cloned()
            .expect("the window is mapped");
        let geometry = harness
            .state
            .space
            .element_geometry(&mapped)
            .expect("it is in the space");
        let centre = (
            f64::from(geometry.loc.x + geometry.size.w / 2),
            f64::from(geometry.loc.y + geometry.size.h / 2),
        );
        harness.state.pointer_motion_to(centre.into(), 1, InputSource::Physical);
        harness
            .state
            .pointer_button(BTN_LEFT, ButtonState::Pressed, 2, InputSource::Physical);
        harness
            .state
            .pointer_button(BTN_LEFT, ButtonState::Released, 3, InputSource::Physical);
        peer.sync(harness);
        assert!(harness.state.focused_window().is_some(), "the window has the keyboard");
        peer.events();
        let app = App {
            peer,
            _surface: surface,
            _xdg: (xdg_surface, toplevel),
            _devices: devices,
        };
        (app, centre)
    }
}

/// A compositor offering virtual devices, with one 1920 × 1080 output; `None` without a render
/// node.
fn compositor() -> Option<Harness> {
    let mut harness = Harness::new()?;
    add_output(&mut harness, "A", (1920, 1080), (0, 0));
    harness.state.synthetic_set_virtual_devices(true);
    Some(harness)
}

/// An output mapped into the space, with its `wl_output` global, as a backend adds one.
fn add_output(harness: &mut Harness, name: &str, size: (i32, i32), location: (i32, i32)) {
    let output = harness.add_output(name, size, location);
    // The global lives as long as the output: the harness does not remove outputs.
    let _global = output.create_global::<crate::state::Skarn>(&harness.state.display_handle);
}

/// A tool: a regular client with a virtual keyboard (with a US keymap) and a virtual pointer.
struct Tool {
    peer: Peer,
    keyboard: ZwpVirtualKeyboardV1,
    pointer: ZwlrVirtualPointerV1,
    vp_manager: ZwlrVirtualPointerManagerV1,
}

impl Tool {
    fn new(harness: &mut Harness) -> Tool {
        let mut peer = Peer::with_role(harness, ClientRole::Regular);
        let seat: WlSeat = peer.bind("wl_seat", 5);
        let vk_manager: ZwpVirtualKeyboardManagerV1 = peer.bind(VK_MANAGER, 1);
        let vp_manager: ZwlrVirtualPointerManagerV1 = peer.bind(VP_MANAGER, 2);
        let qh = peer.qh.clone();
        let keyboard = vk_manager.create_virtual_keyboard(&seat, &qh, ());
        upload_keymap(&keyboard);
        let pointer = vp_manager.create_virtual_pointer(Some(&seat), &qh, ());
        peer.sync(harness);
        Tool {
            peer,
            keyboard,
            pointer,
            vp_manager,
        }
    }

    fn sync(&mut self, harness: &mut Harness) {
        self.peer.sync(harness);
    }

    fn key(&self, key: u32, pressed: bool) {
        self.keyboard.key(0, key, u32::from(pressed));
    }
}

/// A US keymap, as wtype uploads its own: a sealed-enough memfd with the text and its NUL.
fn upload_keymap(keyboard: &ZwpVirtualKeyboardV1) {
    let context = xkb::Context::new(xkb::CONTEXT_NO_FLAGS);
    let keymap = xkb::Keymap::new_from_names(&context, "", "", "us", "", None, xkb::KEYMAP_COMPILE_NO_FLAGS)
        .expect("the us keymap");
    let text = keymap.get_as_string(xkb::KEYMAP_FORMAT_TEXT_V1);
    let fd = rustix::fs::memfd_create("skarn-test-keymap", rustix::fs::MemfdFlags::CLOEXEC).unwrap();
    let mut file = std::fs::File::from(fd);
    file.write_all(text.as_bytes()).unwrap();
    file.write_all(&[0]).unwrap();
    keyboard.keymap(
        wl_keyboard::KeymapFormat::XkbV1.into(),
        file.as_fd(),
        text.len() as u32 + 1,
    );
}

fn key(code: u32, pressed: bool) -> String {
    format!("keyboard.key {code} {}", if pressed { "pressed" } else { "released" })
}

fn button(code: u32, pressed: bool) -> String {
    format!("pointer.button {code} {}", if pressed { "pressed" } else { "released" })
}

/*
 * The globals
 */

#[test]
fn the_managers_are_offered_to_regular_clients_only_and_go_when_turned_off() {
    let Some(mut harness) = compositor() else {
        return;
    };
    let mut regular = Peer::with_role(&mut harness, ClientRole::Regular);
    assert_eq!(regular.offered(VK_MANAGER), Some(1));
    assert_eq!(regular.offered(VP_MANAGER), Some(2), "version 2, with outputs");

    let sandboxed = ClientRole::Sandboxed(SecurityContext {
        sandbox_engine: Some("org.flatpak".into()),
        app_id: Some("org.example.App".into()),
        instance_id: Some("1".into()),
        creator_client_id: regular.client.id(),
    });
    let others = [
        ("sandboxed", Peer::with_role(&mut harness, sandboxed)),
        (
            "dialog",
            Peer::with_role(&mut harness, ClientRole::PortalDialog { dialog: 1 }),
        ),
        ("portal", Peer::with_role(&mut harness, ClientRole::Portal)),
        ("role-less (XWayland)", Peer::connect(&mut harness, Arc::new(Roleless))),
    ];
    for (who, peer) in &others {
        assert!(peer.offered("wl_seat").is_some(), "{who} lists the globals");
        assert_eq!(peer.offered(VK_MANAGER), None, "{who}");
        assert_eq!(peer.offered(VP_MANAGER), None, "{who}");
    }

    // `virtual_devices = false`: the regular client is told they are gone, a new one never
    // sees them.
    harness.state.synthetic_set_virtual_devices(false);
    assert!(!harness.state.synthetic.virtual_devices());
    regular.sync(&mut harness);
    assert_eq!(regular.seen.removed.len(), 2, "global_remove for both managers");
    assert_eq!(regular.offered(VK_MANAGER), None);
    assert_eq!(regular.offered(VP_MANAGER), None);
    let late = Peer::with_role(&mut harness, ClientRole::Regular);
    assert_eq!(late.offered(VK_MANAGER), None);
    assert_eq!(late.offered(VP_MANAGER), None);

    // And back on.
    harness.state.synthetic_set_virtual_devices(true);
    regular.sync(&mut harness);
    assert_eq!(regular.offered(VK_MANAGER), Some(1));
    assert_eq!(regular.offered(VP_MANAGER), Some(2));
}

/*
 * The virtual pointer
 */

#[test]
fn pointer_motion_buttons_and_scrolling_reach_the_surface() {
    let Some(mut harness) = compositor() else {
        return;
    };
    let (mut app, centre) = App::new(&mut harness);
    let mut tool = Tool::new(&mut harness);

    // Relative motion, unaccelerated.
    tool.pointer.motion(0, 5.0, -3.0);
    tool.pointer.frame();
    tool.sync(&mut harness);
    let moved = (centre.0 + 5.0, centre.1 - 3.0);
    assert_eq!(harness.pointer(), moved.into());
    let motion = app.peer.events_of(&mut harness, "pointer.motion");
    assert_eq!(motion.len(), 1, "{motion:?}");

    // Absolute motion onto the only output: the centre of the window again.
    tool.pointer
        .motion_absolute(0, centre.0 as u32, centre.1 as u32, 1920, 1080);
    tool.sync(&mut harness);
    assert_eq!(harness.pointer(), centre.into());
    // An empty extent is ignored.
    tool.pointer.motion_absolute(0, 5, 5, 0, 1080);
    tool.sync(&mut harness);
    assert_eq!(harness.pointer(), centre.into());
    app.peer.events_of(&mut harness, "");

    // A click.
    tool.pointer.button(0, BTN_RIGHT, wl_pointer::ButtonState::Pressed);
    tool.pointer.button(0, BTN_RIGHT, wl_pointer::ButtonState::Released);
    tool.pointer.frame();
    tool.sync(&mut harness);
    assert_eq!(
        app.peer.events_of(&mut harness, "pointer.button"),
        [button(BTN_RIGHT, true), button(BTN_RIGHT, false)]
    );

    // A wheel notch down, gathered until `frame`.
    tool.pointer.axis_source(wl_pointer::AxisSource::Wheel);
    tool.pointer.axis_discrete(0, wl_pointer::Axis::VerticalScroll, 15.0, 1);
    tool.sync(&mut harness);
    assert!(
        app.peer.events_of(&mut harness, "pointer.axis").is_empty(),
        "nothing before the frame"
    );
    tool.pointer.frame();
    tool.sync(&mut harness);
    let scroll = app.peer.events_of(&mut harness, "pointer.axis");
    assert!(
        scroll.contains(&"pointer.axis_source Value(Wheel)".to_string()),
        "{scroll:?}"
    );
    assert!(scroll.contains(&"pointer.axis vertical 15".to_string()), "{scroll:?}");
    assert!(
        scroll.contains(&"pointer.axis_discrete vertical 1".to_string()),
        "{scroll:?}"
    );

    // Finger scrolling sideways, then its stop.
    tool.pointer.axis_source(wl_pointer::AxisSource::Finger);
    tool.pointer.axis(0, wl_pointer::Axis::HorizontalScroll, -4.5);
    tool.pointer.frame();
    tool.pointer.axis_source(wl_pointer::AxisSource::Finger);
    tool.pointer.axis_stop(0, wl_pointer::Axis::HorizontalScroll);
    tool.pointer.frame();
    tool.sync(&mut harness);
    let scroll = app.peer.events_of(&mut harness, "pointer.axis");
    assert!(
        scroll.contains(&"pointer.axis horizontal -4.5".to_string()),
        "{scroll:?}"
    );
    assert!(
        scroll.contains(&"pointer.axis_stop horizontal".to_string()),
        "{scroll:?}"
    );
}

#[test]
fn absolute_motion_maps_onto_the_pointers_output_or_all_of_them() {
    let Some(mut harness) = compositor() else {
        return;
    };
    add_output(&mut harness, "B", (1280, 720), (1920, 0));
    let mut tool = Tool::new(&mut harness);

    // Without an output: the bounding box of both, 3200 × 1080.
    tool.pointer.motion_absolute(0, 1600, 540, 3200, 1080);
    tool.sync(&mut harness);
    assert_eq!(harness.pointer(), (1600.0, 540.0).into());
    tool.pointer.motion_absolute(0, 1, 1, 2, 2);
    tool.sync(&mut harness);
    assert_eq!(harness.pointer(), (1600.0, 540.0).into(), "halfway across both");

    // With output B: its middle.
    let names: Vec<(u32, String)> = tool
        .peer
        .seen
        .globals
        .iter()
        .filter(|(_, interface, _)| interface == "wl_output")
        .map(|(name, interface, _)| (*name, interface.clone()))
        .collect();
    assert_eq!(names.len(), 2, "both outputs are listed");
    let qh = tool.peer.qh.clone();
    // Outputs are announced in the order they were added.
    let output_b: WlOutput = tool.peer.registry.bind(names[1].0, 4, &qh, ());
    let on_b = tool
        .vp_manager
        .create_virtual_pointer_with_output(None, Some(&output_b), &qh, ());
    on_b.motion_absolute(0, 1, 1, 2, 2);
    tool.sync(&mut harness);
    assert_eq!(harness.pointer(), (2560.0, 360.0).into());
    on_b.motion_absolute(0, 0, 0, 1280, 720);
    tool.sync(&mut harness);
    assert_eq!(harness.pointer(), (1920.0, 0.0).into(), "B's top-left corner");

    // A null output is every output.
    let anywhere = tool.vp_manager.create_virtual_pointer_with_output(None, None, &qh, ());
    anywhere.motion_absolute(0, 0, 1079, 3200, 1080);
    tool.sync(&mut harness);
    assert_eq!(harness.pointer(), (0.0, 1079.0).into());
}

#[test]
fn a_bad_axis_or_axis_source_is_a_protocol_error() {
    let Some(mut harness) = compositor() else {
        return;
    };
    for bad_source in [false, true] {
        let mut tool = Tool::new(&mut harness);
        let request = if bad_source {
            zwlr_virtual_pointer_v1::Request::AxisSource {
                axis_source: WEnum::Unknown(4),
            }
        } else {
            zwlr_virtual_pointer_v1::Request::Axis {
                time: 0,
                axis: WEnum::Unknown(2),
                value: 1.0,
            }
        };
        let _ = tool.pointer.send_request(request);
        assert!(tool.peer.try_sync(&mut harness).is_err(), "the client was disconnected");
        let error = tool.peer.conn.protocol_error().expect("a protocol error");
        let (code, name) = if bad_source {
            (
                zwlr_virtual_pointer_v1::Error::InvalidAxisSource as u32,
                "invalid_axis_source",
            )
        } else {
            (zwlr_virtual_pointer_v1::Error::InvalidAxis as u32, "invalid_axis")
        };
        assert_eq!(error.code, code, "{name}: {error:?}");
        assert_eq!(error.object_interface, "zwlr_virtual_pointer_v1");
        harness.dispatch();
        assert!(harness.state.synthetic.sources.is_empty(), "its devices are gone");
    }
}

#[test]
fn a_destroyed_pointer_releases_its_buttons() {
    let Some(mut harness) = compositor() else {
        return;
    };
    let (mut app, centre) = App::new(&mut harness);
    let mut tool = Tool::new(&mut harness);
    tool.pointer
        .motion_absolute(0, centre.0 as u32, centre.1 as u32, 1920, 1080);
    tool.pointer.button(0, BTN_LEFT, wl_pointer::ButtonState::Pressed);
    tool.pointer.frame();
    tool.sync(&mut harness);
    assert_eq!(
        app.peer.events_of(&mut harness, "pointer.button"),
        [button(BTN_LEFT, true)]
    );

    tool.pointer.destroy();
    tool.sync(&mut harness);
    assert_eq!(
        app.peer.events_of(&mut harness, "pointer.button"),
        [button(BTN_LEFT, false)],
        "no drag is left running"
    );

    // A tool that dies with a button down: the same.
    let mut tool = Tool::new(&mut harness);
    tool.pointer.button(0, BTN_RIGHT, wl_pointer::ButtonState::Pressed);
    tool.sync(&mut harness);
    assert_eq!(
        app.peer.events_of(&mut harness, "pointer.button"),
        [button(BTN_RIGHT, true)]
    );
    tool.peer.disconnect();
    harness.dispatch();
    assert_eq!(
        app.peer.events_of(&mut harness, "pointer.button"),
        [button(BTN_RIGHT, false)]
    );
}

#[test]
fn pointer_input_is_dropped_while_the_gate_is_closed() {
    let Some(mut harness) = compositor() else {
        return;
    };
    let (mut app, centre) = App::new(&mut harness);
    let mut tool = Tool::new(&mut harness);
    tool.pointer.button(0, BTN_LEFT, wl_pointer::ButtonState::Pressed);
    tool.sync(&mut harness);
    assert_eq!(
        app.peer.events_of(&mut harness, "pointer.button"),
        [button(BTN_LEFT, true)]
    );

    harness.state.on_lock_changed(true);
    assert_eq!(
        app.peer.events_of(&mut harness, "pointer.button"),
        [button(BTN_LEFT, false)],
        "the closing gate released it"
    );
    tool.pointer.motion(0, 50.0, 50.0);
    tool.pointer.button(0, BTN_RIGHT, wl_pointer::ButtonState::Pressed);
    tool.pointer.axis(0, wl_pointer::Axis::VerticalScroll, 10.0);
    tool.pointer.frame();
    tool.sync(&mut harness);
    assert_eq!(harness.pointer(), centre.into(), "the pointer did not move");
    let events = app.peer.events_of(&mut harness, "pointer.");
    assert!(
        !events
            .iter()
            .any(|event| event.starts_with("pointer.button") || event.starts_with("pointer.axis")),
        "{events:?}"
    );

    harness.state.on_lock_changed(false);
    tool.pointer.button(0, BTN_RIGHT, wl_pointer::ButtonState::Pressed);
    tool.sync(&mut harness);
    assert_eq!(
        app.peer.events_of(&mut harness, "pointer.button"),
        [button(BTN_RIGHT, true)]
    );
}

/*
 * The virtual keyboard
 */

#[test]
fn keys_reach_the_focused_surface_and_are_dropped_while_the_gate_is_closed() {
    let Some(mut harness) = compositor() else {
        return;
    };
    let (mut app, _) = App::new(&mut harness);
    let mut tool = Tool::new(&mut harness);
    tool.key(KEY_A, true);
    tool.key(KEY_A, false);
    // A release of a key it does not hold is dropped.
    tool.key(KEY_B, false);
    tool.sync(&mut harness);
    assert_eq!(
        app.peer.events_of(&mut harness, "keyboard.key"),
        [key(KEY_A, true), key(KEY_A, false)]
    );

    // They never pass the key filter: Super+Shift+E (exit) goes to the client.
    for code in [KEY_SUPER, KEY_SHIFT, KEY_E] {
        tool.key(code, true);
    }
    for code in [KEY_E, KEY_SHIFT, KEY_SUPER] {
        tool.key(code, false);
    }
    tool.sync(&mut harness);
    assert!(harness.state.running, "no bind fired");
    assert_eq!(app.peer.events_of(&mut harness, "keyboard.key").len(), 6);

    // Locked: presses and modifiers are dropped, whatever holds the focus.
    harness.state.on_lock_changed(true);
    tool.key(KEY_A, true);
    tool.keyboard.modifiers(1, 0, 0, 0);
    tool.sync(&mut harness);
    let events = app.peer.events_of(&mut harness, "keyboard.");
    assert!(
        !events
            .iter()
            .any(|event| event.starts_with("keyboard.key") || event == "keyboard.modifiers 1"),
        "{events:?}"
    );
    // The press was dropped, so its release is too.
    tool.key(KEY_A, false);
    tool.sync(&mut harness);
    assert!(app.peer.events_of(&mut harness, "keyboard.key").is_empty());
    harness.state.on_lock_changed(false);

    // One of Skarn's dialogs: the same.
    let owner = ModalOwner::ColorPicker(smithay::reexports::wayland_server::backend::ObjectId::null());
    harness
        .state
        .ui_open(Modal::new(ColorPicker::new(None)), owner.clone(), None);
    assert!(harness.state.ui.is_modal());
    tool.key(KEY_A, true);
    tool.sync(&mut harness);
    assert!(app.peer.events_of(&mut harness, "keyboard.key").is_empty());
    assert!(harness.state.ui.is_modal(), "nothing answered the picker");
    harness.state.ui.remove_owner(owner);
    harness.state.ui_apply();
    app.peer.events_of(&mut harness, "");

    tool.key(KEY_B, true);
    tool.key(KEY_B, false);
    tool.sync(&mut harness);
    assert_eq!(
        app.peer.events_of(&mut harness, "keyboard.key"),
        [key(KEY_B, true), key(KEY_B, false)]
    );
}

#[test]
fn a_gate_closing_on_held_keys_bounces_the_focus() {
    let Some(mut harness) = compositor() else {
        return;
    };
    let (mut app, _) = App::new(&mut harness);
    let mut tool = Tool::new(&mut harness);
    tool.key(KEY_A, true);
    tool.sync(&mut harness);
    assert_eq!(app.peer.events_of(&mut harness, "keyboard.key"), [key(KEY_A, true)]);

    harness.state.on_lock_changed(true);
    assert_eq!(
        app.peer.events_of(&mut harness, "keyboard.")[..2],
        ["keyboard.leave", "keyboard.enter 0"],
        "the client treats the key as released"
    );
    // Its release, later, is of a key it no longer holds.
    tool.key(KEY_A, false);
    tool.sync(&mut harness);
    assert!(app.peer.events_of(&mut harness, "keyboard.key").is_empty());
}

#[test]
fn a_keyboard_destroyed_with_a_key_held_bounces_the_focus() {
    let Some(mut harness) = compositor() else {
        return;
    };
    let (mut app, _) = App::new(&mut harness);
    // Skarn owns the clipboard, which the focused client is offered; the bounce must not take it
    // away (02 K15).
    harness
        .state
        .set_compositor_clipboard(CompositorSelection::Text("kept".into()));
    assert_eq!(
        app.peer.events_of(&mut harness, "data_device."),
        ["data_device.selection offer"]
    );
    let mut tool = Tool::new(&mut harness);
    tool.key(KEY_A, true);
    tool.sync(&mut harness);
    let events = app.peer.events_of(&mut harness, "");
    assert!(events.contains(&key(KEY_A, true)), "{events:?}");

    // A key and its release, without a key held: no bounce.
    tool.key(KEY_B, true);
    tool.key(KEY_B, false);
    tool.sync(&mut harness);
    harness.state.synthetic_refresh();
    assert!(!app
        .peer
        .events_of(&mut harness, "keyboard.")
        .contains(&"keyboard.leave".to_string()));

    tool.keyboard.destroy();
    tool.sync(&mut harness);
    // The loop turn's refresh.
    harness.state.synthetic_refresh();
    let events = app.peer.events_of(&mut harness, "");
    let focus: Vec<&String> = events
        .iter()
        .filter(|event| event.starts_with("keyboard.leave") || event.starts_with("keyboard.enter"))
        .collect();
    assert_eq!(focus, ["keyboard.leave", "keyboard.enter 0"], "{events:?}");
    // Smithay 0.7 does not report a cleared keyboard focus to the seat handler, so the
    // selection focus never left the client: it keeps its clipboard, unannounced.
    assert!(
        !events.contains(&"data_device.selection none".to_string()),
        "the client kept its clipboard: {events:?}"
    );
    assert!(
        harness.state.focused_window().is_some(),
        "the window keeps the keyboard"
    );
    assert!(harness.state.synthetic.sources.values().all(|source| !source.vk_held()));
}

#[test]
fn a_flood_of_keys_disconnects_the_client() {
    let Some(mut harness) = compositor() else {
        return;
    };
    let mut tool = Tool::new(&mut harness);
    let mut sent = 0u32;
    let killed = loop {
        for _ in 0..100 {
            tool.key(KEY_A, sent % 2 == 0);
            sent += 1;
        }
        if tool.peer.conn.flush().is_err() {
            break true;
        }
        harness.dispatch();
        if harness.state.synthetic.sources.is_empty() {
            break true;
        }
        if sent >= 100_000 {
            break false;
        }
    };
    assert!(killed, "{sent} keys and the client is still there");
    // The unit test of the guard pins the limit on a made-up clock; here the second is real,
    // so a slow machine may need a few more.
    assert!(sent > 20_000, "disconnected after {sent} keys");
    assert!(tool.peer.try_sync(&mut harness).is_err(), "the tool is disconnected");
    assert!(harness.state.synthetic.sources.is_empty(), "its devices are gone");
}
