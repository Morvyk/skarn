//! keyboard-shortcuts-inhibit and single-pixel-buffer on a whole compositor, in one process (the
//! seat harness of `src/input/seat_tests.rs`): an inhibitor is active only while its surface has
//! the keyboard focus, keys then go to the client except `toggle-shortcuts-inhibit`, which takes
//! the keyboard back and gives it back again, and `[input] shortcuts_inhibit = false` ignores
//! inhibitors; a 1×1 single-pixel buffer attaches to a window without error and is drawn. The
//! tests need a render node (to name, and for the single-pixel buffer one Skarn renders on);
//! without one they print why and pass.

use std::{
    os::{fd::AsFd, unix::net::UnixStream},
    time::{Duration, Instant},
};

use smithay::{backend::input::KeyState, reexports::wayland_server::Resource, utils::SERIAL_COUNTER};
use wayland_client::{
    delegate_noop,
    protocol::{
        wl_buffer::WlBuffer,
        wl_callback::WlCallback,
        wl_compositor::WlCompositor,
        wl_keyboard::{self, WlKeyboard},
        wl_registry::{self, WlRegistry},
        wl_seat::WlSeat,
        wl_shm::{self, WlShm},
        wl_shm_pool::WlShmPool,
        wl_surface::WlSurface,
    },
    Connection, EventQueue, Proxy, QueueHandle, WEnum,
};
use wayland_protocols::{
    wp::{
        keyboard_shortcuts_inhibit::zv1::client::{
            zwp_keyboard_shortcuts_inhibit_manager_v1::ZwpKeyboardShortcutsInhibitManagerV1,
            zwp_keyboard_shortcuts_inhibitor_v1::{self, ZwpKeyboardShortcutsInhibitorV1},
        },
        single_pixel_buffer::v1::client::wp_single_pixel_buffer_manager_v1::WpSinglePixelBufferManagerV1,
    },
    xdg::shell::client::{
        xdg_surface::{self, XdgSurface},
        xdg_toplevel::XdgToplevel,
        xdg_wm_base::{self, XdgWmBase},
    },
};

use crate::{
    backend::{
        device::OutputId,
        headless::{headless_for_tests, HeadlessOutputSpec},
    },
    client::ClientRole,
    input::{seat_tests::Harness, InputSource},
    state::Skarn,
};

/// Key codes (evdev codes + 8, as xkb has them) of the keys the tests press.
const KEY_SUPER_L: u32 = 133;
const KEY_SHIFT_L: u32 = 50;
const KEY_E: u32 = 26;
const KEY_ESCAPE: u32 = 9;

const INHIBIT_MANAGER: &str = "zwp_keyboard_shortcuts_inhibit_manager_v1";
const SINGLE_PIXEL_MANAGER: &str = "wp_single_pixel_buffer_manager_v1";

/*
 * The client
 */

/// What the client received, written out.
#[derive(Default)]
struct Seen {
    globals: Vec<(u32, String, u32)>,
    syncs: usize,
    /// `active` and `inactive`, in order, as `(surface protocol id, active)`.
    inhibitor: Vec<(u32, bool)>,
    /// Keys the client was sent, as evdev codes.
    keys: Vec<u32>,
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

impl wayland_client::Dispatch<WlKeyboard, ()> for Seen {
    fn event(
        seen: &mut Self,
        _keyboard: &WlKeyboard,
        event: wl_keyboard::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        if let wl_keyboard::Event::Key {
            key,
            state: WEnum::Value(wl_keyboard::KeyState::Pressed),
            ..
        } = event
        {
            seen.keys.push(key);
        }
    }
}

impl wayland_client::Dispatch<ZwpKeyboardShortcutsInhibitorV1, u32> for Seen {
    fn event(
        seen: &mut Self,
        _inhibitor: &ZwpKeyboardShortcutsInhibitorV1,
        event: zwp_keyboard_shortcuts_inhibitor_v1::Event,
        surface: &u32,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        match event {
            zwp_keyboard_shortcuts_inhibitor_v1::Event::Active => seen.inhibitor.push((*surface, true)),
            zwp_keyboard_shortcuts_inhibitor_v1::Event::Inactive => seen.inhibitor.push((*surface, false)),
            _ => {}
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

delegate_noop!(Seen: WlCompositor);
delegate_noop!(Seen: ignore WlSurface);
delegate_noop!(Seen: ignore WlSeat);
delegate_noop!(Seen: ignore WlShm);
delegate_noop!(Seen: WlShmPool);
delegate_noop!(Seen: ignore WlBuffer);
delegate_noop!(Seen: ignore XdgToplevel);
delegate_noop!(Seen: ZwpKeyboardShortcutsInhibitManagerV1);
delegate_noop!(Seen: WpSinglePixelBufferManagerV1);

/// A toplevel window of the client.
struct Toplevel {
    surface: WlSurface,
    _xdg_surface: XdgSurface,
    _toplevel: XdgToplevel,
}

/// A client with a keyboard, xdg-shell and shm.
struct Client {
    conn: Connection,
    queue: EventQueue<Seen>,
    qh: QueueHandle<Seen>,
    registry: WlRegistry,
    seen: Seen,
    compositor: Option<WlCompositor>,
    wm_base: Option<XdgWmBase>,
    shm: Option<WlShm>,
    _keyboard: Option<WlKeyboard>,
}

impl Client {
    fn connect(harness: &mut Harness) -> Client {
        let (server, client) = UnixStream::pair().expect("a socket pair");
        harness.state.accept_client(server, ClientRole::Regular);
        let conn = Connection::from_socket(client).expect("client connection");
        let queue = conn.new_event_queue();
        let qh = queue.handle();
        let registry = conn.display().get_registry(&qh, ());
        let mut client = Client {
            conn,
            queue,
            qh,
            registry,
            seen: Seen::default(),
            compositor: None,
            wm_base: None,
            shm: None,
            _keyboard: None,
        };
        assert!(client.sync(harness));
        client.compositor = Some(client.bind("wl_compositor", 4));
        client.wm_base = Some(client.bind("xdg_wm_base", 1));
        client.shm = Some(client.bind("wl_shm", 1));
        let seat: WlSeat = client.bind("wl_seat", 5);
        client._keyboard = Some(seat.get_keyboard(&client.qh, ()));
        assert!(client.sync(harness));
        client
    }

    /// Sends what is queued and returns once the compositor answered everything; `false` when
    /// the connection died (a protocol error).
    fn sync(&mut self, harness: &mut Harness) -> bool {
        let syncs = self.seen.syncs;
        let _callback = self.conn.display().sync(&self.qh, ());
        for _ in 0..16 {
            if self.conn.flush().is_err() {
                return false;
            }
            turn(harness);
            if self.queue.blocking_dispatch(&mut self.seen).is_err() {
                return false;
            }
            if self.seen.syncs > syncs {
                return true;
            }
        }
        panic!("the compositor never answered wl_display.sync");
    }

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

    /// A toplevel, configured, with `buffer` attached and committed.
    fn window_with(&mut self, harness: &mut Harness, buffer: impl FnOnce(&Client) -> WlBuffer) -> Toplevel {
        let surface = self.compositor.as_ref().unwrap().create_surface(&self.qh, ());
        let xdg_surface = self.wm_base.as_ref().unwrap().get_xdg_surface(&surface, &self.qh, ());
        let toplevel = xdg_surface.get_toplevel(&self.qh, ());
        toplevel.set_title("shortcuts inhibit test".into());
        surface.commit();
        // The initial configure, acknowledged as it arrives.
        assert!(self.sync(harness));
        let buffer = buffer(self);
        surface.attach(Some(&buffer), 0, 0);
        surface.damage_buffer(0, 0, i32::MAX, i32::MAX);
        surface.commit();
        assert!(self.sync(harness));
        assert!(self.sync(harness));
        Toplevel {
            surface,
            _xdg_surface: xdg_surface,
            _toplevel: toplevel,
        }
    }

    /// A 100×80 toplevel drawn with shm, so that the compositor maps and focuses it.
    fn window(&mut self, harness: &mut Harness) -> Toplevel {
        self.window_with(harness, |client| {
            let (width, height) = (100, 80);
            let fd = rustix::fs::memfd_create("skarn-inhibit-test", rustix::fs::MemfdFlags::CLOEXEC).unwrap();
            let size = width * height * 4;
            rustix::fs::ftruncate(&fd, size as u64).unwrap();
            let pool = client
                .shm
                .as_ref()
                .unwrap()
                .create_pool(fd.as_fd(), size, &client.qh, ());
            let buffer = pool.create_buffer(0, width, height, width * 4, wl_shm::Format::Argb8888, &client.qh, ());
            pool.destroy();
            buffer
        })
    }

    /// The `active`/`inactive` events since the last call.
    fn inhibitor_events(&mut self) -> Vec<(u32, bool)> {
        std::mem::take(&mut self.seen.inhibitor)
    }

    /// The keys pressed for the client since the last call.
    fn keys(&mut self) -> Vec<u32> {
        std::mem::take(&mut self.seen.keys)
    }
}

/*
 * The compositor
 */

/// One turn of the main loop (the parts the focus takes part in).
fn turn(harness: &mut Harness) {
    harness
        .event_loop
        .dispatch(Some(Duration::from_millis(2)), &mut harness.state)
        .expect("the event loop dispatches");
    harness.state.space.refresh();
    harness.state.refresh_focus();
    harness
        .state
        .display_handle
        .flush_clients()
        .expect("the clients are flushed");
}

/// Turns the event loop until `done` holds.
fn pump_until(harness: &mut Harness, what: &str, mut done: impl FnMut(&mut Skarn) -> bool) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while !done(&mut harness.state) {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        turn(harness);
    }
}

/// The mapped window whose surface is `toplevel`'s.
fn mapped(harness: &Harness, toplevel: &Toplevel) -> smithay::desktop::Window {
    let id = toplevel.surface.id().protocol_id();
    harness
        .state
        .space
        .elements()
        .find(|window| {
            window
                .toplevel()
                .is_some_and(|surface| surface.wl_surface().id().protocol_id() == id)
        })
        .cloned()
        .expect("the window is mapped")
}

/// Whether `toplevel` has the keyboard focus.
fn focused(harness: &Harness, toplevel: &Toplevel) -> bool {
    let window = mapped(harness, toplevel);
    harness.state.focused_window().is_some_and(|focus| focus == window)
}

/// `keys` go down in order and come up in reverse, as physical keys.
fn chord(harness: &mut Harness, keys: &[u32]) {
    for key in keys {
        harness.key(*key, KeyState::Pressed, InputSource::Physical, false);
    }
    for key in keys.iter().rev() {
        harness.key(*key, KeyState::Released, InputSource::Physical, false);
    }
}

/*
 * The tests
 */

#[test]
fn an_inhibitor_is_active_only_while_its_surface_has_the_keyboard_focus() {
    let Some(mut harness) = Harness::new() else {
        return;
    };
    harness.add_output("A", (1920, 1080), (0, 0));
    let mut client = Client::connect(&mut harness);
    assert_eq!(client.offered(INHIBIT_MANAGER), Some(1), "every client gets the global");
    let manager: ZwpKeyboardShortcutsInhibitManagerV1 = client.bind(INHIBIT_MANAGER, 1);
    let seat: WlSeat = client.bind("wl_seat", 5);

    let first = client.window(&mut harness);
    assert!(focused(&harness, &first), "a new window gets the focus");
    let first_id = first.surface.id().protocol_id();
    // The viewer asks for the keyboard.
    let inhibitor = manager.inhibit_shortcuts(&first.surface, &seat, &client.qh, first_id);
    assert!(client.sync(&mut harness));
    assert_eq!(client.inhibitor_events(), [(first_id, true)]);
    assert!(harness.state.shortcuts_inhibited());

    // Another window takes the focus: the inhibitor goes inactive.
    let second = client.window(&mut harness);
    assert!(focused(&harness, &second));
    assert!(client.sync(&mut harness));
    assert_eq!(client.inhibitor_events(), [(first_id, false)]);
    assert!(!harness.state.shortcuts_inhibited());

    // Back to the first window: active again.
    let serial = SERIAL_COUNTER.next_serial();
    let window = mapped(&harness, &first);
    harness.state.focus_window(&window, serial);
    assert!(client.sync(&mut harness));
    assert_eq!(client.inhibitor_events(), [(first_id, true)]);

    // An inhibitor on a surface without the focus waits for it.
    let second_id = second.surface.id().protocol_id();
    let other = manager.inhibit_shortcuts(&second.surface, &seat, &client.qh, second_id);
    assert!(client.sync(&mut harness));
    assert_eq!(client.inhibitor_events(), []);
    let window = mapped(&harness, &second);
    harness.state.focus_window(&window, SERIAL_COUNTER.next_serial());
    assert!(client.sync(&mut harness));
    assert_eq!(client.inhibitor_events(), [(first_id, false), (second_id, true)]);
    other.destroy();
    assert!(client.sync(&mut harness));
    assert!(
        !harness.state.shortcuts_inhibited(),
        "a destroyed inhibitor inhibits nothing"
    );
    let window = mapped(&harness, &first);
    harness.state.focus_window(&window, SERIAL_COUNTER.next_serial());
    assert!(client.sync(&mut harness));
    assert_eq!(client.inhibitor_events(), [(first_id, true)]);
    client.keys();

    // Inhibited: the default exit bind goes to the client.
    chord(&mut harness, &[KEY_SUPER_L, KEY_SHIFT_L, KEY_E]);
    assert!(client.sync(&mut harness));
    assert!(harness.state.running, "Super+Shift+E went to the client");
    assert_eq!(client.keys(), [KEY_SUPER_L - 8, KEY_SHIFT_L - 8, KEY_E - 8]);

    // `toggle-shortcuts-inhibit` (bound to Super+Escape here) takes the keyboard back, and
    // gives it back; the client never sees the chord's key.
    let config = crate::config::parse(
        "[general]\npanel = false\n\n[binds]\n\"Super+Escape\" = \"toggle-shortcuts-inhibit\"\n",
    )
    .unwrap();
    harness.state.binds = crate::config::compile_binds(&config);
    chord(&mut harness, &[KEY_SUPER_L, KEY_ESCAPE]);
    assert!(client.sync(&mut harness));
    assert_eq!(client.inhibitor_events(), [(first_id, false)]);
    assert!(!harness.state.shortcuts_inhibited());
    chord(&mut harness, &[KEY_SUPER_L, KEY_ESCAPE]);
    assert!(client.sync(&mut harness));
    assert_eq!(client.inhibitor_events(), [(first_id, true)]);
    assert_eq!(
        client.keys(),
        [KEY_SUPER_L - 8, KEY_SUPER_L - 8],
        "only Super reached it"
    );

    // Suspended, the inhibitor stays inactive across focus changes until toggled back.
    chord(&mut harness, &[KEY_SUPER_L, KEY_ESCAPE]);
    let window = mapped(&harness, &second);
    harness.state.focus_window(&window, SERIAL_COUNTER.next_serial());
    let window = mapped(&harness, &first);
    harness.state.focus_window(&window, SERIAL_COUNTER.next_serial());
    assert!(client.sync(&mut harness));
    assert_eq!(client.inhibitor_events(), [(first_id, false)]);
    chord(&mut harness, &[KEY_SUPER_L, KEY_ESCAPE]);
    assert!(client.sync(&mut harness));
    assert_eq!(client.inhibitor_events(), [(first_id, true)]);

    // `[input] shortcuts_inhibit = false` ignores inhibitors, from the reload on.
    harness.state.config.input.shortcuts_inhibit = false;
    harness.state.shortcuts_inhibit_refresh();
    assert!(client.sync(&mut harness));
    assert_eq!(client.inhibitor_events(), [(first_id, false)]);
    harness.state.config.input.shortcuts_inhibit = true;
    harness.state.shortcuts_inhibit_refresh();
    assert!(client.sync(&mut harness));
    assert_eq!(client.inhibitor_events(), [(first_id, true)]);

    // The viewer lets go: Skarn's binds work again.
    inhibitor.destroy();
    assert!(client.sync(&mut harness));
    assert!(!harness.state.shortcuts_inhibited());
    chord(&mut harness, &[KEY_SUPER_L, KEY_SHIFT_L, KEY_E]);
    assert!(!harness.state.running, "the exit binding fired");
}

#[test]
fn a_one_by_one_single_pixel_buffer_attaches_and_is_drawn() {
    let Some(mut harness) = Harness::new() else {
        return;
    };
    if let Err(why) = headless_for_tests(&mut harness.state) {
        eprintln!("skipped: {why}");
        return;
    }
    let spec = HeadlessOutputSpec::parse("HEADLESS-1=320x240@60").unwrap();
    let output = harness
        .state
        .add_headless_output(&spec)
        .expect("the output is added")
        .expect("the output is enabled");
    let presented = |state: &Skarn| {
        let id = output.user_data().get::<OutputId>().copied().expect("a backend output");
        state.backend.devices[&id.node].surfaces[&id.crtc]
            .sink
            .headless()
            .expect("a headless sink")
            .presented
    };

    let mut client = Client::connect(&mut harness);
    assert_eq!(
        client.offered(SINGLE_PIXEL_MANAGER),
        Some(1),
        "every client gets the global"
    );
    let manager: WpSinglePixelBufferManagerV1 = client.bind(SINGLE_PIXEL_MANAGER, 1);
    // Opaque red, as 32-bit fractions of one.
    let toplevel = client.window_with(&mut harness, |client| {
        manager.create_u32_rgba_buffer(u32::MAX, 0, 0, u32::MAX, &client.qh, ())
    });
    assert!(
        client.sync(&mut harness),
        "the buffer attached without a protocol error"
    );
    let window = mapped(&harness, &toplevel);
    let geometry = harness.state.space.element_geometry(&window).expect("in the space");
    assert_eq!((geometry.size.w, geometry.size.h), (1, 1));

    // The renderer draws it (a solid colour, never an import), frame after frame.
    let before = presented(&harness.state);
    harness.state.schedule_repaint_all();
    pump_until(&mut harness, "a frame with the window", |state| {
        presented(state) > before + 1
    });
    assert!(client.sync(&mut harness), "the client is still connected");
}
