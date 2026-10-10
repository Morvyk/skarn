//! Pointer binds and focus follows mouse (contract A34): chords and their config errors, the
//! quarter a resize drags from, and on a whole compositor (the seat harness of
//! `src/input/seat_tests.rs`) what a `Super` + drag and pointer motion do to real clients.

use std::os::{fd::AsFd, unix::net::UnixStream};

use smithay::{
    backend::input::{ButtonState, KeyState},
    desktop::Window,
    input::keyboard::ModifiersState,
    utils::{Logical, Point, Rectangle},
};
use wayland_client::{
    delegate_noop,
    protocol::{
        wl_buffer::WlBuffer,
        wl_callback::WlCallback,
        wl_compositor::WlCompositor,
        wl_registry::{self, WlRegistry},
        wl_shm::{self, WlShm},
        wl_shm_pool::WlShmPool,
        wl_surface::WlSurface,
    },
    Connection, EventQueue, QueueHandle,
};
use wayland_protocols::ext::session_lock::v1::client::{
    ext_session_lock_manager_v1::ExtSessionLockManagerV1, ext_session_lock_v1::ExtSessionLockV1,
};
use wayland_protocols_wlr::layer_shell::v1::client::{
    zwlr_layer_shell_v1::{self, ZwlrLayerShellV1},
    zwlr_layer_surface_v1::{self, ZwlrLayerSurfaceV1},
};

use super::*;
use crate::{
    client::ClientRole,
    config::parse,
    input::{
        seat_tests::{App, Harness, Toplevel},
        InputSource,
    },
    shell::Interactive,
    ui::{color_picker::ColorPicker, Modal, ModalOwner},
};

const BTN_LEFT: u32 = 0x110;
const BTN_RIGHT: u32 = 0x111;
/// The key code (evdev + 8) of the left Super key.
const KEY_SUPER_L: u32 = 133;

/*
 * Chords and the config
 */

fn chord(spelt: &str) -> PointerChord {
    parse_pointer_chord(spelt)
        .unwrap_or_else(|| panic!("{spelt} is a pointer chord"))
        .unwrap()
}

#[test]
fn pointer_chords_parse_with_the_modifiers_of_key_chords() {
    let left = chord("Super+MouseLeft");
    assert!(left.logo && !left.ctrl && !left.alt && !left.shift);
    assert_eq!(left.button, BTN_LEFT);
    assert_eq!(
        chord("super+mouseright"),
        chord("Logo+MOUSERIGHT"),
        "any case, any alias"
    );
    assert_eq!(chord("super+mouseright").button, BTN_RIGHT);
    let back = chord("Ctrl+Alt+MouseBack");
    assert!(back.ctrl && back.alt && !back.logo);
    assert_eq!(back.button, 0x113);
    assert_eq!(chord("Shift+MouseForward").button, 0x114);
    assert_eq!(chord("Mod4+MouseMiddle").button, 0x112);
    assert_eq!(
        chord("shift+alt+super+mouseleft").describe(),
        "Super+Alt+Shift+MouseLeft"
    );

    // Key chords are not pointer chords.
    for key in ["Super+Return", "Super+M", "Super++", "+", "Print", "Super+Mouse"] {
        assert!(parse_pointer_chord(key).is_none(), "{key}");
        assert!(!is_pointer_chord(key), "{key}");
    }
    assert!(is_pointer_chord("MouseLeft"), "a pointer chord, if a wrong one");

    // A bare button, and a modifier that is not one.
    let bare = parse_pointer_chord("MouseLeft").unwrap().unwrap_err();
    assert!(bare.contains("at least one modifier"), "{bare}");
    assert!(parse_pointer_chord("Hyper+MouseLeft").unwrap().is_err());
    assert!(parse_pointer_chord("Caps+MouseLeft").unwrap().is_err());
}

#[test]
fn a_chord_matches_its_modifiers_exactly() {
    let move_chord = chord("Super+MouseLeft");
    let held = |logo, shift| ModifiersState {
        logo,
        shift,
        caps_lock: true,
        ..ModifiersState::default()
    };
    assert!(move_chord.matches(&held(true, false), BTN_LEFT), "Caps Lock is ignored");
    assert!(!move_chord.matches(&held(true, false), BTN_RIGHT));
    assert!(
        !move_chord.matches(&held(true, true), BTN_LEFT),
        "Shift is not held in the chord"
    );
    assert!(!move_chord.matches(&held(false, false), BTN_LEFT), "a plain click");
}

#[test]
fn pointer_bind_mistakes_are_errors_with_their_line_and_column() {
    // A bare button: the chord is to blame.
    let err = parse("[binds]\n\"MouseLeft\" = \"move-window-interactive\"\n").unwrap_err();
    assert!(
        err.starts_with("line 2, column 1:") && err.contains("modifier"),
        "{err}"
    );
    // A key action on a pointer chord: the value is.
    let err = parse("[general]\n\n[binds]\n\"Super+MouseLeft\" = \"exit\"\n").unwrap_err();
    assert!(
        err.starts_with("line 4, column 21:") && err.contains("mouse button"),
        "{err}"
    );
    let err =
        parse("[binds]\n\"Super+Q\" = \"close-window\"\n\"Alt+MouseMiddle\" = { spawn = \"kitty\" }\n").unwrap_err();
    assert!(err.starts_with("line 3, column 21:"), "{err}");
    // Flags do not apply to buttons.
    let err = parse("[binds]\n\"Super+MouseLeft\" = { move-window-interactive = {}, repeat = true }\n").unwrap_err();
    assert!(err.starts_with("line 2, column 21:") && err.contains("repeat"), "{err}");
    // A pointer action on a key chord.
    let err = parse("[binds]\n\"Super+M\" = \"resize-window-interactive\"\n").unwrap_err();
    assert!(
        err.starts_with("line 2, column 13:") && err.contains("mouse buttons only"),
        "{err}"
    );
    // An unknown modifier on a button.
    let err = parse("[binds]\n\"Hyper+MouseLeft\" = \"move-window-interactive\"\n").unwrap_err();
    assert!(err.starts_with("line 2, column 1:") && err.contains("Hyper"), "{err}");

    // What is right parses, "none" included.
    let config = parse(
        "[binds]\n\"Super+MouseLeft\" = \"none\"\n\"Ctrl+Alt+MouseMiddle\" = \"resize-window-interactive\"\n\
         \"Super+Shift+E\" = \"exit\"\n",
    )
    .unwrap();
    assert_eq!(config.binds["Super+MouseLeft"], BindValue::Unbind);
}

/// The usual pair: `Super` + left drag moves, `Super` + right drag resizes.
fn super_drag() -> Config {
    parse(
        "[binds]\n\"Super+MouseLeft\" = \"move-window-interactive\"\n\
         \"Super+MouseRight\" = \"resize-window-interactive\"\n",
    )
    .unwrap()
}

#[test]
fn binds_merge_over_the_two_defaults_chord_by_chord() {
    let describe = |binds: Vec<PointerBind>| -> Vec<(String, &'static str, BindOrigin)> {
        binds
            .into_iter()
            .map(|bind| (bind.chord.describe(), bind.action.name(), bind.origin))
            .collect()
    };
    // Skarn's two by default; the same table written out is the config's.
    assert_eq!(
        describe(compile_pointer_binds(&Config::default())),
        [
            ("Super+MouseLeft".to_owned(), "move-window-interactive", BindOrigin::Default),
            ("Super+MouseRight".to_owned(), "resize-window-interactive", BindOrigin::Default),
        ]
    );
    assert_eq!(
        describe(compile_pointer_binds(&super_drag())),
        [
            ("Super+MouseLeft".to_owned(), "move-window-interactive", BindOrigin::Config),
            ("Super+MouseRight".to_owned(), "resize-window-interactive", BindOrigin::Config),
        ]
    );
    // However a chord is spelt it is one chord, and "none" binds nothing.
    let config = parse(
        "[binds]\n\"super+mouseleft\" = \"resize-window-interactive\"\n\"Super+MouseRight\" = \"none\"\n\
         \"Alt+MouseLeft\" = \"move-window-interactive\"\n",
    )
    .unwrap();
    let mut described = describe(compile_pointer_binds(&config));
    described.sort_by(|a, b| a.0.cmp(&b.0));
    assert_eq!(
        described,
        [
            ("Alt+MouseLeft".to_owned(), "move-window-interactive", BindOrigin::Config),
            ("Super+MouseLeft".to_owned(), "resize-window-interactive", BindOrigin::Config),
        ]
    );
    // Without the defaults only the table binds buttons.
    let config = parse("[general]\ndefault_binds = false\n").unwrap();
    assert!(compile_pointer_binds(&config).is_empty());
    let config =
        parse("[general]\ndefault_binds = false\n\n[binds]\n\"Super+MouseMiddle\" = \"move-window-interactive\"\n")
            .unwrap();
    assert_eq!(
        describe(compile_pointer_binds(&config)),
        [(
            "Super+MouseMiddle".to_owned(),
            "move-window-interactive",
            BindOrigin::Config
        )]
    );
    // Key binds never see a pointer chord.
    assert!(crate::config::compile_binds(&Config::without_panel())
        .iter()
        .all(|bind| !bind.action.pointer_only()));
}

#[test]
fn a_resize_drags_the_edges_of_the_quarter_the_pointer_is_in() {
    let frame = Rectangle::new((100, 50).into(), (400, 200).into());
    let at = |x: f64, y: f64| quarter_edges(frame, Point::from((x, y)));
    assert_eq!(at(110.0, 60.0), ResizeEdge::TOP_LEFT);
    assert_eq!(at(490.0, 60.0), ResizeEdge::TOP_RIGHT);
    assert_eq!(at(110.0, 240.0), ResizeEdge::BOTTOM_LEFT);
    assert_eq!(at(490.0, 240.0), ResizeEdge::BOTTOM_RIGHT);
    // The centre belongs to the bottom-right quarter; just before it, to the top-left one.
    assert_eq!(at(300.0, 150.0), ResizeEdge::BOTTOM_RIGHT);
    assert_eq!(at(299.5, 149.5), ResizeEdge::TOP_LEFT);
}

#[test]
fn the_example_config_documents_focus_follows_mouse_off() {
    assert!(!Config::without_panel().input.focus_follows_mouse, "click to focus");
    let example = parse(include_str!("../../config.example.toml")).unwrap();
    assert!(!example.input.focus_follows_mouse);
    assert!(
        parse("[input]\nfocus_follows_mouse = true\n")
            .unwrap()
            .input
            .focus_follows_mouse
    );
    assert!(parse("[input]\nfocus_follows_mouse = 1\n").is_err());
}

/*
 * On a whole compositor
 */

/// A compositor with one 1920×1080 output and a client with one 300×200 window at (400, 300),
/// or `None` without a render node.
fn one_window() -> Option<(Harness, App, Window)> {
    let (harness, app, window, _) = one_window_and_toplevel()?;
    Some((harness, app, window))
}

/// [`one_window`] and the client's side of the window.
fn one_window_and_toplevel() -> Option<(Harness, App, Window, Toplevel)> {
    let mut harness = Harness::new()?;
    harness.add_output("A", (1920, 1080), (0, 0));
    let mut app = harness.connect();
    let toplevel = app.window(&mut harness, 300, 200);
    let window = place_last(&mut harness, &mut app, (400, 300));
    app.events();
    Some((harness, app, window, toplevel))
}

/// A 300×200 window of `app`, placed at `location` (on top, focused).
fn new_window(harness: &mut Harness, app: &mut App, location: (i32, i32)) -> Window {
    app.window(harness, 300, 200);
    place_last(harness, app, location)
}

/// Places the window mapped last at `location`.
fn place_last(harness: &mut Harness, app: &mut App, location: (i32, i32)) -> Window {
    let window = harness
        .state
        .space
        .elements()
        .last()
        .cloned()
        .expect("the window is mapped");
    harness.state.map_window(&window, location.into(), false);
    app.sync(harness);
    window
}

fn geometry(harness: &Harness, window: &Window) -> Rectangle<i32, Logical> {
    harness.state.space.element_geometry(window).expect("in the space")
}

fn at(harness: &mut Harness, x: f64, y: f64, time: u32) {
    harness
        .state
        .pointer_motion_to(Point::from((x, y)), time, InputSource::Physical);
}

fn button(harness: &mut Harness, code: u32, state: ButtonState, time: u32, source: InputSource) {
    harness.state.pointer_button(code, state, time, source);
}

fn buttons(events: &[String]) -> Vec<&String> {
    events
        .iter()
        .filter(|event| event.starts_with("pointer.button"))
        .collect()
}

#[test]
fn super_left_drag_moves_the_window_and_the_client_sees_no_button() {
    let Some((mut harness, mut app, window)) = one_window() else {
        return;
    };
    let start = geometry(&harness, &window);
    // The pointer in the middle of the window; Super held.
    at(&mut harness, 550.0, 400.0, 1);
    harness.key(KEY_SUPER_L, KeyState::Pressed, InputSource::Physical, true);
    button(&mut harness, BTN_LEFT, ButtonState::Pressed, 2, InputSource::Physical);
    assert_eq!(harness.state.interactive, Some(Interactive::Move(window.clone())));
    assert!(harness.state.focused_window().is_some_and(|focused| focused == window));
    // A drag of (120, 80), then the release.
    at(&mut harness, 610.0, 440.0, 3);
    at(&mut harness, 670.0, 480.0, 4);
    button(&mut harness, BTN_LEFT, ButtonState::Released, 5, InputSource::Physical);
    harness.key(KEY_SUPER_L, KeyState::Released, InputSource::Physical, true);
    assert_eq!(harness.state.interactive, None, "the release ended the grab");
    assert!(!harness.state.pointer.is_grabbed());
    let moved = geometry(&harness, &window);
    assert_eq!(moved.loc, start.loc + Point::from((120, 80)), "{start:?} → {moved:?}");
    assert_eq!(moved.size, start.size);
    app.sync(&mut harness);
    let events = app.events();
    assert!(buttons(&events).is_empty(), "the client saw a button: {events:?}");

    // Without Super the same press is the client's click and moves nothing.
    button(&mut harness, BTN_LEFT, ButtonState::Pressed, 6, InputSource::Physical);
    at(&mut harness, 700.0, 500.0, 7);
    button(&mut harness, BTN_LEFT, ButtonState::Released, 8, InputSource::Physical);
    assert_eq!(geometry(&harness, &window), moved);
    app.sync(&mut harness);
    let events = app.events();
    assert_eq!(buttons(&events).len(), 2, "{events:?}");
}

#[test]
fn a_super_click_without_a_drag_moves_nothing() {
    let Some((mut harness, mut app, window)) = one_window() else {
        return;
    };
    let start = geometry(&harness, &window);
    at(&mut harness, 550.0, 400.0, 1);
    harness.key(KEY_SUPER_L, KeyState::Pressed, InputSource::Physical, true);
    button(&mut harness, BTN_LEFT, ButtonState::Pressed, 2, InputSource::Physical);
    // Within the drag threshold.
    at(&mut harness, 552.0, 401.0, 3);
    button(&mut harness, BTN_LEFT, ButtonState::Released, 4, InputSource::Physical);
    assert_eq!(geometry(&harness, &window), start);
    app.sync(&mut harness);
    assert!(buttons(&app.events()).is_empty());
}

#[test]
fn super_right_drag_resizes_from_the_nearest_corner_until_the_right_button_comes_up() {
    let Some((mut harness, mut app, window)) = one_window() else {
        return;
    };
    let start = geometry(&harness, &window);
    // Near the bottom-right corner.
    let corner = (
        f64::from(start.loc.x + start.size.w - 20),
        f64::from(start.loc.y + start.size.h - 20),
    );
    at(&mut harness, corner.0, corner.1, 1);
    harness.key(KEY_SUPER_L, KeyState::Pressed, InputSource::Physical, true);
    button(&mut harness, BTN_RIGHT, ButtonState::Pressed, 2, InputSource::Physical);
    assert_eq!(harness.state.interactive, Some(Interactive::Resize(window.clone())));
    at(&mut harness, corner.0 + 50.0, corner.1 + 30.0, 3);
    assert_eq!(
        harness.state.interactive,
        Some(Interactive::Resize(window.clone())),
        "the right button is still down"
    );
    let pending = window.toplevel().unwrap().with_pending_state(|state| state.size);
    assert_eq!(
        pending,
        Some((start.size.w + 50, start.size.h + 30).into()),
        "grown to the bottom right"
    );
    button(&mut harness, BTN_RIGHT, ButtonState::Released, 4, InputSource::Physical);
    harness.key(KEY_SUPER_L, KeyState::Released, InputSource::Physical, true);
    assert_eq!(harness.state.interactive, None);
    assert_eq!(geometry(&harness, &window).loc, start.loc, "the top-left corner stayed");
    app.sync(&mut harness);
    assert!(buttons(&app.events()).is_empty());
}

#[test]
fn a_maximized_window_is_not_resized_and_gets_the_click() {
    let Some((mut harness, mut app, window, toplevel)) = one_window_and_toplevel() else {
        return;
    };
    harness.state.maximize_window(&window);
    app.sync(&mut harness);
    // The configure is acknowledged; a commit makes it the window's state.
    toplevel.surface.commit();
    app.sync(&mut harness);
    assert!(win::is_maximized(&window));
    // The client keeps its size (it draws no new buffer), wherever the window now is.
    let maximized = geometry(&harness, &window);
    let centre = (
        maximized.loc.x + maximized.size.w / 2,
        maximized.loc.y + maximized.size.h / 2,
    );
    at(&mut harness, f64::from(centre.0), f64::from(centre.1), 1);
    harness.key(KEY_SUPER_L, KeyState::Pressed, InputSource::Physical, true);
    button(&mut harness, BTN_RIGHT, ButtonState::Pressed, 2, InputSource::Physical);
    assert_eq!(harness.state.interactive, None);
    button(&mut harness, BTN_RIGHT, ButtonState::Released, 3, InputSource::Physical);
    app.sync(&mut harness);
    assert_eq!(buttons(&app.events()).len(), 2, "the press went to the client as usual");
}

#[test]
fn an_ipc_press_a_dialog_and_the_lock_keep_the_binds_off() {
    let Some((mut harness, mut app, window)) = one_window() else {
        return;
    };
    let start = geometry(&harness, &window);
    at(&mut harness, 550.0, 400.0, 1);
    harness.key(KEY_SUPER_L, KeyState::Pressed, InputSource::Physical, true);

    // An IPC `pointer-button` (synthetic) with Super held is a click, never a bind.
    button(
        &mut harness,
        BTN_LEFT,
        ButtonState::Pressed,
        2,
        InputSource::Synthetic(1),
    );
    assert_eq!(harness.state.interactive, None);
    at(&mut harness, 650.0, 450.0, 3);
    button(
        &mut harness,
        BTN_LEFT,
        ButtonState::Released,
        4,
        InputSource::Synthetic(1),
    );
    assert_eq!(geometry(&harness, &window), start);
    app.sync(&mut harness);
    assert_eq!(buttons(&app.events()).len(), 2, "the client got the IPC's click");
    at(&mut harness, 550.0, 400.0, 5);

    // One of Skarn's dialogs holds the pointer.
    let owner = ModalOwner::ColorPicker(smithay::reexports::wayland_server::backend::ObjectId::null());
    harness
        .state
        .ui_open(Modal::new(ColorPicker::new(None)), owner.clone(), None);
    assert!(harness.state.ui.is_modal());
    assert!(!harness.state.pointer_bind_press(BTN_LEFT, ButtonState::Pressed, 6));
    assert_eq!(harness.state.interactive, None);
    harness.state.ui.remove_owner(owner);
    harness.state.ui_apply();
    assert!(!harness.state.ui.is_modal());

    // The session is locked.
    let mut locker = Side::connect(&mut harness);
    locker.lock(&mut harness);
    assert!(harness.state.is_locked());
    button(&mut harness, BTN_LEFT, ButtonState::Pressed, 7, InputSource::Physical);
    assert_eq!(harness.state.interactive, None);
    at(&mut harness, 650.0, 450.0, 8);
    button(&mut harness, BTN_LEFT, ButtonState::Released, 9, InputSource::Physical);
    assert_eq!(geometry(&harness, &window), start, "nothing moves while locked");
}

#[test]
fn focus_follows_mouse_focuses_without_raising_and_never_a_layer_surface() {
    let Some(mut harness) = Harness::new() else {
        return;
    };
    harness.add_output("A", (1920, 1080), (0, 0));
    harness.state.config.input.focus_follows_mouse = true;
    let mut app = harness.connect();
    let lower = new_window(&mut harness, &mut app, (100, 200));
    let upper = new_window(&mut harness, &mut app, (300, 300));
    let mut bar = Side::connect(&mut harness);
    bar.layer_bar(&mut harness, 40);
    let stack = |harness: &Harness| -> Vec<Window> { harness.state.space.elements().cloned().collect() };
    let order = stack(&harness);
    assert_eq!(order, [lower.clone(), upper.clone()]);
    let focused = |harness: &Harness| harness.state.focused_window();
    // The upper one was the last mapped; focus it for sure.
    at(&mut harness, 1500.0, 900.0, 1);
    harness
        .state
        .focus_window(&upper, smithay::utils::SERIAL_COUNTER.next_serial());
    assert_eq!(focused(&harness), Some(upper.clone()));

    // Onto the part of the lower window the upper one does not cover.
    at(&mut harness, 150.0, 250.0, 2);
    assert_eq!(focused(&harness), Some(lower.clone()), "the focus followed the pointer");
    assert_eq!(stack(&harness), order, "without raising");
    // Onto the background: the focus stays.
    at(&mut harness, 1500.0, 900.0, 3);
    assert_eq!(focused(&harness), Some(lower.clone()));
    // Onto the upper window, then onto the bar: the bar never takes it.
    at(&mut harness, 500.0, 450.0, 4);
    assert_eq!(focused(&harness), Some(upper.clone()));
    at(&mut harness, 150.0, 20.0, 5);
    assert!(
        harness
            .state
            .layer_for_surface(&harness.state.pointer.current_focus().expect("the bar has the pointer"))
            .is_some(),
        "the pointer is over the bar"
    );
    assert_eq!(focused(&harness), Some(upper.clone()));
    assert_eq!(stack(&harness), order);

    // While a button is held nothing follows.
    at(&mut harness, 500.0, 450.0, 6);
    button(&mut harness, BTN_LEFT, ButtonState::Pressed, 7, InputSource::Physical);
    at(&mut harness, 150.0, 250.0, 8);
    assert_eq!(focused(&harness), Some(upper.clone()));
    button(&mut harness, BTN_LEFT, ButtonState::Released, 9, InputSource::Physical);

    // Off (the default): motion changes nothing.
    harness.state.config.input.focus_follows_mouse = false;
    at(&mut harness, 500.0, 450.0, 10);
    at(&mut harness, 150.0, 250.0, 11);
    assert_eq!(focused(&harness), Some(upper.clone()));
    assert_eq!(stack(&harness), order);
}

/*
 * A second client: a panel and a locker
 */

#[derive(Default)]
struct SideSeen {
    globals: Vec<(u32, String, u32)>,
    syncs: usize,
    /// Set up once the globals are bound, for the layer surface's buffer.
    shm: Option<WlShm>,
    configured: bool,
}

/// A client with a layer surface (a panel) or a session lock.
struct Side {
    conn: Connection,
    queue: EventQueue<SideSeen>,
    qh: QueueHandle<SideSeen>,
    registry: WlRegistry,
    seen: SideSeen,
    /// What must live as long as the client does.
    keep: Vec<Box<dyn std::any::Any>>,
}

impl Side {
    fn connect(harness: &mut Harness) -> Side {
        let (server, client) = UnixStream::pair().expect("a socket pair");
        harness.state.accept_client(server, ClientRole::Regular);
        let conn = Connection::from_socket(client).expect("client connection");
        let queue = conn.new_event_queue();
        let qh = queue.handle();
        let registry = conn.display().get_registry(&qh, ());
        let mut side = Side {
            conn,
            queue,
            qh,
            registry,
            seen: SideSeen::default(),
            keep: Vec::new(),
        };
        side.sync(harness);
        let shm: WlShm = side.bind("wl_shm", 1);
        side.seen.shm = Some(shm);
        side
    }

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

    fn bind<I: wayland_client::Proxy + 'static>(&self, interface: &str, version: u32) -> I
    where
        SideSeen: wayland_client::Dispatch<I, ()>,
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

    /// A panel `height` high along the top of the output, on the top layer, drawn.
    fn layer_bar(&mut self, harness: &mut Harness, height: u32) {
        let compositor: WlCompositor = self.bind("wl_compositor", 4);
        let shell: ZwlrLayerShellV1 = self.bind("zwlr_layer_shell_v1", 4);
        let surface = compositor.create_surface(&self.qh, ());
        let layer = shell.get_layer_surface(
            &surface,
            None,
            zwlr_layer_shell_v1::Layer::Top,
            "bar".into(),
            &self.qh,
            (),
        );
        let anchor = zwlr_layer_surface_v1::Anchor::Top
            | zwlr_layer_surface_v1::Anchor::Left
            | zwlr_layer_surface_v1::Anchor::Right;
        layer.set_anchor(anchor);
        layer.set_size(0, height);
        surface.commit();
        self.sync(harness);
        assert!(self.seen.configured, "the bar was configured");
        let (width, height) = (1920, height as i32);
        let fd = rustix::fs::memfd_create("skarn-test-shm", rustix::fs::MemfdFlags::CLOEXEC).unwrap();
        rustix::fs::ftruncate(&fd, (width * height * 4) as u64).unwrap();
        let shm = self.seen.shm.as_ref().unwrap();
        let pool = shm.create_pool(fd.as_fd(), width * height * 4, &self.qh, ());
        let buffer = pool.create_buffer(0, width, height, width * 4, wl_shm::Format::Argb8888, &self.qh, ());
        pool.destroy();
        surface.attach(Some(&buffer), 0, 0);
        surface.damage_buffer(0, 0, width, height);
        surface.commit();
        self.sync(harness);
        self.sync(harness);
        self.keep.push(Box::new((surface, layer, buffer, shell, compositor)));
    }

    /// Locks the session (it stays blanked and locking: no lock surface is ever made).
    fn lock(&mut self, harness: &mut Harness) {
        let manager: ExtSessionLockManagerV1 = self.bind("ext_session_lock_manager_v1", 1);
        let lock = manager.lock(&self.qh, ());
        self.sync(harness);
        self.keep.push(Box::new((manager, lock)));
    }
}

impl wayland_client::Dispatch<WlRegistry, ()> for SideSeen {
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

impl wayland_client::Dispatch<WlCallback, ()> for SideSeen {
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

impl wayland_client::Dispatch<ZwlrLayerSurfaceV1, ()> for SideSeen {
    fn event(
        seen: &mut Self,
        layer: &ZwlrLayerSurfaceV1,
        event: zwlr_layer_surface_v1::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        if let zwlr_layer_surface_v1::Event::Configure { serial, .. } = event {
            layer.ack_configure(serial);
            seen.configured = true;
        }
    }
}

delegate_noop!(SideSeen: WlCompositor);
delegate_noop!(SideSeen: ignore WlSurface);
delegate_noop!(SideSeen: ignore WlShm);
delegate_noop!(SideSeen: WlShmPool);
delegate_noop!(SideSeen: ignore WlBuffer);
delegate_noop!(SideSeen: ZwlrLayerShellV1);
delegate_noop!(SideSeen: ExtSessionLockManagerV1);
delegate_noop!(SideSeen: ignore ExtSessionLockV1);

/// The size the window was last asked to take (its pending configure).
fn asked_size(window: &Window) -> Option<smithay::utils::Size<i32, Logical>> {
    window.toplevel().and_then(|toplevel| toplevel.with_pending_state(|state| state.size))
}

#[test]
fn a_drag_to_the_left_edge_snaps_to_the_left_half_and_a_drag_away_restores_it() {
    use crate::snap::SnapZone;
    let Some((mut harness, mut app, window)) = one_window() else {
        return;
    };
    let start = geometry(&harness, &window);
    at(&mut harness, 550.0, 400.0, 1);
    harness.key(KEY_SUPER_L, KeyState::Pressed, InputSource::Physical, true);
    button(&mut harness, BTN_LEFT, ButtonState::Pressed, 2, InputSource::Physical);
    at(&mut harness, 300.0, 450.0, 3);
    assert!(harness.state.snap.active.is_none(), "away from the edges nothing shows");
    // The move's cursor while it runs.
    assert_eq!(
        harness.state.cursor_status,
        smithay::input::pointer::CursorImageStatus::Named(smithay::input::pointer::CursorIcon::Move)
    );
    // At the left edge (an outer one): the zone and its ghost show at once.
    at(&mut harness, 0.0, 540.0, 4);
    let active = harness.state.snap.active.clone().expect("the left zone shows");
    assert_eq!(active.zone, SnapZone::Left);
    assert_eq!(active.rect, Rectangle::new((0, 0).into(), (960, 1080).into()));
    assert!(harness.state.snap.ghost.as_ref().is_some_and(|ghost| !ghost.leaving));
    // Drawn, once grown: an outline ring with a rounded hole, the fill inside its inner curve.
    let later = harness.state.snap.ghost.as_ref().unwrap().start + std::time::Duration::from_secs(1);
    let (beneath, elements) = harness
        .state
        .snap
        .ghost_elements(
            "A",
            Point::from((0, 0)),
            smithay::utils::Scale::from(1.0),
            later,
            crate::decor::Rgba::rgb(0x3d, 0xae, 0xe9),
            6.0,
            &crate::color::OutputColorState::SDR,
        )
        .expect("the ghost is drawn");
    assert_eq!(beneath, window);
    let crate::backend::render_elements::SkarnRenderElement::Shadow(ring) = &elements[0] else {
        panic!("the outline is a ring: {:?}", elements[0]);
    };
    let ring = ring.inner().shadow();
    let (hole, hole_radius) = ring.hole.expect("the ring has a hole");
    assert_eq!(ring.radii, [10.0; 4], "the ghost's corner, a little rounder than a window's");
    assert_eq!(hole_radius, 8.0, "the inside rounded as the outline's inner edge");
    assert_eq!(hole.loc - ring.rect.loc, Point::from((2, 2)));
    assert!(matches!(elements[1], crate::backend::render_elements::SkarnRenderElement::Solid(_)));
    // Trembling a little stays in it.
    at(&mut harness, 20.0, 545.0, 5);
    assert_eq!(harness.state.snap.active.as_ref().map(|active| active.zone), Some(SnapZone::Left));
    // Let go: the left half.
    at(&mut harness, 0.0, 540.0, 6);
    button(&mut harness, BTN_LEFT, ButtonState::Released, 7, InputSource::Physical);
    harness.key(KEY_SUPER_L, KeyState::Released, InputSource::Physical, true);
    assert_eq!(crate::shell::snapped_zone(&window), Some(SnapZone::Left));
    assert_eq!(harness.state.grab_cursor, None, "the move's cursor goes with it");
    assert_eq!(geometry(&harness, &window).loc, Point::from((0, 0)));
    assert_eq!(asked_size(&window), Some((960, 1080).into()));
    assert!(harness.state.snap.active.is_none());
    assert!(harness.state.snap.ghost.as_ref().is_some_and(|ghost| ghost.leaving), "the ghost fades");
    app.sync(&mut harness);

    // Dragged away, it gets its size back (the client still draws its old size at the corner).
    at(&mut harness, 150.0, 100.0, 8);
    harness.key(KEY_SUPER_L, KeyState::Pressed, InputSource::Physical, true);
    button(&mut harness, BTN_LEFT, ButtonState::Pressed, 9, InputSource::Physical);
    at(&mut harness, 600.0, 500.0, 10);
    button(&mut harness, BTN_LEFT, ButtonState::Released, 11, InputSource::Physical);
    assert!(harness.state.snap.active.is_none(), "the middle of the output is no zone");
    harness.key(KEY_SUPER_L, KeyState::Released, InputSource::Physical, true);
    assert_eq!(crate::shell::snapped_zone(&window), None);
    assert_eq!(asked_size(&window), Some(start.size));
}

#[test]
fn a_shared_edge_snaps_only_after_a_rest_and_never_on_the_way_across() {
    use crate::snap::SnapZone;
    let Some((mut harness, _app, window)) = one_window() else {
        return;
    };
    harness.add_output("B", (1920, 1080), (1920, 0));
    harness.state.config.snap.shared_edge_delay_ms = 30;
    at(&mut harness, 550.0, 400.0, 1);
    harness.key(KEY_SUPER_L, KeyState::Pressed, InputSource::Physical, true);
    button(&mut harness, BTN_LEFT, ButtonState::Pressed, 2, InputSource::Physical);
    // On the way to B: past the shared edge without a stop, nothing shows.
    at(&mut harness, 1917.0, 500.0, 3);
    assert!(harness.state.snap.active.is_none(), "a shared edge waits");
    assert!(harness.state.snap.pending.is_some());
    at(&mut harness, 2400.0, 500.0, 4);
    assert!(harness.state.snap.active.is_none());
    assert!(harness.state.snap.pending.is_none(), "leaving the edge stops the wait");
    std::thread::sleep(std::time::Duration::from_millis(50));
    harness.dispatch();
    assert!(harness.state.snap.active.is_none(), "the wait never ends in a zone");

    // Resting at it: after the wait, A's right half.
    at(&mut harness, 1917.0, 500.0, 5);
    std::thread::sleep(std::time::Duration::from_millis(50));
    harness.dispatch();
    let active = harness.state.snap.active.clone().expect("the zone shows after the rest");
    assert_eq!((active.zone, active.output.as_str()), (SnapZone::Right, "A"));
    // B's outer right edge snaps at once.
    at(&mut harness, 3839.0, 500.0, 6);
    let active = harness.state.snap.active.clone().expect("an outer edge shows at once");
    assert_eq!((active.zone, active.output.as_str()), (SnapZone::Right, "B"));
    button(&mut harness, BTN_LEFT, ButtonState::Released, 7, InputSource::Physical);
    harness.key(KEY_SUPER_L, KeyState::Released, InputSource::Physical, true);
    assert_eq!(geometry(&harness, &window).loc, Point::from((1920 + 960, 0)));
}

#[test]
fn the_arrow_keys_snap_and_walk_between_outputs() {
    use crate::snap::SnapZone;
    use skarn_ipc::action::SnapTarget;
    let Some((mut harness, mut app, window)) = one_window() else {
        return;
    };
    harness.add_output("B", (1920, 1080), (1920, 0));
    let start = geometry(&harness, &window);
    harness.state.snap_window_to(&window, SnapTarget::Right);
    assert_eq!(crate::shell::snapped_zone(&window), Some(SnapZone::Right));
    assert_eq!(geometry(&harness, &window).loc, Point::from((960, 0)));
    // Right again: B's left half.
    harness.state.snap_window_to(&window, SnapTarget::Right);
    assert_eq!(geometry(&harness, &window).loc, Point::from((1920, 0)));
    assert_eq!(crate::shell::snapped_zone(&window), Some(SnapZone::Left));
    // Up: its top quarter; Down: the half again; Left from the left half on B: A's right half.
    harness.state.snap_window_to(&window, SnapTarget::Up);
    assert_eq!(crate::shell::snapped_zone(&window), Some(SnapZone::TopLeft));
    assert_eq!(asked_size(&window), Some((960, 540).into()));
    harness.state.snap_window_to(&window, SnapTarget::Down);
    assert_eq!(crate::shell::snapped_zone(&window), Some(SnapZone::Left));
    // Right from the left half: back to where it was.
    harness.state.snap_window_to(&window, SnapTarget::Right);
    assert_eq!(crate::shell::snapped_zone(&window), None);
    assert_eq!(asked_size(&window), Some(start.size));
    // Up maximizes, down restores.
    harness.state.snap_window_to(&window, SnapTarget::Up);
    assert!(crate::window::is_maximized_pending(&window));
    app.sync(&mut harness);
    harness.state.snap_window_to(&window, SnapTarget::Down);
    assert!(!crate::window::is_maximized_pending(&window));
}
