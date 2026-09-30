//! Layer surfaces on a whole compositor ([`crate::input::seat_tests`]'s harness), driven the
//! way Qt's Wayland platform drives them for Quickshell: an overlay closed by destroying its
//! layer surface and then committing the bare `wl_surface` with a null buffer, an overlay that
//! takes the keyboard on an output that is not the focused one, and a bar's menu whose
//! `xdg_popup.grab` comes before `zwlr_layer_surface_v1.get_popup` names its parent.
//!
//! On a machine without a DRM render node for the backend to name, the tests print why and pass.

use std::os::{fd::AsFd, unix::net::UnixStream};

use smithay::{
    backend::input::ButtonState,
    reexports::wayland_server::Resource,
    utils::{Logical, Point},
};
use wayland_client::{
    delegate_noop,
    protocol::{
        wl_buffer::WlBuffer,
        wl_callback::WlCallback,
        wl_compositor::WlCompositor,
        wl_keyboard::WlKeyboard,
        wl_output::{self, WlOutput},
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
    xdg_popup::{self, XdgPopup},
    xdg_positioner::{self, XdgPositioner},
    xdg_surface::{self, XdgSurface},
    xdg_wm_base::{self, XdgWmBase},
};
use wayland_protocols_wlr::layer_shell::v1::client::{
    zwlr_layer_shell_v1::{self, ZwlrLayerShellV1},
    zwlr_layer_surface_v1::{self, ZwlrLayerSurfaceV1},
};

use crate::{
    client::ClientRole,
    input::{
        seat_tests::{Harness, Watchdog},
        InputSource,
    },
    state::KeyboardFocusTarget,
};

const BTN_LEFT: u32 = 0x110;

/*
 * The client
 */

/// What the shell client received.
#[derive(Default)]
struct Seen {
    globals: Vec<(u32, String, u32)>,
    syncs: usize,
    /// Output names, by the `wl_output` they came on.
    output_names: Vec<(WlOutput, String)>,
    /// The size of the last configure of each layer surface, by protocol id.
    layer_sizes: Vec<(u32, (u32, u32))>,
    /// The serial of the last button press.
    press: Option<u32>,
    /// Popups told they are dismissed, by protocol id.
    popups_done: Vec<u32>,
    shm: Option<WlShm>,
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

impl wayland_client::Dispatch<WlOutput, ()> for Seen {
    fn event(
        seen: &mut Self,
        output: &WlOutput,
        event: wl_output::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        if let wl_output::Event::Name { name } = event {
            seen.output_names.push((output.clone(), name));
        }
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
        if let wl_pointer::Event::Button {
            serial,
            state: WEnum::Value(wl_pointer::ButtonState::Pressed),
            ..
        } = event
        {
            seen.press = Some(serial);
        }
    }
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

impl wayland_client::Dispatch<XdgPopup, ()> for Seen {
    fn event(
        seen: &mut Self,
        popup: &XdgPopup,
        event: xdg_popup::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        if let xdg_popup::Event::PopupDone = event {
            seen.popups_done.push(popup.id().protocol_id());
        }
    }
}

impl wayland_client::Dispatch<ZwlrLayerSurfaceV1, ()> for Seen {
    fn event(
        seen: &mut Self,
        layer: &ZwlrLayerSurfaceV1,
        event: zwlr_layer_surface_v1::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        if let zwlr_layer_surface_v1::Event::Configure { serial, width, height } = event {
            layer.ack_configure(serial);
            let id = layer.id().protocol_id();
            seen.layer_sizes.retain(|(other, _)| *other != id);
            seen.layer_sizes.push((id, (width, height)));
        }
    }
}

delegate_noop!(Seen: WlCompositor);
delegate_noop!(Seen: ignore WlSurface);
delegate_noop!(Seen: ignore WlSeat);
delegate_noop!(Seen: ignore WlKeyboard);
delegate_noop!(Seen: ignore WlShm);
delegate_noop!(Seen: WlShmPool);
delegate_noop!(Seen: ignore WlBuffer);
delegate_noop!(Seen: XdgPositioner);
delegate_noop!(Seen: ZwlrLayerShellV1);

/// A layer surface of the client.
pub(crate) struct Layer {
    pub(crate) surface: WlSurface,
    pub(crate) layer: ZwlrLayerSurfaceV1,
}

/// A shell client, as Quickshell is one: layer surfaces and their popups.
pub(crate) struct Shell {
    conn: Connection,
    queue: EventQueue<Seen>,
    qh: QueueHandle<Seen>,
    registry: WlRegistry,
    seen: Seen,
    compositor: Option<WlCompositor>,
    layer_shell: Option<ZwlrLayerShellV1>,
    wm_base: Option<XdgWmBase>,
    seat: Option<WlSeat>,
    /// What must live as long as the client.
    keep: Vec<Box<dyn std::any::Any>>,
    /// The connection's socket, for [`Shell::disconnect`].
    socket: UnixStream,
}

impl Shell {
    pub(crate) fn connect(harness: &mut Harness) -> Shell {
        let (server, client) = UnixStream::pair().expect("a socket pair");
        harness.state.accept_client(server, ClientRole::Regular);
        let socket = client.try_clone().expect("a second handle on the socket");
        let conn = Connection::from_socket(client).expect("client connection");
        let queue = conn.new_event_queue();
        let qh = queue.handle();
        let registry = conn.display().get_registry(&qh, ());
        let mut shell = Shell {
            conn,
            queue,
            qh,
            registry,
            seen: Seen::default(),
            compositor: None,
            layer_shell: None,
            wm_base: None,
            seat: None,
            keep: Vec::new(),
            socket,
        };
        assert!(shell.sync(harness));
        shell.seen.shm = Some(shell.bind("wl_shm", 1));
        shell.compositor = Some(shell.bind("wl_compositor", 4));
        shell.layer_shell = Some(shell.bind("zwlr_layer_shell_v1", 4));
        shell.wm_base = Some(shell.bind("xdg_wm_base", 3));
        let seat: WlSeat = shell.bind("wl_seat", 5);
        shell.keep.push(Box::new(seat.get_pointer(&shell.qh, ())));
        shell.keep.push(Box::new(seat.get_keyboard(&shell.qh, ())));
        shell.seat = Some(seat);
        let outputs: Vec<u32> = shell
            .seen
            .globals
            .iter()
            .filter(|(_, interface, _)| interface == "wl_output")
            .map(|(name, _, _)| *name)
            .collect();
        for name in outputs {
            let output: WlOutput = shell.registry.bind(name, 4, &shell.qh, ());
            shell.keep.push(Box::new(output));
        }
        assert!(shell.sync(harness));
        shell
    }

    /// Ends the connection, as a client that exits does. Shut down, not only dropped: a child
    /// another test forks holds a copy of the socket until it executes its program, and until
    /// then a dropped end is still open to the display, which sees no disconnect.
    fn disconnect(self) {
        self.socket.shutdown(std::net::Shutdown::Both).unwrap();
    }

    /// Sends what is queued and returns once the compositor answered everything; `false` when
    /// the connection died (a protocol error).
    pub(crate) fn sync(&mut self, harness: &mut Harness) -> bool {
        let syncs = self.seen.syncs;
        let _callback = self.conn.display().sync(&self.qh, ());
        for _ in 0..16 {
            if self.conn.flush().is_err() {
                return false;
            }
            harness.dispatch();
            if self.queue.blocking_dispatch(&mut self.seen).is_err() {
                return false;
            }
            if self.seen.syncs > syncs {
                return true;
            }
        }
        panic!("the compositor never answered wl_display.sync");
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
            .unwrap_or_else(|| panic!("{interface} is not offered"))
            .0;
        self.registry.bind(name, version, &self.qh, ())
    }

    /// The client's `wl_output` of the output called `name`.
    pub(crate) fn output(&self, name: &str) -> WlOutput {
        self.seen
            .output_names
            .iter()
            .find(|(_, other)| other == name)
            .map(|(output, _)| output.clone())
            .unwrap_or_else(|| panic!("no wl_output named {name}"))
    }

    /// Attaches a `width` × `height` buffer to `surface` and commits it.
    fn draw(&self, surface: &WlSurface, width: i32, height: i32) {
        let fd = rustix::fs::memfd_create("skarn-test-shm", rustix::fs::MemfdFlags::CLOEXEC).unwrap();
        rustix::fs::ftruncate(&fd, (width * height * 4) as u64).unwrap();
        let shm = self.seen.shm.as_ref().unwrap();
        let pool = shm.create_pool(fd.as_fd(), width * height * 4, &self.qh, ());
        let buffer = pool.create_buffer(0, width, height, width * 4, wl_shm::Format::Argb8888, &self.qh, ());
        pool.destroy();
        surface.attach(Some(&buffer), 0, 0);
        surface.damage_buffer(0, 0, width, height);
        surface.commit();
    }

    /// A layer surface on `output` (the compositor's choice for `None`), configured and drawn at
    /// the size it was given.
    fn layer(
        &mut self,
        harness: &mut Harness,
        output: Option<&WlOutput>,
        layer: zwlr_layer_shell_v1::Layer,
        anchor: zwlr_layer_surface_v1::Anchor,
        size: (u32, u32),
        keyboard: zwlr_layer_surface_v1::KeyboardInteractivity,
    ) -> Layer {
        self.layer_named(harness, "test", output, layer, anchor, size, keyboard)
    }

    /// [`Shell::layer`] with the namespace `namespace`.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn layer_named(
        &mut self,
        harness: &mut Harness,
        namespace: &str,
        output: Option<&WlOutput>,
        layer: zwlr_layer_shell_v1::Layer,
        anchor: zwlr_layer_surface_v1::Anchor,
        size: (u32, u32),
        keyboard: zwlr_layer_surface_v1::KeyboardInteractivity,
    ) -> Layer {
        let surface = self.compositor.as_ref().unwrap().create_surface(&self.qh, ());
        let shell = self.layer_shell.as_ref().unwrap();
        let layer_surface = shell.get_layer_surface(&surface, output, layer, namespace.into(), &self.qh, ());
        layer_surface.set_anchor(anchor);
        layer_surface.set_size(size.0, size.1);
        layer_surface.set_keyboard_interactivity(keyboard);
        surface.commit();
        assert!(self.sync(harness), "the layer surface is configured");
        let id = layer_surface.id().protocol_id();
        let (width, height) = self
            .seen
            .layer_sizes
            .iter()
            .find(|(other, _)| *other == id)
            .map(|(_, size)| *size)
            .expect("a configure");
        self.draw(&surface, width as i32, height as i32);
        assert!(self.sync(harness), "the layer surface maps");
        Layer {
            surface,
            layer: layer_surface,
        }
    }

    /// A menu of `parent` made in Qt's order: the popup without a parent, its grab for the
    /// press `serial`, then `get_popup` naming the layer surface, then the first commit. Drawn
    /// once configured.
    fn qt_menu(&mut self, harness: &mut Harness, parent: &Layer, serial: u32) -> XdgPopup {
        let surface = self.compositor.as_ref().unwrap().create_surface(&self.qh, ());
        let wm_base = self.wm_base.as_ref().unwrap();
        let xdg_surface = wm_base.get_xdg_surface(&surface, &self.qh, ());
        let positioner = wm_base.create_positioner(&self.qh, ());
        positioner.set_size(200, 150);
        positioner.set_anchor_rect(900, 0, 100, 1);
        positioner.set_anchor(xdg_positioner::Anchor::Top);
        positioner.set_gravity(xdg_positioner::Gravity::Top);
        let popup = xdg_surface.get_popup(None, &positioner, &self.qh, ());
        popup.grab(self.seat.as_ref().unwrap(), serial);
        parent.layer.get_popup(&popup);
        surface.commit();
        assert!(self.sync(harness), "the popup is configured");
        self.draw(&surface, 200, 150);
        assert!(self.sync(harness), "the popup maps");
        self.keep.push(Box::new((surface, xdg_surface, positioner)));
        popup
    }
}

/// Moves the pointer to `at` and clicks the left button there.
fn click(harness: &mut Harness, at: Point<f64, Logical>, time: u32) {
    harness.state.pointer_motion_to(at, time, InputSource::Physical);
    harness
        .state
        .pointer_button(BTN_LEFT, ButtonState::Pressed, time + 1, InputSource::Physical);
    harness
        .state
        .pointer_button(BTN_LEFT, ButtonState::Released, time + 2, InputSource::Physical);
}

/*
 * The tests
 */

/// Qt closes an overlay by destroying its layer surface, then attaching a null buffer to the
/// bare `wl_surface` and committing it. Smithay reset the surface's layer state when the layer
/// surface went (size 0 × 0, no anchors), and its size check, still on the surface, would refuse
/// that commit with a protocol error on the dead layer surface, disconnecting the whole shell.
#[test]
fn a_commit_after_the_layer_surface_is_destroyed_is_no_error() {
    let Some(mut harness) = Harness::new() else {
        return;
    };
    harness.add_output("A", (1920, 1080), (0, 0));
    let mut shell = Shell::connect(&mut harness);
    let anchor = zwlr_layer_surface_v1::Anchor::all();
    let overlay = shell.layer(
        &mut harness,
        None,
        zwlr_layer_shell_v1::Layer::Overlay,
        anchor,
        (0, 0),
        zwlr_layer_surface_v1::KeyboardInteractivity::Exclusive,
    );
    assert!(matches!(
        harness.state.keyboard_focus(),
        Some(KeyboardFocusTarget::Layer(_))
    ));

    overlay.layer.destroy();
    overlay.surface.attach(None, 0, 0);
    overlay.surface.commit();
    assert!(shell.sync(&mut harness), "the shell is still connected");
    assert!(
        harness.state.keyboard_focus().is_none(),
        "the overlay let go of the keyboard"
    );
    // More commits of the bare surface, with and without a buffer.
    shell.draw(&overlay.surface, 64, 64);
    overlay.surface.attach(None, 0, 0);
    overlay.surface.commit();
    assert!(shell.sync(&mut harness), "the shell is still connected");

    // The surface can be a layer surface again, from the defaults.
    let shell_global = shell.layer_shell.clone().unwrap();
    let again = shell_global.get_layer_surface(
        &overlay.surface,
        None,
        zwlr_layer_shell_v1::Layer::Top,
        "again".into(),
        &shell.qh,
        (),
    );
    again.set_anchor(zwlr_layer_surface_v1::Anchor::Top);
    again.set_size(100, 30);
    overlay.surface.commit();
    assert!(shell.sync(&mut harness), "the new layer surface is configured");
    let id = again.id().protocol_id();
    assert!(
        shell
            .seen
            .layer_sizes
            .iter()
            .any(|(other, size)| *other == id && *size == (100, 30)),
        "{:?}",
        shell.seen.layer_sizes
    );
    // Its own checks are back: a zero width without both side anchors is an error again.
    again.set_size(0, 30);
    overlay.surface.commit();
    assert!(!shell.sync(&mut harness), "a live layer surface is checked");
}

/// An overlay that takes the keyboard on the output that is not the focused one (Quickshell's
/// clipboard picker opening at the pointer on the other monitor): the keyboard focus change
/// moves the focused output there, from inside Smithay's report of the change, which holds the
/// keyboard's lock. Asking the keyboard for its focus there froze the compositor.
#[test]
fn a_keyboard_overlay_on_another_output_takes_the_keyboard_and_that_output() {
    let Some(mut harness) = Harness::new() else {
        return;
    };
    harness.add_output("A", (1920, 1080), (0, 0));
    let b = harness.add_output("B", (1920, 1080), (1920, 0));
    // The harness maps outputs without globals; the client names B by its own.
    b.create_global::<crate::state::Skarn>(&harness.state.display_handle);
    assert_eq!(harness.state.workspaces.set.focused_output(), Some("A"));
    let mut shell = Shell::connect(&mut harness);
    let on_b = shell.output("B");

    let _watchdog = Watchdog::new("an overlay taking the keyboard on another output");
    let overlay = shell.layer(
        &mut harness,
        Some(&on_b),
        zwlr_layer_shell_v1::Layer::Overlay,
        zwlr_layer_surface_v1::Anchor::all(),
        (0, 0),
        zwlr_layer_surface_v1::KeyboardInteractivity::Exclusive,
    );
    assert!(
        harness.state.keyboard_focus().is_some_and(|focus| focus
            .surface()
            .is_some_and(|surface| surface.id().protocol_id() == overlay.surface.id().protocol_id())),
        "the overlay has the keyboard"
    );
    assert_eq!(harness.state.workspaces.set.focused_output(), Some("B"));
    // Closed again: the keyboard goes back, nothing hangs.
    overlay.layer.destroy();
    overlay.surface.destroy();
    assert!(shell.sync(&mut harness));
    assert!(harness.state.keyboard_focus().is_none());
}

/// A bar's menu (Quickshell's `PopupWindow` with `grabFocus`) as Qt makes it: `xdg_popup.grab`
/// comes before `zwlr_layer_surface_v1.get_popup` gives the popup its parent. The grab waits for
/// the parent: the menu gets the keyboard, and a click elsewhere dismisses it.
#[test]
fn a_bar_menu_grabs_when_its_grab_comes_before_its_parent() {
    let Some(mut harness) = Harness::new() else {
        return;
    };
    harness.add_output("A", (1920, 1080), (0, 0));
    let mut shell = Shell::connect(&mut harness);
    let bar = shell.layer(
        &mut harness,
        None,
        zwlr_layer_shell_v1::Layer::Top,
        zwlr_layer_surface_v1::Anchor::Bottom
            | zwlr_layer_surface_v1::Anchor::Left
            | zwlr_layer_surface_v1::Anchor::Right,
        (0, 34),
        zwlr_layer_surface_v1::KeyboardInteractivity::None,
    );
    // The click on the clock that opens the menu.
    click(&mut harness, Point::from((960.0, 1063.0)), 1);
    assert!(shell.sync(&mut harness));
    let serial = shell.seen.press.expect("the bar got the press");

    let menu = shell.qt_menu(&mut harness, &bar, serial);
    let keyboard = harness.state.seat.get_keyboard().unwrap();
    assert!(
        matches!(harness.state.keyboard_focus(), Some(KeyboardFocusTarget::Popup(_))),
        "the menu has the keyboard: {:?}",
        harness.state.keyboard_focus()
    );
    assert!(keyboard.is_grabbed(), "the menu's grab holds the keyboard");
    assert!(harness.state.pointer.is_grabbed(), "and the pointer");
    assert!(shell.seen.popups_done.is_empty());

    // A click away from the shell dismisses it.
    click(&mut harness, Point::from((300.0, 300.0)), 10);
    assert!(shell.sync(&mut harness));
    assert_eq!(
        shell.seen.popups_done,
        [menu.id().protocol_id()],
        "the menu was dismissed"
    );
    assert!(!keyboard.is_grabbed());
}

/// A shell that quits (or crashes) takes its bar with it: Smithay reports the layer surface
/// destroyed after the client's `wl_surface` is already gone, so it is found by its handle. The
/// bar leaves the layer map at once, its exclusive zone goes and the output is repainted, instead
/// of the bar staying on screen and the work area staying short until something else changed.
#[test]
fn a_disconnected_shell_s_bar_is_unmapped_at_once() {
    let Some(mut harness) = Harness::new() else {
        return;
    };
    let output = harness.add_output("A", (1920, 1080), (0, 0));
    let mut shell = Shell::connect(&mut harness);
    let bar = shell.layer(
        &mut harness,
        None,
        zwlr_layer_shell_v1::Layer::Top,
        zwlr_layer_surface_v1::Anchor::Bottom
            | zwlr_layer_surface_v1::Anchor::Left
            | zwlr_layer_surface_v1::Anchor::Right,
        (0, 34),
        zwlr_layer_surface_v1::KeyboardInteractivity::None,
    );
    bar.layer.set_exclusive_zone(34);
    bar.surface.commit();
    assert!(shell.sync(&mut harness));
    let zone = || smithay::desktop::layer_map_for_output(&output).non_exclusive_zone();
    assert_eq!(zone().size.h, 1080 - 34);

    drop(bar);
    shell.disconnect();
    for _ in 0..4 {
        harness.dispatch();
    }
    assert_eq!(smithay::desktop::layer_map_for_output(&output).layers().count(), 0);
    assert_eq!(zone().size.h, 1080, "the bar's exclusive zone outlived it");
}
