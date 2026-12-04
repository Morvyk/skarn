//! Tests of the drawing tablets.

use smithay::{
    backend::input::{ButtonState, TabletToolCapabilities, TabletToolDescriptor, TabletToolType},
    desktop::Window,
    input::tablet::{tool::AxisFrame, TabletDescriptor},
    reexports::wayland_server::Resource,
    utils::{Logical, Point},
};
use wayland_client::Proxy;

use super::{pointer_button_of, BTN_LEFT, BTN_MIDDLE, BTN_RIGHT, BTN_SIDE, BTN_STYLUS, BTN_STYLUS2, BTN_STYLUS3};
use crate::input::{
    seat_tests::{App, Harness, Toplevel, Watchdog},
    InputSource,
};

fn point(x: f64, y: f64) -> Point<f64, Logical> {
    Point::from((x, y))
}

fn tablet() -> TabletDescriptor {
    TabletDescriptor {
        name: "Test Tablet".into(),
        usb_id: None,
        syspath: None,
    }
}

fn pen() -> TabletToolDescriptor {
    TabletToolDescriptor {
        tool_type: TabletToolType::Pen,
        hardware_serial: 7,
        hardware_id_wacom: 0,
        capabilities: TabletToolCapabilities::PRESSURE | TabletToolCapabilities::TILT,
    }
}

/// The client's events that begin with one of `prefixes`, since the last call.
fn events(app: &mut App, harness: &mut Harness, prefixes: &[&str]) -> Vec<String> {
    app.sync(harness);
    app.events()
        .into_iter()
        .filter(|event| prefixes.iter().any(|prefix| event.starts_with(prefix)))
        .collect()
}

/// A 300 × 200 window of `app` put at `at`, with its centre and the origin of its surface.
fn window_at(harness: &mut Harness, app: &mut App, at: (i32, i32)) -> (Toplevel, Window, Point<f64, Logical>, Point<f64, Logical>) {
    let toplevel = app.window(harness, 300, 200);
    let mapped = harness
        .state
        .space
        .elements()
        .last()
        .cloned()
        .expect("the window is mapped");
    harness.state.map_window(&mapped, at.into(), false);
    let geometry = harness.state.space.element_geometry(&mapped).expect("it is in the space");
    let centre = point(
        f64::from(geometry.loc.x + geometry.size.w / 2),
        f64::from(geometry.loc.y + geometry.size.h / 2),
    );
    let (under, origin) = harness.state.surface_under(centre).expect("a surface at the centre");
    assert_eq!(under.id().protocol_id(), toplevel.surface.id().protocol_id());
    (toplevel, mapped, centre, origin)
}

#[test]
fn a_pens_buttons_as_the_pointers() {
    assert_eq!(pointer_button_of(BTN_STYLUS), BTN_RIGHT);
    assert_eq!(pointer_button_of(BTN_STYLUS2), BTN_MIDDLE);
    assert_eq!(pointer_button_of(BTN_STYLUS3), BTN_SIDE);
    // A tablet's mouse has a mouse's buttons.
    assert_eq!(pointer_button_of(BTN_LEFT), BTN_LEFT);
    assert_eq!(pointer_button_of(BTN_RIGHT), BTN_RIGHT);
}

#[test]
fn a_pen_is_a_tool_to_a_client_that_takes_tablets_and_the_pointer_to_any_other() {
    let _watchdog = Watchdog::new("a pen");
    let Some(mut harness) = Harness::new() else {
        return;
    };
    harness.add_output("A", (1920, 1080), (0, 0));
    // A painting program, which takes tablets, and a game, which has never heard of them.
    let mut painter = harness.connect();
    let (canvas_toplevel, canvas, on_canvas, canvas_origin) = window_at(&mut harness, &mut painter, (100, 100));
    let mut game = harness.connect();
    let (game_toplevel, game_window, on_game, game_origin) = window_at(&mut harness, &mut game, (800, 100));
    let _tablets = painter.tablets(&mut harness);
    harness.state.pointer_motion_to(point(5.0, 5.0), 1, InputSource::Physical);
    painter.sync(&mut harness);
    game.sync(&mut harness);
    painter.events();
    game.events();

    // The tablet is plugged in, and the pen comes over the canvas.
    harness.state.tablet_added(&tablet());
    let canvas_id = canvas_toplevel.surface.id().protocol_id();
    let local = on_canvas - canvas_origin;
    harness
        .state
        .tablet_proximity_in(&tablet(), &pen(), on_canvas, AxisFrame::new().pressure(0.0), 10);
    assert_eq!(
        events(&mut painter, &mut harness, &["tablet.", "tool.", "pointer."]),
        [
            "tablet.added".to_owned(),
            "tool.added".to_owned(),
            format!("tool.proximity_in {canvas_id}"),
            "tool.pressure 0".to_owned(),
            format!("tool.motion {} {}", local.x, local.y),
            "tool.frame".to_owned(),
        ],
        "the painter has the pen as a pen, and not the pointer with it"
    );
    assert_eq!(harness.pointer(), on_canvas, "the cursor is where the pen is");
    assert!(harness.state.tablet.over_client());
    assert!(harness.state.pointer.current_focus().is_none());

    // The tip goes down: a stroke, with its pressure, and a click that focuses the window.
    harness.state.tablet_tip(&pen(), on_canvas, true, AxisFrame::new().pressure(0.5), 11);
    assert!(harness.state.focused_window().is_some_and(|focused| focused == canvas));
    // The stroke leaves the window, over the game: it is still the painter's.
    harness
        .state
        .tablet_motion(&pen(), on_game, AxisFrame::new().pressure(1.0), 12);
    harness.state.tablet_button(&pen(), BTN_STYLUS, ButtonState::Pressed, 13);
    harness.state.tablet_button(&pen(), BTN_STYLUS, ButtonState::Released, 14);
    harness.state.tablet_tip(&pen(), on_game, false, AxisFrame::new().pressure(0.0), 15);
    let far = on_game - canvas_origin;
    assert_eq!(
        events(&mut painter, &mut harness, &["tool.", "pointer."]),
        [
            format!("tool.motion {} {}", local.x, local.y),
            "tool.pressure 32767".to_owned(),
            "tool.down".to_owned(),
            "tool.frame".to_owned(),
            format!("tool.motion {} {}", far.x, far.y),
            "tool.pressure 65535".to_owned(),
            "tool.frame".to_owned(),
            format!("tool.button {BTN_STYLUS} pressed"),
            "tool.frame".to_owned(),
            format!("tool.button {BTN_STYLUS} released"),
            "tool.frame".to_owned(),
            format!("tool.motion {} {}", far.x, far.y),
            "tool.pressure 0".to_owned(),
            "tool.up".to_owned(),
            // Let go over the game, the pen is the painter's no longer.
            "tool.proximity_out".to_owned(),
            "tool.frame".to_owned(),
        ]
    );
    // The game heard nothing of the stroke; now the pen over it is the pointer, which is all
    // the game knows.
    let game_id = game_toplevel.surface.id().protocol_id();
    let game_local = on_game - game_origin;
    assert_eq!(
        events(&mut game, &mut harness, &["pointer.", "tool."]),
        [format!("pointer.enter {game_id} {} {}", game_local.x, game_local.y)]
    );
    assert!(!harness.state.tablet.over_client());

    // Its tip is the left button, its lower button the right.
    harness.state.tablet_tip(&pen(), on_game, true, AxisFrame::new().pressure(0.4), 21);
    harness.state.tablet_button(&pen(), BTN_STYLUS, ButtonState::Pressed, 22);
    harness.state.tablet_button(&pen(), BTN_STYLUS, ButtonState::Released, 23);
    harness.state.tablet_tip(&pen(), on_game, false, AxisFrame::new().pressure(0.0), 24);
    assert_eq!(
        events(&mut game, &mut harness, &["pointer.", "tool."]),
        [
            format!("pointer.button {BTN_LEFT} pressed"),
            format!("pointer.button {BTN_RIGHT} pressed"),
            format!("pointer.button {BTN_RIGHT} released"),
            format!("pointer.button {BTN_LEFT} released"),
        ]
    );
    assert!(harness.state.focused_window().is_some_and(|focused| focused == game_window));
    assert_eq!(events(&mut painter, &mut harness, &["tool.", "pointer."]), Vec::<String>::new());

    // A press that began as the pointer's stays the pointer's over the canvas: a drag.
    harness.state.tablet_tip(&pen(), on_game, true, AxisFrame::new(), 30);
    harness.state.tablet_motion(&pen(), on_canvas, AxisFrame::new(), 31);
    assert!(!harness.state.tablet.over_client());
    assert_eq!(events(&mut painter, &mut harness, &["tool.", "pointer."]), Vec::<String>::new());
    // Let go over the canvas, the pen is the painter's again at once.
    harness.state.tablet_tip(&pen(), on_canvas, false, AxisFrame::new(), 32);
    assert!(harness.state.tablet.over_client());
    assert_eq!(
        events(&mut painter, &mut harness, &["tool.", "pointer."])[0],
        format!("tool.proximity_in {canvas_id}")
    );
    game.sync(&mut harness);
    game.events();

    // A mouse takes the pointer back, and the painter has it as a pointer.
    harness
        .state
        .pointer_motion_relative(point(1.0, 0.0), point(1.0, 0.0), 40_000, InputSource::Physical);
    assert!(!harness.state.tablet.over_client());
    assert!(events(&mut painter, &mut harness, &["pointer."])[0].starts_with(&format!("pointer.enter {canvas_id}")));

    // The pen goes out of reach with its tip down on the game: the button comes up.
    harness.state.tablet_motion(&pen(), on_game, AxisFrame::new(), 50);
    harness.state.tablet_tip(&pen(), on_game, true, AxisFrame::new(), 51);
    game.sync(&mut harness);
    game.events();
    assert_eq!(
        events(&mut painter, &mut harness, &["tool."]),
        ["tool.proximity_out", "tool.frame"],
        "the pen left the painter for the game"
    );
    harness.state.tablet_proximity_out(&pen(), 52);
    assert_eq!(
        events(&mut game, &mut harness, &["pointer.button"]),
        [format!("pointer.button {BTN_LEFT} released")]
    );
    assert!(!harness.state.pointer.is_grabbed());
    // Out of reach, the pen does nothing.
    harness.state.tablet_motion(&pen(), on_canvas, AxisFrame::new(), 53);
    harness.state.tablet_tip(&pen(), on_canvas, true, AxisFrame::new(), 54);
    assert_eq!(harness.pointer(), on_game);
    assert_eq!(events(&mut painter, &mut harness, &["tool."]), Vec::<String>::new());

    // Unplugged, the tablet is gone for the clients; plugging it in again is no trouble.
    harness.state.tablet_removed(&tablet());
    harness.state.tablet_added(&tablet());
    harness.state.tablet_proximity_in(&tablet(), &pen(), on_canvas, AxisFrame::new(), 60);
    assert!(harness.state.tablet.over_client());
}
