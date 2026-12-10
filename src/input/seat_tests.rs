//! The seat pipeline of [`crate::input`] on a whole compositor, in one process: keys through
//! [`Skarn::keyboard_key`] reach the binds, a warp through [`Skarn::pointer_motion_to`] lands
//! exactly where it was asked whatever the output layout, and a click through
//! [`Skarn::pointer_button`] reaches the client under the pointer.
//!
//! Unlike the other protocol harnesses (`src/ui/seat_tests.rs`), which build a `TestState` of
//! Smithay's parts, this one runs a real [`Skarn`]: the seat functions are Skarn's and need its
//! shell, space and keyboard filter. It has no GPU, session or libinput (the backend holds no
//! device; outputs are mapped into the space as the headless backend does), and its clients are
//! wayland-client connections over socket pairs, run on the test thread in turns with the event
//! loop until the answer to a `wl_display.sync` arrives.
//!
//! [`Skarn::new`] also listens on a socket and exports `WAYLAND_DISPLAY` into the process, so the
//! harness points `XDG_RUNTIME_DIR` at a private directory first (once per test process, before
//! any compositor exists; `gsettings`, which the decorations run, gets no dconf and no bus either)
//! and builds one compositor at a time. The backend names a DRM node, the first render node
//! found; on a machine without one the tests print why and pass.
//!
//! The IPC's input actions are tested on this harness too (`src/synthetic/tests.rs`), which is
//! why it is `pub(crate)`; its client writes down the keys it is sent for them.

use std::{
    cell::RefCell,
    os::{
        fd::AsFd,
        unix::fs::{DirBuilderExt, MetadataExt},
        unix::net::UnixStream,
    },
    path::PathBuf,
    sync::{Arc, Mutex, MutexGuard, OnceLock},
    time::{Duration, Instant},
};

use smithay::{
    backend::{
        drm::DrmNode,
        input::{ButtonState, KeyState},
    },
    input::keyboard::{Keycode, XkbConfig},
    output::{Mode, Output, PhysicalProperties, Subpixel},
    reexports::{
        calloop::EventLoop,
        wayland_server::{backend::DisconnectReason, Display, Resource},
    },
    utils::{Logical, Point, Transform},
};
use wayland_client::{
    delegate_noop,
    protocol::{
        wl_buffer::WlBuffer,
        wl_callback::WlCallback,
        wl_compositor::WlCompositor,
        wl_keyboard::{self, WlKeyboard},
        wl_pointer::{self, WlPointer},
        wl_registry::{self, WlRegistry},
        wl_seat::WlSeat,
        wl_shm::{self, WlShm},
        wl_shm_pool::WlShmPool,
        wl_surface::WlSurface,
        wl_touch::{self, WlTouch},
    },
    Connection, EventQueue, Proxy, QueueHandle, WEnum,
};
use wayland_protocols::wp::tablet::zv2::client::{
    zwp_tablet_manager_v2::ZwpTabletManagerV2,
    zwp_tablet_seat_v2::{self, ZwpTabletSeatV2},
    zwp_tablet_tool_v2::{self, ZwpTabletToolV2},
    zwp_tablet_v2::ZwpTabletV2,
};
use wayland_protocols::wp::tearing_control::v1::client::{
    wp_tearing_control_manager_v1::WpTearingControlManagerV1, wp_tearing_control_v1::WpTearingControlV1,
};
use wayland_protocols::wp::text_input::zv3::client::{
    zwp_text_input_manager_v3::ZwpTextInputManagerV3,
    zwp_text_input_v3::{self, ZwpTextInputV3},
};
use wayland_protocols::xdg::shell::client::{
    xdg_popup::{self, XdgPopup},
    xdg_positioner::XdgPositioner,
    xdg_surface::{self, XdgSurface},
    xdg_toplevel::{self, XdgToplevel},
    xdg_wm_base::{self, XdgWmBase},
};

use super::InputSource;
use crate::{
    backend::{Backend, Options},
    client::ClientRole,
    config::{compile_all_binds, Config},
    cursor::Cursor,
    state::Skarn,
};

/// Key codes (evdev codes + 8, as xkb has them) of the keys the tests press.
const KEY_SUPER_L: u32 = 133;
const KEY_SHIFT_L: u32 = 50;
const KEY_E: u32 = 26;

/// The Linux input code of the left mouse button.
const BTN_LEFT: u32 = 0x110;

/*
 * The compositor
 */

impl Drop for Harness {
    /// Disconnects the clients before the compositor goes, which a session's end has no need
    /// to. A surface that is never destroyed keeps its own data (Smithay lists it among its own
    /// children), and with them the textures of its buffers and the Vulkan device they are on:
    /// a test process that leaves some fifty devices behind is refused the next one, and every
    /// test after that which needs a renderer passes without having run. And it ends in a
    /// segmentation fault after its `test result`: the driver takes itself down at exit while
    /// the threads of the devices left behind still run.
    fn drop(&mut self) {
        // Not on the way out of a failed test: a second panic would abort the process.
        if !std::thread::panicking() {
            self.disconnect_clients();
        }
    }
}

/// One compositor at a time: [`Skarn::new`] sets `WAYLAND_DISPLAY` for the whole process.
static COMPOSITOR: Mutex<()> = Mutex::new(());

/// The private runtime directory, made and exported once per process. One per user, so that
/// runs leave nothing behind but it: the compositors' sockets go with them, and concurrent runs
/// pick different socket names as any two compositors do. A directory of that name that is not
/// the user's own, or that others may enter, is refused.
fn private_runtime_dir() -> &'static PathBuf {
    static DIR: OnceLock<PathBuf> = OnceLock::new();
    DIR.get_or_init(|| {
        let uid = rustix::process::getuid().as_raw();
        let dir = std::env::temp_dir().join(format!("skarn-seat-tests-{uid}"));
        std::fs::DirBuilder::new()
            .mode(0o700)
            .recursive(true)
            .create(&dir)
            .expect("a private runtime directory");
        let metadata = std::fs::symlink_metadata(&dir).expect("the runtime directory exists");
        assert!(
            metadata.is_dir() && metadata.uid() == uid && metadata.mode() & 0o077 == 0,
            "{} is not a private directory of this user",
            dir.display()
        );
        // Set once, before the first compositor listens; later tests read the same value.
        std::env::set_var("XDG_RUNTIME_DIR", &dir);
        // The decorations ask `gsettings` for the icon theme: an in-memory backend and no bus
        // keep it away from the user's dconf database and session bus.
        std::env::set_var("GSETTINGS_BACKEND", "memory");
        std::env::set_var(
            "DBUS_SESSION_BUS_ADDRESS",
            format!("unix:path={}/no-bus", dir.display()),
        );
        dir
    })
}

/// The first DRM render node of the machine, for the backend to name.
fn render_node() -> Option<DrmNode> {
    let mut paths: Vec<PathBuf> = std::fs::read_dir("/dev/dri")
        .ok()?
        .filter_map(|entry| entry.ok().map(|entry| entry.path()))
        .filter(|path| {
            path.file_name()
                .is_some_and(|name| name.to_string_lossy().starts_with("renderD"))
        })
        .collect();
    paths.sort();
    paths.into_iter().find_map(|path| DrmNode::from_path(path).ok())
}

/// A compositor without devices: its event loop and its state.
pub(crate) struct Harness {
    pub(crate) event_loop: EventLoop<'static, Skarn>,
    pub(crate) state: Skarn,
    _guard: MutexGuard<'static, ()>,
}

impl Harness {
    /// A compositor with the default bindings and a US keyboard, or `None` (and why, printed)
    /// when the machine has no DRM node to name.
    pub(crate) fn new() -> Option<Harness> {
        let guard = COMPOSITOR.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        Watchdog::restart();
        private_runtime_dir();
        let Some(node) = render_node() else {
            eprintln!("skipped: no DRM render node for the backend to name");
            return None;
        };
        let backend = Backend {
            session: None,
            primary_gpu: node,
            primary_node: node,
            devices: Default::default(),
            leasing: Default::default(),
            cursor: Cursor::fallback(),
            keyboards: Vec::new(),
            pointers: Vec::new(),
            absolutes: Vec::new(),
            options: Options::default(),
            headless: None,
            output_overrides: Default::default(),
            fatal: None,
        };
        let mut event_loop = EventLoop::try_new().expect("an event loop");
        let display = Display::new().expect("a display");
        let mut state = Skarn::new(display, &mut event_loop, backend).expect("the compositor");
        // A compositor with the panel off, as the tests switch it on themselves.
        state.config = Config::without_panel();
        (state.binds, state.switcher_binds) = compile_all_binds(&Config::without_panel());
        let keyboard = state.seat.get_keyboard().expect("a keyboard");
        let us = XkbConfig {
            layout: "us",
            ..XkbConfig::default()
        };
        keyboard.set_xkb_config(&mut state, us).expect("the us layout");
        Some(Harness {
            event_loop,
            state,
            _guard: guard,
        })
    }

    /// Maps an output `name` of `size` at `location` in the space and announces it
    /// (`on_output_added`: the workspaces give it one to show), as a backend does.
    pub(crate) fn add_output(&mut self, name: &str, size: (i32, i32), location: (i32, i32)) -> Output {
        self.add_output_scaled(name, size, location, 1.0)
    }

    /// [`Harness::add_output`] at `scale`: `size` is the mode's (physical pixels), `location`
    /// logical, as a backend maps them.
    pub(crate) fn add_output_scaled(
        &mut self,
        name: &str,
        size: (i32, i32),
        location: (i32, i32),
        scale: f64,
    ) -> Output {
        let properties = PhysicalProperties {
            size: (600, 340).into(),
            subpixel: Subpixel::Unknown,
            make: "Skarn".into(),
            model: "Test".into(),
            serial_number: String::new(),
        };
        let output = Output::new(name.into(), properties);
        let mode = Mode {
            size: size.into(),
            refresh: 60_000,
        };
        output.change_current_state(
            Some(mode),
            Some(Transform::Normal),
            Some(if scale == 1.0 {
                smithay::output::Scale::Integer(1)
            } else {
                smithay::output::Scale::Fractional(scale)
            }),
            Some(location.into()),
        );
        output.set_preferred(mode);
        self.state.space.map_output(&output, location);
        self.state.on_output_added(&output);
        output
    }

    /// Handles what the clients sent and sends the answers, as a turn of the main loop does.
    pub(crate) fn dispatch(&mut self) {
        self.event_loop
            .dispatch(Some(Duration::ZERO), &mut self.state)
            .expect("the event loop dispatches");
        self.state.space.refresh();
        self.state
            .display_handle
            .flush_clients()
            .expect("the clients are flushed");
    }

    /// Disconnects every client and destroys what they had, as the display does for a client
    /// that hung up.
    fn disconnect_clients(&mut self) {
        let handle = self.state.display_handle.backend_handle();
        let mut clients = Vec::new();
        handle.with_all_clients(|client| clients.push(client));
        for client in clients {
            handle.kill_client(client, DisconnectReason::ConnectionClosed);
        }
        // The display destroys the objects of dead clients after it handled a client's event:
        // that of one more client, which hangs up at once.
        let Ok((server, client)) = UnixStream::pair() else {
            return;
        };
        self.state.accept_client(server, ClientRole::Regular);
        drop(client);
        let _ = self.event_loop.dispatch(Some(Duration::ZERO), &mut self.state);
    }

    /// A client with a seat, xdg-shell and shm.
    pub(crate) fn connect(&mut self) -> App {
        let (server, client) = UnixStream::pair().expect("a socket pair");
        self.state.accept_client(server, ClientRole::Regular);
        let mut app = App::new(client);
        app.sync(self);
        app.bind_globals();
        app.sync(self);
        app
    }

    /// The pointer's position.
    pub(crate) fn pointer(&self) -> Point<f64, Logical> {
        self.state.pointer.current_location()
    }

    /// The key `keycode` goes down or up, from `source`.
    pub(crate) fn key(&mut self, keycode: u32, state: KeyState, source: InputSource, binds: bool) {
        self.state
            .keyboard_key(Keycode::new(keycode), state, 0, None, source, binds);
    }

    /// `Super+Shift+E` goes down and comes up again, from `source`.
    pub(crate) fn super_shift_e(&mut self, source: InputSource, binds: bool) {
        for key in [KEY_SUPER_L, KEY_SHIFT_L, KEY_E] {
            self.key(key, KeyState::Pressed, source, binds);
        }
        for key in [KEY_E, KEY_SHIFT_L, KEY_SUPER_L] {
            self.key(key, KeyState::Released, source, binds);
        }
    }
}

/// How long a watched test has, from the moment it got its compositor.
const WATCHED: Duration = Duration::from_secs(60);

thread_local! {
    /// When the watchdog of the test on this thread bites, while it has one.
    static DEADLINE: RefCell<Option<Arc<Mutex<Instant>>>> = const { RefCell::new(None) };
}

/// Fails a test that deadlocks rather than letting it hang: unless it is dropped within a
/// minute, it prints `what` and aborts the test process. The compositor is not `Send`, so the
/// test cannot run on a thread of its own to be timed out; and a test stuck on a lock keeps
/// [`COMPOSITOR`] too, which would hang every harness test after it.
///
/// The minute starts again with every compositor the test gets ([`Harness::new`]). A test
/// waits for [`COMPOSITOR`] behind every other test that wants one, once for each compositor it
/// makes, and that wait is nobody's deadlock: a test that makes nine in a row, seven seconds of
/// work, was aborted in a full run for the minute it had mostly spent waiting.
pub(crate) struct Watchdog {
    _done: std::sync::mpsc::Sender<()>,
}

impl Watchdog {
    pub(crate) fn new(what: &'static str) -> Watchdog {
        let (done, wait) = std::sync::mpsc::channel::<()>();
        let deadline = Arc::new(Mutex::new(Instant::now() + WATCHED));
        DEADLINE.with_borrow_mut(|own| *own = Some(deadline.clone()));
        let due = move || *deadline.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        std::thread::spawn(move || {
            loop {
                match wait.recv_timeout(due().saturating_duration_since(Instant::now())) {
                    // The test got a compositor meanwhile.
                    Err(std::sync::mpsc::RecvTimeoutError::Timeout) if due() > Instant::now() => {}
                    Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                        // Past the test harness's capture, which the abort would never print.
                        let message = format!(
                            "deadlock: {what} did not finish within a minute of getting its compositor; aborting the tests\n"
                        );
                        let _ = std::io::Write::write_all(&mut std::io::stderr(), message.as_bytes());
                        std::process::abort();
                    }
                    // Dropped: the test is over.
                    _ => return,
                }
            }
        });
        Watchdog { _done: done }
    }

    /// The test on this thread got the compositor: its minute starts now.
    fn restart() {
        DEADLINE.with_borrow(|own| {
            if let Some(deadline) = own {
                *deadline.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = Instant::now() + WATCHED;
            }
        });
    }
}

impl Drop for Watchdog {
    fn drop(&mut self) {
        // The next test on this thread has a watchdog of its own, or none.
        let _ = DEADLINE.try_with(|own| own.borrow_mut().take());
    }
}

#[test]
fn a_watchdogs_minute_starts_again_with_the_compositor() {
    let due = || DEADLINE.with_borrow(|own| own.as_ref().map(|deadline| *deadline.lock().unwrap()));
    assert_eq!(due(), None);
    // Without a watchdog there is nothing to push back.
    Watchdog::restart();
    assert_eq!(due(), None);
    let watchdog = Watchdog::new("a_watchdogs_minute_starts_again_with_the_compositor");
    let first = due().expect("the watchdog has a deadline");
    std::thread::sleep(Duration::from_millis(2));
    Watchdog::restart();
    assert!(due().expect("the watchdog has a deadline") > first);
    drop(watchdog);
    assert_eq!(due(), None, "the thread's next test starts without one");
}

/*
 * The client
 */

/// What the client received, written out.
#[derive(Default)]
struct Seen {
    globals: Vec<(u32, String, u32)>,
    syncs: usize,
    events: Vec<String>,
    /// The serial of the last button event, for a menu's grab.
    serial: u32,
    /// The toplevels that were asked to close (`xdg_toplevel.close`), by protocol id.
    closes: Vec<u32>,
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
            wl_pointer::Event::Enter {
                surface,
                surface_x,
                surface_y,
                ..
            } => seen.events.push(format!(
                "pointer.enter {} {surface_x} {surface_y}",
                surface.id().protocol_id()
            )),
            wl_pointer::Event::Button {
                button, state, serial, ..
            } => {
                let state = match state {
                    WEnum::Value(wl_pointer::ButtonState::Pressed) => "pressed",
                    _ => "released",
                };
                seen.serial = serial;
                seen.events.push(format!("pointer.button {button} {state}"));
            }
            wl_pointer::Event::Leave { surface, .. } => {
                seen.events
                    .push(format!("pointer.leave {}", surface.id().protocol_id()));
            }
            wl_pointer::Event::Axis { axis, .. } => seen.events.push(format!("pointer.axis {axis:?}")),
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
            wl_keyboard::Event::Enter { surface, .. } => {
                seen.events
                    .push(format!("keyboard.enter {}", surface.id().protocol_id()));
            }
            wl_keyboard::Event::Leave { surface, .. } => {
                seen.events
                    .push(format!("keyboard.leave {}", surface.id().protocol_id()));
            }
            wl_keyboard::Event::Modifiers { mods_depressed, .. } => {
                seen.events.push(format!("keyboard.modifiers {mods_depressed}"));
            }
            // As evdev codes, the protocol's: xkb's minus 8.
            wl_keyboard::Event::Key { key, state, .. } => {
                let state = match state {
                    WEnum::Value(wl_keyboard::KeyState::Pressed) => "pressed",
                    _ => "released",
                };
                seen.events.push(format!("keyboard.key {key} {state}"));
            }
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
delegate_noop!(Seen: ZwpTextInputManagerV3);
delegate_noop!(Seen: ZwpTabletManagerV2);
delegate_noop!(Seen: WpTearingControlManagerV1);
delegate_noop!(Seen: WpTearingControlV1);
delegate_noop!(Seen: ignore ZwpTabletV2);

/// The fingers (`wl_touch`), as an application sees them: `touch.down <finger> <x> <y>` in its
/// surface's coordinates, and so on. The serial of a finger's going down is kept as a click's is.
impl wayland_client::Dispatch<WlTouch, ()> for Seen {
    fn event(
        seen: &mut Self,
        _touch: &WlTouch,
        event: wl_touch::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        let event = match event {
            wl_touch::Event::Down { serial, id, x, y, .. } => {
                seen.serial = serial;
                format!("touch.down {id} {x} {y}")
            }
            wl_touch::Event::Motion { id, x, y, .. } => format!("touch.motion {id} {x} {y}"),
            wl_touch::Event::Up { id, .. } => format!("touch.up {id}"),
            wl_touch::Event::Frame => "touch.frame".to_owned(),
            wl_touch::Event::Cancel => "touch.cancel".to_owned(),
            _ => return,
        };
        seen.events.push(event);
    }
}

/// The tablets of the seat: a tablet or a tool that appears is written down (`tablet.added`,
/// `tool.added`).
impl wayland_client::Dispatch<ZwpTabletSeatV2, ()> for Seen {
    fn event(
        seen: &mut Self,
        _seat: &ZwpTabletSeatV2,
        event: zwp_tablet_seat_v2::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        match event {
            zwp_tablet_seat_v2::Event::TabletAdded { .. } => seen.events.push("tablet.added".into()),
            zwp_tablet_seat_v2::Event::ToolAdded { .. } => seen.events.push("tool.added".into()),
            _ => {}
        }
    }

    wayland_client::event_created_child!(Seen, ZwpTabletSeatV2, [
        zwp_tablet_seat_v2::EVT_TABLET_ADDED_OPCODE => (ZwpTabletV2, ()),
        zwp_tablet_seat_v2::EVT_TOOL_ADDED_OPCODE => (ZwpTabletToolV2, ()),
    ]);
}

/// A tablet tool's events, as an application that takes tablets sees them (`tool.…`).
impl wayland_client::Dispatch<ZwpTabletToolV2, ()> for Seen {
    fn event(
        seen: &mut Self,
        _tool: &ZwpTabletToolV2,
        event: zwp_tablet_tool_v2::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        let event = match event {
            zwp_tablet_tool_v2::Event::ProximityIn { surface, .. } => {
                format!("tool.proximity_in {}", surface.id().protocol_id())
            }
            zwp_tablet_tool_v2::Event::ProximityOut => "tool.proximity_out".to_owned(),
            zwp_tablet_tool_v2::Event::Down { .. } => "tool.down".to_owned(),
            zwp_tablet_tool_v2::Event::Up => "tool.up".to_owned(),
            zwp_tablet_tool_v2::Event::Motion { x, y } => format!("tool.motion {x} {y}"),
            zwp_tablet_tool_v2::Event::Pressure { pressure } => format!("tool.pressure {pressure}"),
            zwp_tablet_tool_v2::Event::Button { button, state, .. } => {
                let state = match state {
                    WEnum::Value(zwp_tablet_tool_v2::ButtonState::Pressed) => "pressed",
                    _ => "released",
                };
                format!("tool.button {button} {state}")
            }
            zwp_tablet_tool_v2::Event::Frame { .. } => "tool.frame".to_owned(),
            _ => return,
        };
        seen.events.push(event);
    }
}

/// A text field's events (`zwp_text_input_v3`), as an application with an input method sees
/// them.
impl wayland_client::Dispatch<ZwpTextInputV3, ()> for Seen {
    fn event(
        seen: &mut Self,
        _text_input: &ZwpTextInputV3,
        event: zwp_text_input_v3::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        let event = match event {
            zwp_text_input_v3::Event::Enter { .. } => "text.enter".to_owned(),
            zwp_text_input_v3::Event::Leave { .. } => "text.leave".to_owned(),
            zwp_text_input_v3::Event::CommitString { text } => format!("text.commit {}", text.unwrap_or_default()),
            zwp_text_input_v3::Event::PreeditString { text, .. } => format!("text.preedit {}", text.unwrap_or_default()),
            zwp_text_input_v3::Event::Done { .. } => "text.done".to_owned(),
            _ => return,
        };
        seen.events.push(event);
    }
}
delegate_noop!(Seen: ignore WlSurface);
delegate_noop!(Seen: ignore WlSeat);
delegate_noop!(Seen: ignore WlShm);
delegate_noop!(Seen: WlShmPool);
delegate_noop!(Seen: ignore WlBuffer);
impl wayland_client::Dispatch<XdgToplevel, ()> for Seen {
    fn event(
        seen: &mut Self,
        toplevel: &XdgToplevel,
        event: xdg_toplevel::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        if let xdg_toplevel::Event::Close = event {
            seen.closes.push(wayland_client::Proxy::id(toplevel).protocol_id());
        }
    }
}
delegate_noop!(Seen: XdgPositioner);

impl wayland_client::Dispatch<XdgPopup, ()> for Seen {
    fn event(
        seen: &mut Self,
        _popup: &XdgPopup,
        event: xdg_popup::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        if let xdg_popup::Event::PopupDone = event {
            seen.events.push("popup.done".into());
        }
    }
}

/// What the client made of the globals.
struct Globals {
    compositor: WlCompositor,
    wm_base: XdgWmBase,
    shm: WlShm,
    seat: WlSeat,
    _pointer: WlPointer,
    _keyboard: WlKeyboard,
}

/// A toplevel window of the client.
pub(crate) struct Toplevel {
    pub(crate) surface: WlSurface,
    xdg_surface: XdgSurface,
    _toplevel: XdgToplevel,
}

impl Toplevel {
    /// Asks for another title; takes effect at the next [`App::sync`].
    pub(crate) fn set_title(&self, title: &str) {
        self._toplevel.set_title(title.into());
    }

    /// Whether the compositor asked the window to close (`xdg_toplevel.close`), as `app` saw it
    /// at its last [`App::sync`].
    pub(crate) fn asked_to_close(&self, app: &App) -> bool {
        app.seen
            .closes
            .contains(&wayland_client::Proxy::id(&self._toplevel).protocol_id())
    }

    /// Destroys the window, as a client that closes it does; takes effect at the next
    /// [`App::sync`].
    pub(crate) fn destroy(self) {
        self._toplevel.destroy();
        self.xdg_surface.destroy();
        self.surface.destroy();
    }

    /// Sets the application id; takes effect at the next [`App::sync`].
    pub(crate) fn set_app_id(&self, app_id: &str) {
        self._toplevel.set_app_id(app_id.into());
    }

    /// Asks to be moved (`xdg_toplevel.move`) as a client does from its header bar, with the
    /// serial of the last press it got (a button's or a finger's); takes effect at the next
    /// [`App::sync`].
    pub(crate) fn start_move(&self, app: &App) {
        self._toplevel._move(&app.globals().seat, app.seen.serial);
    }
}

/// A menu of a toplevel (an `xdg_popup`), which may hold a grab.
pub(crate) struct Menu {
    pub(crate) surface: WlSurface,
    _xdg_surface: XdgSurface,
    _popup: XdgPopup,
}

/// The client: its connection and what it received.
pub(crate) struct App {
    conn: Connection,
    queue: EventQueue<Seen>,
    qh: QueueHandle<Seen>,
    registry: WlRegistry,
    seen: Seen,
    globals: Option<Globals>,
}

impl App {
    fn new(stream: UnixStream) -> App {
        let conn = Connection::from_socket(stream).expect("client connection");
        let queue = conn.new_event_queue();
        let qh = queue.handle();
        let registry = conn.display().get_registry(&qh, ());
        App {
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
    pub(crate) fn sync(&mut self, harness: &mut Harness) {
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
        let seat: WlSeat = registry.bind(name("wl_seat"), 5, qh, ());
        self.globals = Some(Globals {
            compositor: registry.bind(name("wl_compositor"), 4, qh, ()),
            wm_base: registry.bind(name("xdg_wm_base"), 1, qh, ()),
            shm: registry.bind(name("wl_shm"), 1, qh, ()),
            _pointer: seat.get_pointer(qh, ()),
            _keyboard: seat.get_keyboard(qh, ()),
            seat,
        });
    }

    fn globals(&self) -> &Globals {
        self.globals.as_ref().expect("the globals are bound")
    }

    /// A text field of the client (`zwp_text_input_v3`), for the tests of the input methods;
    /// its events are written down with the others (`text.…`).
    pub(crate) fn text_input(&mut self, harness: &mut Harness) -> ZwpTextInputV3 {
        let name = self
            .seen
            .globals
            .iter()
            .find(|(_, interface, _)| interface == "zwp_text_input_manager_v3")
            .expect("zwp_text_input_manager_v3 is listed")
            .0;
        let manager: ZwpTextInputManagerV3 = self.registry.bind(name, 1, &self.qh, ());
        let text_input = manager.get_text_input(&self.globals().seat, &self.qh, ());
        self.sync(harness);
        text_input
    }

    /// The client takes the seat's fingers (`wl_touch`), for the tests of the touchscreens: the
    /// seat must have them ([`Skarn::touch_set_present`]). Their events are written down with
    /// the others (`touch.…`).
    pub(crate) fn touch(&mut self, harness: &mut Harness) -> WlTouch {
        let touch = self.globals().seat.get_touch(&self.qh, ());
        self.sync(harness);
        touch
    }

    /// The client takes tablets (`zwp_tablet_manager_v2`), for the tests of the drawing
    /// tablets; what their tools do is written down with the other events (`tool.…`).
    pub(crate) fn tablets(&mut self, harness: &mut Harness) -> ZwpTabletSeatV2 {
        let name = self
            .seen
            .globals
            .iter()
            .find(|(_, interface, _)| interface == "zwp_tablet_manager_v2")
            .expect("zwp_tablet_manager_v2 is listed")
            .0;
        let manager: ZwpTabletManagerV2 = self.registry.bind(name, 1, &self.qh, ());
        let seat = manager.get_tablet_seat(&self.globals().seat, &self.qh, ());
        self.sync(harness);
        seat
    }

    /// A tearing control of `surface` (`wp_tearing_control_v1`), for the tests of tearing; asked
    /// for at the next [`App::sync`].
    pub(crate) fn tearing_control(&mut self, surface: &WlSurface) -> WpTearingControlV1 {
        let name = self
            .seen
            .globals
            .iter()
            .find(|(_, interface, _)| interface == "wp_tearing_control_manager_v1")
            .expect("wp_tearing_control_manager_v1 is listed")
            .0;
        let manager: WpTearingControlManagerV1 = self.registry.bind(name, 1, &self.qh, ());
        manager.get_tearing_control(surface, &self.qh, ())
    }

    /// Sends what is queued and says which protocol error the compositor answered with
    /// (interface and code), if it did: a client that broke a rule is disconnected with one.
    pub(crate) fn protocol_error(&mut self, harness: &mut Harness) -> Option<(String, u32)> {
        let syncs = self.seen.syncs;
        let _callback = self.conn.display().sync(&self.qh, ());
        for _ in 0..16 {
            let _ = self.conn.flush();
            harness.dispatch();
            if self.queue.blocking_dispatch(&mut self.seen).is_err() {
                break;
            }
            // Answered: nothing was wrong with what was sent.
            if self.seen.syncs > syncs || self.conn.protocol_error().is_some() {
                break;
            }
        }
        self.conn
            .protocol_error()
            .map(|error| (error.object_interface, error.code))
    }

    /// A toplevel of `width` × `height`, configured and drawn, so that the compositor maps it.
    pub(crate) fn window(&mut self, harness: &mut Harness, width: i32, height: i32) -> Toplevel {
        self.window_filled(harness, width, height, [0; 4])
    }

    /// [`App::window`] with every pixel `pixel` (`wl_shm` ARGB8888 in memory: B, G, R, A), for
    /// tests that look at what the compositor draws of it.
    pub(crate) fn window_filled(&mut self, harness: &mut Harness, width: i32, height: i32, pixel: [u8; 4]) -> Toplevel {
        self.window_named(harness, None, width, height, pixel)
    }

    /// [`App::window`] of an application that says its id before its first commit, as real ones
    /// do: what the window rules that open a window read.
    pub(crate) fn window_of_app(&mut self, harness: &mut Harness, app_id: &str, width: i32, height: i32) -> Toplevel {
        self.window_named(harness, Some(app_id), width, height, [0; 4])
    }

    fn window_named(
        &mut self,
        harness: &mut Harness,
        app_id: Option<&str>,
        width: i32,
        height: i32,
        pixel: [u8; 4],
    ) -> Toplevel {
        let globals = self.globals();
        let surface = globals.compositor.create_surface(&self.qh, ());
        let xdg_surface = globals.wm_base.get_xdg_surface(&surface, &self.qh, ());
        let toplevel = xdg_surface.get_toplevel(&self.qh, ());
        toplevel.set_title("seat test".into());
        if let Some(app_id) = app_id {
            toplevel.set_app_id(app_id.into());
        }
        surface.commit();
        // The initial configure, acknowledged as it arrives.
        self.sync(harness);

        let fd = rustix::fs::memfd_create("skarn-test-shm", rustix::fs::MemfdFlags::CLOEXEC).unwrap();
        let size = width * height * 4;
        rustix::fs::ftruncate(&fd, size as u64).unwrap();
        if pixel != [0; 4] {
            let pixels: Vec<u8> = pixel.iter().copied().cycle().take(size as usize).collect();
            rustix::io::pwrite(&fd, &pixels, 0).unwrap();
        }
        let pool = self.globals().shm.create_pool(fd.as_fd(), size, &self.qh, ());
        let buffer = pool.create_buffer(0, width, height, width * 4, wl_shm::Format::Argb8888, &self.qh, ());
        pool.destroy();
        surface.attach(Some(&buffer), 0, 0);
        surface.damage_buffer(0, 0, width, height);
        surface.commit();
        self.sync(harness);
        self.sync(harness);
        Toplevel {
            surface,
            xdg_surface,
            _toplevel: toplevel,
        }
    }

    /// A 100 × 60 menu of `parent` at its top-left corner that asks for a grab (`xdg_popup.grab`
    /// with the serial of the last button event the client got), configured but not drawn: the
    /// grab gives it the keyboard all the same.
    pub(crate) fn menu(&mut self, harness: &mut Harness, parent: &Toplevel) -> Menu {
        let globals = self.globals();
        let surface = globals.compositor.create_surface(&self.qh, ());
        let xdg_surface = globals.wm_base.get_xdg_surface(&surface, &self.qh, ());
        let positioner = globals.wm_base.create_positioner(&self.qh, ());
        positioner.set_size(100, 60);
        positioner.set_anchor_rect(0, 0, 1, 1);
        let popup = xdg_surface.get_popup(Some(&parent.xdg_surface), &positioner, &self.qh, ());
        popup.grab(&self.globals().seat, self.seen.serial);
        positioner.destroy();
        surface.commit();
        self.sync(harness);
        Menu {
            surface,
            _xdg_surface: xdg_surface,
            _popup: popup,
        }
    }

    /// Draws `menu` (as [`App::menu`] made it: 100 × 60) with every pixel `pixel` (ARGB8888 in
    /// memory: B, G, R, A), so that the compositor has something of it to show.
    pub(crate) fn draw_menu(&mut self, harness: &mut Harness, menu: &Menu, pixel: [u8; 4]) {
        let (width, height) = (100, 60);
        let fd = rustix::fs::memfd_create("skarn-test-shm", rustix::fs::MemfdFlags::CLOEXEC).unwrap();
        let size = width * height * 4;
        rustix::fs::ftruncate(&fd, size as u64).unwrap();
        let pixels: Vec<u8> = pixel.iter().copied().cycle().take(size as usize).collect();
        rustix::io::pwrite(&fd, &pixels, 0).unwrap();
        let pool = self.globals().shm.create_pool(fd.as_fd(), size, &self.qh, ());
        let buffer = pool.create_buffer(0, width, height, width * 4, wl_shm::Format::Argb8888, &self.qh, ());
        pool.destroy();
        menu.surface.attach(Some(&buffer), 0, 0);
        menu.surface.damage_buffer(0, 0, width, height);
        menu.surface.commit();
        self.sync(harness);
        self.sync(harness);
    }

    /// The events received since the last call.
    pub(crate) fn events(&mut self) -> Vec<String> {
        std::mem::take(&mut self.seen.events)
    }
}

/*
 * The tests
 */

/// A compositor that goes takes its Vulkan device along while a client is still connected and
/// its window is on the screen: the textures of the client's buffers keep no device.
#[test]
fn a_compositor_that_goes_takes_its_vulkan_device_along() {
    use crate::color::icc::tests::{compositor, plug, settle, shown};
    let Some(mut harness) = compositor("") else {
        return;
    };
    plug(&mut harness, "DP-1=640x480@60");
    let mut app = harness.connect();
    app.window_filled(&mut harness, 100, 80, [37, 150, 201, 255]);
    settle(&mut harness);
    shown(&mut harness, "DP-1");
    let devices: Vec<_> = harness
        .state
        .backend
        .devices
        .values()
        .map(|device| device.renderer.device_watch())
        .collect();
    assert_eq!(devices.len(), 1);
    drop(harness);
    assert!(devices[0].upgrade().is_none(), "the Vulkan device outlived its compositor");
    drop(app);
}

#[test]
fn super_shift_e_through_keyboard_key_stops_the_loop() {
    let Some(mut harness) = Harness::new() else {
        return;
    };
    assert!(harness.state.running);
    harness.super_shift_e(InputSource::Physical, true);
    assert!(!harness.state.running, "the default exit binding fired");
}

#[test]
fn a_synthetic_key_fires_binds_only_when_asked() {
    let Some(mut harness) = Harness::new() else {
        return;
    };
    harness.super_shift_e(InputSource::Synthetic(1), false);
    assert!(
        harness.state.running,
        "a synthetic key without binds goes to the client"
    );
    assert!(harness.state.suppressed_keys.is_empty());

    harness.super_shift_e(InputSource::Synthetic(1), true);
    assert!(!harness.state.running, "with binds, the exit binding fired");
    assert!(
        harness.state.suppressed_keys.is_empty(),
        "its release was swallowed too"
    );
}

#[test]
fn a_bind_on_super_alone_fires_on_a_tap_but_not_under_a_chord() {
    let Some(mut harness) = Harness::new() else {
        return;
    };
    let config = crate::config::parse("[general]\ndefault_binds = false\n[binds]\n\"Super_L\" = \"exit\"\n").unwrap();
    (harness.state.binds, harness.state.switcher_binds) = compile_all_binds(&config);
    const KEY_1: u32 = 10;
    let tap = |harness: &mut Harness, between: &dyn Fn(&mut Harness)| {
        harness.key(KEY_SUPER_L, KeyState::Pressed, InputSource::Physical, true);
        between(harness);
        harness.key(KEY_SUPER_L, KeyState::Released, InputSource::Physical, true);
    };

    // Super+1: Super is the modifier of a chord, not a tap.
    tap(&mut harness, &|harness| {
        harness.key(KEY_1, KeyState::Pressed, InputSource::Physical, true);
        harness.key(KEY_1, KeyState::Released, InputSource::Physical, true);
    });
    assert!(harness.state.running, "Super+1 is no tap");
    // Super with a click (a Super+drag): no tap either.
    tap(&mut harness, &|harness| {
        harness
            .state
            .pointer_button(BTN_LEFT, ButtonState::Pressed, 1, InputSource::Physical);
        harness
            .state
            .pointer_button(BTN_LEFT, ButtonState::Released, 2, InputSource::Physical);
    });
    assert!(harness.state.running, "Super+click is no tap");
    // Its press and release reached the client: nothing is left swallowed.
    assert!(harness.state.suppressed_keys.is_empty());

    // Super alone: the bind runs when it comes up.
    harness.key(KEY_SUPER_L, KeyState::Pressed, InputSource::Physical, true);
    assert!(harness.state.running, "a tap runs on the release, not the press");
    harness.key(KEY_SUPER_L, KeyState::Released, InputSource::Physical, true);
    assert!(!harness.state.running, "the Super_L bind ran");
}

#[test]
fn a_warp_lands_exactly_across_outputs_stacked_vertically() {
    let Some(mut harness) = Harness::new() else {
        return;
    };
    // A 1920×1080 output above a wider 2560×1440 one.
    harness.add_output("TOP", (1920, 1080), (0, 0));
    harness.add_output("BOTTOM", (2560, 1440), (0, 1080));

    let on_bottom = Point::from((1000.5, 1500.25));
    harness.state.pointer_motion_to(on_bottom, 0, InputSource::Physical);
    assert_eq!(harness.pointer(), on_bottom, "the lower output, under the upper one");

    let on_top = Point::from((12.75, 7.5));
    harness.state.pointer_motion_to(on_top, 1, InputSource::Physical);
    assert_eq!(harness.pointer(), on_top);

    // Past the upper output's right edge but on the lower output: kept.
    let only_bottom = Point::from((2200.0, 1200.0));
    harness.state.pointer_motion_to(only_bottom, 2, InputSource::Physical);
    assert_eq!(harness.pointer(), only_bottom);

    // Off every output: to the nearest point on one, inside its far edges.
    harness
        .state
        .pointer_motion_to(Point::from((1000.0, 9000.0)), 3, InputSource::Physical);
    assert_eq!(harness.pointer(), Point::from((1000.0, 2519.0)));
    harness
        .state
        .pointer_motion_to(Point::from((2300.0, 100.0)), 4, InputSource::Physical);
    assert_eq!(
        harness.pointer(),
        Point::from((1919.0, 100.0)),
        "the upper output is nearer"
    );
    harness
        .state
        .pointer_motion_to(Point::from((-50.0, 1300.0)), 5, InputSource::Synthetic(1));
    assert_eq!(harness.pointer(), Point::from((0.0, 1300.0)));
}

#[test]
fn a_click_reaches_the_client_surface_under_the_pointer() {
    let Some(mut harness) = Harness::new() else {
        return;
    };
    harness.add_output("A", (1920, 1080), (0, 0));
    let mut app = harness.connect();
    let window = app.window(&mut harness, 300, 200);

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
    let centre = Point::from((
        f64::from(geometry.loc.x + geometry.size.w / 2),
        f64::from(geometry.loc.y + geometry.size.h / 2),
    ));
    let (under, origin) = harness.state.surface_under(centre).expect("a surface at the centre");
    assert_eq!(under.id().protocol_id(), window.surface.id().protocol_id());
    app.events();

    harness.state.pointer_motion_to(centre, 10, InputSource::Physical);
    harness
        .state
        .pointer_button(BTN_LEFT, ButtonState::Pressed, 11, InputSource::Physical);
    harness
        .state
        .pointer_button(BTN_LEFT, ButtonState::Released, 12, InputSource::Physical);
    app.sync(&mut harness);

    let id = window.surface.id().protocol_id();
    let local = centre - origin;
    let events = app.events();
    assert_eq!(
        events
            .iter()
            .filter(|event| event.starts_with("pointer."))
            .cloned()
            .collect::<Vec<_>>(),
        vec![
            format!("pointer.enter {id} {} {}", local.x, local.y),
            format!("pointer.button {BTN_LEFT} pressed"),
            format!("pointer.button {BTN_LEFT} released"),
        ]
    );
    assert!(
        harness.state.focused_window().is_some_and(|focused| focused == mapped),
        "the click focused the window"
    );
}

/// An IPC connection that holds runtime binds, without the IPC's socket: Skarn's end, put where
/// the server keeps its connections, and the shell's end, which reads what it is sent.
struct Shell {
    conn: crate::ipc::ConnId,
    stream: UnixStream,
    lines: skarn_ipc::LineBuffer,
}

impl Shell {
    fn new(harness: &mut Harness) -> Shell {
        use crate::ipc::{
            admission::{PeerInfo, PeerKind},
            conn::{Connection, TokenBucket},
        };
        let (skarn, shell) = UnixStream::pair().expect("a socket pair");
        shell.set_nonblocking(true).unwrap();
        let conn = crate::ipc::ConnId(7);
        let now = std::time::Instant::now();
        let peer = PeerInfo {
            pid: None,
            program: Some("shell".into()),
            kind: PeerKind::Host,
        };
        let connection = Connection::new(conn, skarn, peer, TokenBucket::new(1.0, 1.0, now), now);
        harness.state.ipc.connections.insert(conn, connection);
        Shell {
            conn,
            stream: shell,
            lines: skarn_ipc::LineBuffer::new(1 << 20),
        }
    }

    /// Registers a runtime bind on `chord` that notifies presses and releases, as
    /// `register-bind` does it.
    fn register(&self, harness: &mut Harness, chord: &str) -> String {
        let (chord, modifier) = crate::ipc::binds::check_chord(chord).unwrap();
        assert_eq!(harness.state.ipc_bind_taken(&chord), None);
        let on = skarn_ipc::model::BindOn::Both;
        let owner = skarn_ipc::model::Peer::default();
        let binds = &mut harness.state.ipc.client_binds;
        let bind = binds.register(self.conn, owner, chord, modifier, on, String::new(), None);
        bind.unwrap().id.clone()
    }

    /// What the shell was sent since the last call.
    fn lines(&mut self, harness: &mut Harness) -> Vec<serde_json::Value> {
        use std::io::Read;
        let connection = harness.state.ipc.connections.get_mut(&self.conn).unwrap();
        connection.flush(std::time::Instant::now()).unwrap();
        let mut buf = [0u8; 4096];
        while let Ok(read) = self.stream.read(&mut buf) {
            self.lines.extend(&buf[..read]);
        }
        std::iter::from_fn(|| self.lines.next_line())
            .map(|line| serde_json::from_slice(&line.unwrap()).unwrap())
            .collect()
    }
}

/// The keys the client was sent since the last call.
fn keys(app: &mut App, harness: &mut Harness) -> Vec<String> {
    app.sync(harness);
    app.events()
        .into_iter()
        .filter(|event| event.starts_with("keyboard.key"))
        .collect()
}

#[test]
fn runtime_binds_notify_their_owner_alone_and_a_reload_revokes_them() {
    const KEY_ALT_L: u32 = 64;
    const KEY_TAB: u32 = 23;
    let Some(mut harness) = Harness::new() else {
        return;
    };
    harness.add_output("A", (1920, 1080), (0, 0));
    let mut app = harness.connect();
    let _window = app.window(&mut harness, 300, 200);
    // Focused by a click, so that the keys that go on reach it.
    let mapped = harness.state.space.elements().next().cloned().unwrap();
    let at = harness.state.space.element_geometry(&mapped).unwrap().loc;
    let centre = Point::from((f64::from(at.x + 150), f64::from(at.y + 100)));
    harness.state.pointer_motion_to(centre, 2, InputSource::Physical);
    harness
        .state
        .pointer_button(BTN_LEFT, ButtonState::Pressed, 3, InputSource::Physical);
    harness
        .state
        .pointer_button(BTN_LEFT, ButtonState::Released, 4, InputSource::Physical);
    keys(&mut app, &mut harness);

    let mut shell = Shell::new(&mut harness);
    let switcher = shell.register(&mut harness, "Alt+Tab");
    let launcher = shell.register(&mut harness, "Super_L");
    let triggered = |id: &str, state: &str| serde_json::json!({"event": "bind-triggered", "id": id, "state": state});
    let alt_tab = [
        (KEY_ALT_L, KeyState::Pressed),
        (KEY_TAB, KeyState::Pressed),
        (KEY_TAB, KeyState::Released),
        (KEY_ALT_L, KeyState::Released),
    ];

    // Alt+Tab: the owner hears the press and the release; the client gets Alt, never Tab.
    for (key, state) in alt_tab {
        harness.key(key, state, InputSource::Physical, false);
    }
    assert_eq!(
        keys(&mut app, &mut harness),
        ["keyboard.key 56 pressed", "keyboard.key 56 released"]
    );
    assert_eq!(
        shell.lines(&mut harness),
        [triggered(&switcher, "press"), triggered(&switcher, "release")]
    );

    // An IPC key reaches the bind only with `binds: true`.
    for binds in [false, true] {
        for (key, state) in alt_tab {
            harness.key(key, state, InputSource::Synthetic(1), binds);
        }
    }
    let seen = keys(&mut app, &mut harness);
    let tab = ["keyboard.key 15 pressed", "keyboard.key 15 released"];
    assert_eq!(
        seen.iter().filter(|key| tab.contains(&key.as_str())).count(),
        2,
        "{seen:?}"
    );
    assert_eq!(
        shell.lines(&mut harness),
        [triggered(&switcher, "press"), triggered(&switcher, "release")]
    );

    // Super_L: the owner hears it, and the client gets the key all the same.
    harness.key(KEY_SUPER_L, KeyState::Pressed, InputSource::Physical, false);
    harness.key(KEY_SUPER_L, KeyState::Released, InputSource::Physical, false);
    assert_eq!(
        keys(&mut app, &mut harness),
        ["keyboard.key 125 pressed", "keyboard.key 125 released"]
    );
    assert_eq!(
        shell.lines(&mut harness),
        [triggered(&launcher, "press"), triggered(&launcher, "release")]
    );

    // A reload whose `[binds]` takes Alt+Tab revokes that bind; Alt+Tab is the config's now.
    let config =
        crate::config::parse("[general]\npanel = false\n\n[binds]\n\"Alt+Tab\" = \"toggle-maximize\"\n").unwrap();
    harness.state.apply_input_config(&config);
    assert_eq!(
        shell.lines(&mut harness),
        [serde_json::json!({"event": "bind-revoked", "id": switcher, "reason": "config"})]
    );
    let left: Vec<_> = harness
        .state
        .ipc
        .client_binds
        .iter()
        .map(|bind| bind.id.clone())
        .collect();
    assert_eq!(left, [launcher]);
    for (key, state) in alt_tab {
        harness.key(key, state, InputSource::Physical, false);
    }
    assert!(shell.lines(&mut harness).is_empty());
}
