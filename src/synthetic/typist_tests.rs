//! The typist: its steps, keymaps and events as plain functions, and its jobs on a whole
//! compositor (the seat harness of [`crate::input`]'s tests) with an application that decodes
//! what it is sent with xkbcommon, as a toolkit does.
//!
//! The compositor tests need a DRM render node for the backend to name; without one they print
//! why and pass.

use std::{
    fs::File,
    os::{
        fd::AsFd,
        unix::{fs::FileExt, net::UnixStream},
    },
    sync::Arc,
    time::{Duration, Instant},
};

use serde_json::json;
use skarn_ipc::{model::Peer, Class, ClassSet};
use smithay::{
    backend::input::KeyState,
    input::keyboard::Keycode,
    reexports::wayland_server::{Client, Resource},
    utils::SERIAL_COUNTER,
};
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
use wayland_protocols::xdg::shell::client::{
    xdg_surface::{self, XdgSurface},
    xdg_toplevel::XdgToplevel,
    xdg_wm_base::{self, XdgWmBase},
};

use super::*;
use crate::{hooks::USER_ACTIVITY, input::seat_tests::Harness, input::InputSource};

/// The text of the acceptance test: Latin-1, a keysym of its own, a character no keymap of the
/// user's has, the two control characters `type` takes.
const TEXT: &str = "Hé€ 😀\nx\ty";

/*
 * Steps, keymaps and events
 */

/// The keysym evdev code `code` types in `chunk`'s keymap, as xkbcommon compiles it.
fn keysym_at(chunk: &Chunk, code: u32) -> Keysym {
    let context = xkb::Context::new(xkb::CONTEXT_NO_FLAGS);
    let keymap = xkb::Keymap::new_from_string(
        &context,
        chunk.keymap.clone(),
        xkb::KEYMAP_FORMAT_TEXT_V1,
        xkb::KEYMAP_COMPILE_NO_FLAGS,
    )
    .expect("the generated keymap compiles");
    xkb::State::new(&keymap).key_get_one_sym(Keycode::new(code + 8))
}

/// The codes pressed in `chunk`, in order.
fn presses(chunk: &Chunk) -> Vec<u32> {
    chunk
        .events
        .iter()
        .filter_map(|event| match event {
            KeyEvent::Key { code, pressed: true } => Some(*code),
            _ => None,
        })
        .collect()
}

#[test]
fn text_is_one_key_per_character_in_a_keymap_that_compiles() {
    let steps = text_steps(TEXT).expect("typable");
    let chunks = plan(&steps);
    assert_eq!(chunks.len(), 1);
    let chunk = &chunks[0];
    let typed: Vec<Keysym> = presses(chunk).iter().map(|code| keysym_at(chunk, *code)).collect();
    let expected = [
        Keysym::H,
        Keysym::eacute,
        Keysym::EuroSign,
        Keysym::space,
        Keysym::new(0x0100_0000 + 0x1F600),
        Keysym::Return,
        Keysym::x,
        Keysym::Tab,
        Keysym::y,
    ];
    assert_eq!(typed, expected);
    // Each key goes down and up, nothing else; the modifiers are never touched.
    assert_eq!(chunk.events.len(), 2 * expected.len());
    assert!(chunk
        .events
        .chunks(2)
        .all(|pair| matches!(pair, [KeyEvent::Key { code: a, pressed: true }, KeyEvent::Key { code: b, pressed: false }] if a == b)));
    // The four modifiers come first, so the first character is on keycode 13.
    assert_eq!(presses(chunk)[0], 13 - 8);
    assert_eq!(keysym_at(chunk, 9 - 8), Keysym::Shift_L);
    assert_eq!(keysym_at(chunk, 12 - 8), Keysym::Super_L);
}

#[test]
fn a_repeated_character_reuses_its_key() {
    let chunks = plan(&text_steps("abab").unwrap());
    assert_eq!(presses(&chunks[0]), [5, 6, 5, 6]);
}

#[test]
fn a_long_text_with_300_distinct_characters_uses_two_keymaps() {
    let text: String = (0..300).map(|i| char::from_u32(0x4E00 + i).unwrap()).collect();
    let steps = text_steps(&text).unwrap();
    let chunks = plan(&steps);
    assert_eq!(chunks.len(), 2);
    assert_eq!(presses(&chunks[0]).len(), KEYS_PER_KEYMAP);
    assert_eq!(presses(&chunks[1]).len(), 300 - KEYS_PER_KEYMAP);
    // Every keycode stays in X11's range, and each keymap types its part of the text.
    let mut typed = String::new();
    for chunk in &chunks {
        for code in presses(chunk) {
            assert!(code + 8 <= 255);
            typed.push(char::from_u32(xkb::keysym_to_utf32(keysym_at(chunk, code))).unwrap());
        }
    }
    assert_eq!(typed, text);
}

#[test]
fn a_chord_holds_its_modifiers_around_its_key() {
    let steps = key_steps(&KeySeq::One("ctrl+shift+t".into())).unwrap();
    assert_eq!(
        steps,
        [TypeStep::Chord {
            mods: MOD_CONTROL | MOD_SHIFT,
            keysym: Keysym::t
        }]
    );
    let chunks = plan(&steps);
    let code = presses(&chunks[0])[0];
    assert_eq!(
        chunks[0].events,
        [
            KeyEvent::Modifiers(0x5),
            KeyEvent::Key { code, pressed: true },
            KeyEvent::Key { code, pressed: false },
            KeyEvent::Modifiers(0),
        ]
    );
    assert_eq!(keysym_at(&chunks[0], code), Keysym::t);

    let steps = key_steps(&KeySeq::Many(vec![
        "super+Return".into(),
        "alt+F4".into(),
        "Escape".into(),
    ]))
    .unwrap();
    let mods: Vec<u32> = steps
        .iter()
        .map(|step| match step {
            TypeStep::Chord { mods, .. } => *mods,
            TypeStep::Char(_) => unreachable!(),
        })
        .collect();
    assert_eq!(mods, [MOD_SUPER, MOD_ALT, 0]);
    // A chord without modifiers leaves them alone.
    let chunks = plan(&steps);
    assert_eq!(chunks[0].events.len(), 4 + 4 + 2);
}

#[test]
fn what_cannot_be_typed_is_refused() {
    let control = text_steps("a\u{1b}b").unwrap_err();
    assert_eq!(control.code, ErrorCode::InvalidParams);
    assert!(control.message.contains("U+001B"), "{}", control.message);
    assert_eq!(text_steps("\r").unwrap_err().code, ErrorCode::InvalidParams);
    assert_eq!(text_steps("\u{7f}").unwrap_err().code, ErrorCode::InvalidParams);
    assert_eq!(
        text_steps(&"a".repeat(MAX_TEXT_BYTES + 1)).unwrap_err().code,
        ErrorCode::TooLarge
    );
    assert!(text_steps(&"é".repeat(MAX_TEXT_BYTES / 2)).is_ok());

    let many = KeySeq::Many(vec!["a".into(); MAX_CHORDS + 1]);
    assert_eq!(key_steps(&many).unwrap_err().code, ErrorCode::InvalidParams);
    assert!(key_steps(&KeySeq::Many(vec!["a".into(); MAX_CHORDS])).is_ok());
    assert_eq!(
        key_steps(&KeySeq::One("ctrl+nosuchkey".into())).unwrap_err().code,
        ErrorCode::InvalidParams
    );
}

/*
 * The application
 */

/// What the application received, decoded.
#[derive(Default)]
struct Seen {
    globals: Vec<(u32, String, u32)>,
    syncs: usize,
    keymap: Option<xkb::State>,
    /// Keymaps received.
    keymaps: usize,
    /// The text its key presses typed, as a toolkit would insert it.
    typed: String,
    /// Keyboard events in order: `enter`, `leave`, `press <keysym>`, `release <keysym>`,
    /// `modifiers <mask>`.
    events: Vec<String>,
    /// The `time` of each key press.
    press_times: Vec<u32>,
    /// Keys down now.
    held: Vec<u32>,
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
        match event {
            wl_keyboard::Event::Keymap { fd, size, .. } => {
                let mut bytes = vec![0; size as usize];
                File::from(fd)
                    .read_exact_at(&mut bytes, 0)
                    .expect("the keymap is readable");
                let text = String::from_utf8(bytes).expect("a UTF-8 keymap");
                let context = xkb::Context::new(xkb::CONTEXT_NO_FLAGS);
                let keymap = xkb::Keymap::new_from_string(
                    &context,
                    text.trim_end_matches('\0').to_owned(),
                    xkb::KEYMAP_FORMAT_TEXT_V1,
                    xkb::KEYMAP_COMPILE_NO_FLAGS,
                )
                .expect("the keymap compiles");
                seen.keymap = Some(xkb::State::new(&keymap));
                seen.keymaps += 1;
            }
            wl_keyboard::Event::Enter { .. } => seen.events.push("enter".into()),
            wl_keyboard::Event::Leave { .. } => {
                seen.held.clear();
                seen.events.push("leave".into());
            }
            wl_keyboard::Event::Key { key, state, time, .. } => {
                let pressed = state == WEnum::Value(wl_keyboard::KeyState::Pressed);
                let keysym = seen
                    .keymap
                    .as_ref()
                    .expect("a keymap before keys")
                    .key_get_one_sym(Keycode::new(key + 8));
                let name = xkb::keysym_get_name(keysym);
                if pressed {
                    seen.press_times.push(time);
                    seen.held.push(key);
                    seen.events.push(format!("press {name}"));
                    match keysym {
                        Keysym::Return => seen.typed.push('\n'),
                        Keysym::Tab => seen.typed.push('\t'),
                        keysym => seen.typed.extend(char::from_u32(xkb::keysym_to_utf32(keysym))),
                    }
                } else {
                    seen.held.retain(|held| *held != key);
                    seen.events.push(format!("release {name}"));
                }
            }
            wl_keyboard::Event::Modifiers {
                mods_depressed,
                mods_latched,
                mods_locked,
                group,
                ..
            } => {
                if let Some(state) = seen.keymap.as_mut() {
                    state.update_mask(mods_depressed, mods_latched, mods_locked, 0, 0, group);
                }
                seen.events.push(format!("modifiers {mods_depressed:#x}"));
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
delegate_noop!(Seen: ignore WlSurface);
delegate_noop!(Seen: ignore WlSeat);
delegate_noop!(Seen: ignore WlShm);
delegate_noop!(Seen: WlShmPool);
delegate_noop!(Seen: ignore WlBuffer);
delegate_noop!(Seen: ignore XdgToplevel);

/// An application with a window and a keyboard.
struct App {
    conn: Connection,
    queue: EventQueue<Seen>,
    qh: QueueHandle<Seen>,
    registry: WlRegistry,
    seen: Seen,
    /// Its server side.
    client: Client,
    /// The window, in the compositor.
    window: Option<Window>,
    _objects: Vec<Box<dyn std::any::Any>>,
}

impl App {
    /// A regular client with a mapped 300 × 200 window.
    fn new(harness: &mut Harness) -> App {
        let (server, client) = UnixStream::pair().expect("a socket pair");
        let server = harness
            .state
            .display_handle
            .insert_client(server, Arc::new(ClientState::with_role(ClientRole::Regular)))
            .expect("the client is inserted");
        let conn = Connection::from_socket(client).expect("client connection");
        let queue = conn.new_event_queue();
        let qh = queue.handle();
        let registry = conn.display().get_registry(&qh, ());
        let mut app = App {
            conn,
            queue,
            qh,
            registry,
            seen: Seen::default(),
            client: server,
            window: None,
            _objects: Vec::new(),
        };
        app.sync(harness);

        let seat: WlSeat = app.bind("wl_seat", 5);
        let compositor: WlCompositor = app.bind("wl_compositor", 4);
        let wm_base: XdgWmBase = app.bind("xdg_wm_base", 1);
        let shm: WlShm = app.bind("wl_shm", 1);
        let qh = app.qh.clone();
        let keyboard = seat.get_keyboard(&qh, ());
        let surface = compositor.create_surface(&qh, ());
        let xdg_surface = wm_base.get_xdg_surface(&surface, &qh, ());
        let toplevel = xdg_surface.get_toplevel(&qh, ());
        surface.commit();
        app.sync(harness);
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
        app.sync(harness);
        app.sync(harness);

        let id = app.client.id();
        app.window = harness
            .state
            .space
            .elements()
            .find(|window| {
                window
                    .toplevel()
                    .and_then(|toplevel| toplevel.wl_surface().client())
                    .is_some_and(|client| client.id() == id)
            })
            .cloned();
        assert!(app.window.is_some(), "the window is mapped");
        app._objects = vec![
            Box::new(keyboard),
            Box::new(surface),
            Box::new(xdg_surface),
            Box::new(toplevel),
            Box::new(buffer),
        ];
        app
    }

    fn window(&self) -> Window {
        self.window.clone().expect("mapped")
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

    /// Sends what is queued and returns once everything the compositor answered has been
    /// dispatched.
    fn sync(&mut self, harness: &mut Harness) {
        let syncs = self.seen.syncs;
        let _callback = self.conn.display().sync(&self.qh, ());
        for _ in 0..64 {
            self.conn.flush().expect("the connection lasts");
            harness.dispatch();
            self.queue.blocking_dispatch(&mut self.seen).expect("client dispatch");
            if self.seen.syncs > syncs {
                return;
            }
        }
        panic!("the compositor never answered wl_display.sync");
    }

    /// Reads and dispatches what arrived, without waiting.
    fn pump(&mut self) {
        self.conn.flush().expect("the connection lasts");
        if let Some(guard) = self.queue.prepare_read() {
            match guard.read() {
                Ok(_) => {}
                Err(wayland_client::backend::WaylandError::Io(err)) if err.kind() == std::io::ErrorKind::WouldBlock => {
                }
                Err(err) => panic!("the client failed: {err}"),
            }
        }
        self.queue.dispatch_pending(&mut self.seen).expect("client dispatch");
    }

    /// The keyboard events since the last call.
    fn events(&mut self) -> Vec<String> {
        std::mem::take(&mut self.seen.events)
    }
}

/*
 * Jobs on a compositor
 */

/// A compositor with one output; `None` without a render node.
fn compositor() -> Option<Harness> {
    let mut harness = Harness::new()?;
    harness.add_output("A", (1920, 1080), (0, 0));
    Some(harness)
}

/// A compositor with an application whose window has the keyboard focus.
fn focused() -> Option<(Harness, App)> {
    let mut harness = compositor()?;
    let mut app = App::new(&mut harness);
    let window = app.window();
    harness.state.focus_window(&window, SERIAL_COUNTER.next_serial());
    app.sync(&mut harness);
    app.events();
    Some((harness, app))
}

/// The context of IPC connection `conn`, which may send input.
fn ipc(conn: u64) -> ActionContext {
    ActionContext {
        origin: ActionOrigin::Ipc {
            conn: ConnId(conn),
            peer: Peer::default(),
        },
        allowed: [Class::Input].into_iter().collect::<ClassSet>(),
    }
}

/// Runs `action` (its JSON form) for connection `conn`: the job it queued, or its error.
fn start(harness: &mut Harness, action: serde_json::Value, conn: u64) -> Result<JobId, IpcError> {
    let action: Action = action.to_string().parse().expect("a valid action");
    match harness.state.run_action(&action, &ipc(conn)) {
        ActionStart::Pending(job) => Ok(job),
        ActionStart::Done(Err(error)) => Err(error),
        ActionStart::Done(Ok(reply)) => panic!("answered at once: {reply:?}"),
    }
}

/// The answer to `job`, once there is one.
fn answer(harness: &Harness, job: JobId) -> Option<Result<(), IpcError>> {
    harness
        .state
        .synthetic
        .typist
        .finished
        .iter()
        .find(|(finished, _)| *finished == job)
        .map(|(_, result)| result.clone())
}

/// Turns the loop, and reads `apps`' events, until `done`.
fn wait(harness: &mut Harness, apps: &mut [&mut App], mut done: impl FnMut(&mut Harness, &mut [&mut App]) -> bool) {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        harness.dispatch();
        for app in apps.iter_mut() {
            app.pump();
        }
        if done(harness, apps) {
            return;
        }
        assert!(Instant::now() < deadline, "timed out");
        std::thread::sleep(Duration::from_millis(1));
    }
}

/// Waits for `job`'s answer, then for everything the applications were sent.
fn finish(harness: &mut Harness, apps: &mut [&mut App], job: JobId) -> Result<(), IpcError> {
    wait(harness, apps, |harness, _| answer(harness, job).is_some());
    for app in apps.iter_mut() {
        app.sync(harness);
    }
    answer(harness, job).unwrap()
}

#[test]
fn text_reaches_the_focused_client_exactly_and_is_no_user_activity() {
    let Some((mut harness, mut app)) = focused() else {
        return;
    };
    // A physical key is user activity: the counter counts.
    USER_ACTIVITY.with(|count| count.set(0));
    harness.key(38, KeyState::Pressed, InputSource::Physical, false);
    harness.key(38, KeyState::Released, InputSource::Physical, false);
    assert_eq!(USER_ACTIVITY.with(|count| count.get()), 2);
    app.sync(&mut harness);
    app.seen.typed.clear();
    app.events();

    USER_ACTIVITY.with(|count| count.set(0));
    let job = start(&mut harness, json!({ "type": { "text": TEXT, "delay_ms": 0 } }), 1).unwrap();
    assert_eq!(finish(&mut harness, &mut [&mut app], job), Ok(()));
    assert_eq!(app.seen.typed, TEXT);
    assert!(app.seen.held.is_empty(), "every key went up");
    // Neither the idle timer nor the outputs' wake (both bodies of this hook, contract A8) ever
    // heard of it, so an output that is off stays off.
    assert_eq!(USER_ACTIVITY.with(|count| count.get()), 0, "typing is no user activity");

    // The typist's keyboard is the core's typist source, and holds nothing now.
    let source = harness.state.synthetic.source_of(&crate::synthetic::SourceKind::Typist);
    let source = source.expect("the typist's keyboard is a source");
    assert_eq!(harness.state.synthetic.held(source), Some((Vec::new(), Vec::new())));

    // The seat's keymap comes back with the next physical key, and types as before.
    app.seen.typed.clear();
    harness.key(38, KeyState::Pressed, InputSource::Physical, false);
    harness.key(38, KeyState::Released, InputSource::Physical, false);
    app.sync(&mut harness);
    assert_eq!(app.seen.typed, "a");
}

#[test]
fn a_chord_is_its_modifiers_its_key_and_no_modifiers() {
    let Some((mut harness, mut app)) = focused() else {
        return;
    };
    let job = start(&mut harness, json!({ "send-keys": { "keys": "ctrl+shift+t" } }), 1).unwrap();
    assert_eq!(finish(&mut harness, &mut [&mut app], job), Ok(()));
    let events: Vec<String> = app
        .events()
        .into_iter()
        .filter(|event| event != "enter" && event != "leave")
        .collect();
    // Smithay sends the modifiers again with each keymap switch; what matters is the order.
    let wanted = ["modifiers 0x5", "press t", "release t", "modifiers 0x0"];
    let mut rest = events.iter().skip_while(|event| *event != wanted[0]);
    for event in wanted {
        assert!(rest.any(|seen| seen == event), "{event} in order in {events:?}");
    }
    assert_eq!(events.last().map(String::as_str), Some("modifiers 0x0"), "{events:?}");
}

#[test]
fn a_long_text_is_typed_with_two_keymaps() {
    let Some((mut harness, mut app)) = focused() else {
        return;
    };
    let text: String = (0..300).map(|i| char::from_u32(0x4E00 + i).unwrap()).collect();
    let keymaps = app.seen.keymaps;
    let job = start(&mut harness, json!({ "type": { "text": text, "delay_ms": 0 } }), 1).unwrap();
    assert_eq!(finish(&mut harness, &mut [&mut app], job), Ok(()));
    assert_eq!(app.seen.typed, text);
    assert_eq!(app.seen.keymaps - keymaps, 2, "one keymap per chunk");
}

#[test]
fn closing_the_connection_mid_job_releases_the_held_key() {
    let Some((mut harness, mut app)) = focused() else {
        return;
    };
    let job = start(
        &mut harness,
        json!({ "type": { "text": "abcdefghijklmnopqrstuvwxyz", "delay_ms": 30 } }),
        7,
    )
    .unwrap();
    // Until a key is down.
    wait(&mut harness, &mut [&mut app], |_, apps| !apps[0].seen.held.is_empty());
    harness.state.on_ipc_connection_closed(ConnId(7));
    let result = finish(&mut harness, &mut [&mut app], job);
    assert_eq!(result.unwrap_err().code, ErrorCode::Cancelled);
    assert!(app.seen.held.is_empty(), "the held key went up: {:?}", app.seen.events);
    assert!(app.seen.typed.len() < 26, "the job stopped early: {:?}", app.seen.typed);
    let presses = app
        .seen
        .events
        .iter()
        .filter(|event| event.starts_with("press"))
        .count();
    let releases = app
        .seen
        .events
        .iter()
        .filter(|event| event.starts_with("release"))
        .count();
    assert_eq!(presses, releases);

    // The typist carries on with the next job.
    app.seen.typed.clear();
    let job = start(&mut harness, json!({ "type": { "text": "ok", "delay_ms": 0 } }), 8).unwrap();
    assert_eq!(finish(&mut harness, &mut [&mut app], job), Ok(()));
    assert_eq!(app.seen.typed, "ok");
}

#[test]
fn window_moves_the_focus_to_it_and_back() {
    let Some(mut harness) = compositor() else {
        return;
    };
    let mut other = App::new(&mut harness);
    let mut focused = App::new(&mut harness);
    let focused_window = focused.window();
    harness
        .state
        .focus_window(&focused_window, SERIAL_COUNTER.next_serial());
    focused.sync(&mut harness);
    other.sync(&mut harness);
    focused.events();
    other.events();
    harness.state.capture_refresh();
    let id = harness.state.ipc_window_id(&other.window()).expect("listed");

    let job = start(
        &mut harness,
        json!({ "type": { "text": "hi", "window": id, "delay_ms": 0 } }),
        1,
    )
    .unwrap();
    assert_eq!(finish(&mut harness, &mut [&mut focused, &mut other], job), Ok(()));
    assert_eq!(other.seen.typed, "hi");
    assert_eq!(focused.seen.typed, "");
    // The other window had the keyboard for the job only.
    let other_events = other.events();
    assert_eq!(
        other_events.first().map(String::as_str),
        Some("enter"),
        "{other_events:?}"
    );
    assert_eq!(
        other_events.last().map(String::as_str),
        Some("leave"),
        "{other_events:?}"
    );
    let focus_events: Vec<String> = focused
        .events()
        .into_iter()
        .filter(|event| event == "enter" || event == "leave")
        .collect();
    assert_eq!(focus_events, ["leave", "enter"]);
    assert_eq!(harness.state.focused_window(), Some(focused_window));

    // A window that is not listed.
    let error = start(&mut harness, json!({ "type": { "text": "x", "window": "nope" } }), 1).unwrap_err();
    assert_eq!(error.code, ErrorCode::NoSuchWindow);
}

#[test]
fn keys_are_paced_by_delay_ms() {
    let Some((mut harness, mut app)) = focused() else {
        return;
    };
    let delay = 20;
    let job = start(
        &mut harness,
        json!({ "type": { "text": "abcdefgh", "delay_ms": delay } }),
        1,
    )
    .unwrap();
    assert_eq!(finish(&mut harness, &mut [&mut app], job), Ok(()));
    assert_eq!(app.seen.typed, "abcdefgh");
    // A press, the delay, its release, the delay: two delays from press to press (loose).
    let times = &app.seen.press_times;
    let gaps: Vec<u32> = times.windows(2).map(|pair| pair[1] - pair[0]).collect();
    let mean = gaps.iter().sum::<u32>() as f64 / gaps.len() as f64;
    let expected = f64::from(2 * delay);
    assert!(
        (expected * 0.5..=expected * 1.5).contains(&mean),
        "{mean} ms between presses, {expected} expected: {gaps:?}"
    );
}

#[test]
fn the_gate_refuses_and_cancels_jobs() {
    let Some((mut harness, mut app)) = focused() else {
        return;
    };
    // A job while the session is locked is refused at once.
    harness.state.synthetic_lock_changed(true);
    let refused = start(&mut harness, json!({ "type": { "text": "x" } }), 1).unwrap_err();
    assert_eq!(refused.code, ErrorCode::InputBlocked);
    harness.state.synthetic_lock_changed(false);

    // The lock closing the gate mid-job cancels it with input-blocked, and lets go of its key.
    let job = start(
        &mut harness,
        json!({ "type": { "text": "abcdefghijklmnopqrstuvwxyz", "delay_ms": 30 } }),
        1,
    )
    .unwrap();
    let queued = start(&mut harness, json!({ "type": { "text": "later" } }), 2).unwrap();
    wait(&mut harness, &mut [&mut app], |_, apps| !apps[0].seen.typed.is_empty());
    harness.state.synthetic_lock_changed(true);
    let error = finish(&mut harness, &mut [&mut app], job).unwrap_err();
    assert_eq!(error.code, ErrorCode::InputBlocked);
    assert_eq!(error.data, Some(json!({ "reason": "locked" })));
    assert_eq!(
        answer(&harness, queued).unwrap().unwrap_err().code,
        ErrorCode::InputBlocked
    );
    assert!(app.seen.typed.len() < 26);
    assert!(app.seen.held.is_empty(), "{:?}", app.seen.events);
    harness.state.synthetic_lock_changed(false);
}

#[test]
fn one_job_per_connection_and_limits() {
    let Some((mut harness, mut app)) = focused() else {
        return;
    };
    let job = start(&mut harness, json!({ "type": { "text": "abc", "delay_ms": 20 } }), 1).unwrap();
    let busy = start(&mut harness, json!({ "send-keys": { "keys": "a" } }), 1).unwrap_err();
    assert_eq!(busy.code, ErrorCode::Busy);
    // Another connection queues behind it.
    let second = start(&mut harness, json!({ "send-keys": { "keys": ["x", "y"] } }), 2).unwrap();
    assert_eq!(finish(&mut harness, &mut [&mut app], job), Ok(()));
    assert_eq!(finish(&mut harness, &mut [&mut app], second), Ok(()));
    assert_eq!(app.seen.typed, "abcxy");

    let slow = start(&mut harness, json!({ "type": { "text": "x", "delay_ms": 201 } }), 3).unwrap_err();
    assert_eq!(slow.code, ErrorCode::InvalidParams);
    // Nothing to type is done at once.
    let action: Action = json!({ "type": { "text": "" } }).to_string().parse().unwrap();
    assert_eq!(
        harness.state.run_action(&action, &ipc(3)),
        ActionStart::Done(Ok(ActionReply::default()))
    );
    // Binds cannot hold it; if anything else ran it, it would be refused.
    let error = match harness.state.typist_action(&action, &ActionContext::bind()) {
        ActionStart::Done(Err(error)) => error,
        other => panic!("{other:?}"),
    };
    assert_eq!(error.code, ErrorCode::InvalidParams);
}

#[test]
fn the_typist_sees_its_keyboard_only_and_regular_clients_never_see_it() {
    let Some((mut harness, mut app)) = focused() else {
        return;
    };
    let job = start(&mut harness, json!({ "type": { "text": "a" } }), 1).unwrap();
    assert_eq!(finish(&mut harness, &mut [&mut app], job), Ok(()));
    // `[input] virtual_devices` is off: a regular client sees no virtual keyboard manager,
    // although the typist has one.
    let late = App::new(&mut harness);
    assert!(
        !late
            .seen
            .globals
            .iter()
            .any(|(_, interface, _)| interface == "zwp_virtual_keyboard_manager_v1"),
        "the typist's manager is the typist's"
    );
}
