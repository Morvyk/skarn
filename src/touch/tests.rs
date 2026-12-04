//! Tests of the touchscreens.

use smithay::{
    backend::input::TouchSlot,
    desktop::Window,
    input::pointer::CursorImageStatus,
    reexports::wayland_server::Resource,
    utils::{Logical, Point, Rectangle, Transform},
};
use wayland_client::Proxy;

use super::{landing, lay_over, Landing};
use crate::{
    input::{
        seat_tests::{App, Harness, Toplevel, Watchdog},
        InputSource,
    },
    shell::Interactive,
};

const PHYSICAL: InputSource = InputSource::Physical;

fn finger(id: u32) -> TouchSlot {
    TouchSlot::from(Some(id))
}

fn point(x: f64, y: f64) -> Point<f64, Logical> {
    Point::from((x, y))
}

/// The client's events that begin with `prefix`, since the last call.
fn events(app: &mut App, harness: &mut Harness, prefix: &str) -> Vec<String> {
    app.sync(harness);
    app.events()
        .into_iter()
        .filter(|event| event.starts_with(prefix))
        .collect()
}

/// A 300 × 200 window of `app`, with its centre and the origin of its surface.
fn window(harness: &mut Harness, app: &mut App) -> (Toplevel, Window, Point<f64, Logical>, Point<f64, Logical>) {
    let toplevel = app.window(harness, 300, 200);
    let mapped = harness
        .state
        .space
        .elements()
        .last()
        .cloned()
        .expect("the window is mapped");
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
fn a_touchscreen_is_laid_over_its_output_and_turns_with_it() {
    let landscape = Rectangle::new((100, 50).into(), (1920, 1080).into());
    assert_eq!(lay_over((0.0, 0.0), Transform::Normal, landscape), point(100.0, 50.0));
    assert_eq!(lay_over((0.5, 0.5), Transform::Normal, landscape), point(1060.0, 590.0));
    assert_eq!(lay_over((1.0, 1.0), Transform::Normal, landscape), point(2020.0, 1130.0));
    // What is no place on the device is its nearest edge.
    assert_eq!(lay_over((-0.5, 2.0), Transform::Normal, landscape), point(100.0, 1130.0));
    // Turned upside down, corner for corner.
    assert_eq!(lay_over((0.0, 0.0), Transform::_180, landscape), point(2020.0, 1130.0));
    assert_eq!(lay_over((0.25, 0.5), Transform::_180, landscape), point(1540.0, 590.0));

    // The same panel hung on its side shows 1080 × 1920; the glass is still 1920 across its
    // own long edge.
    let portrait = Rectangle::new((0, 0).into(), (1080, 1920).into());
    assert_eq!(lay_over((0.0, 0.0), Transform::_90, portrait), point(1080.0, 0.0));
    assert_eq!(lay_over((1.0, 0.0), Transform::_90, portrait), point(1080.0, 1920.0));
    assert_eq!(lay_over((0.0, 1.0), Transform::_90, portrait), point(0.0, 0.0));
    assert_eq!(lay_over((0.0, 0.0), Transform::_270, portrait), point(0.0, 1920.0));
    assert_eq!(lay_over((1.0, 0.0), Transform::_270, portrait), point(0.0, 0.0));
    assert_eq!(lay_over((0.5, 0.5), Transform::_270, portrait), point(540.0, 960.0));
}

#[test]
fn where_a_finger_lands() {
    // On a window, with the pointer free: the application's.
    assert_eq!(landing(0, false, false, true), Landing::Client);
    // On nothing of a client's: the pointer.
    assert_eq!(landing(0, false, false, false), Landing::Pointer);
    // On a window while a menu or a move holds the pointer: the pointer, which the grab hears.
    assert_eq!(landing(0, false, true, true), Landing::Pointer);
    // A finger that joins an application's fingers is the application's wherever it lands.
    assert_eq!(landing(1, false, false, false), Landing::Client);
    assert_eq!(landing(2, false, true, false), Landing::Client);
    // A pointer has one position: a second finger is nothing.
    assert_eq!(landing(0, true, false, true), Landing::Dropped);
    assert_eq!(landing(0, true, true, false), Landing::Dropped);
}

#[test]
fn the_seat_has_wl_touch_only_with_a_touchscreen() {
    let Some(mut harness) = Harness::new() else {
        return;
    };
    harness.add_output("A", (1920, 1080), (0, 0));
    assert!(harness.state.seat.get_touch().is_none());
    // A finger without a touchscreen is nothing.
    harness.state.touch_down(finger(0), point(10.0, 10.0), 1, PHYSICAL);
    assert_eq!(harness.state.touch.fingers(), 0);

    harness.state.touch_set_present(true);
    assert!(harness.state.seat.get_touch().is_some());
    harness.state.touch_down(finger(0), point(10.0, 10.0), 2, PHYSICAL);
    assert_eq!(harness.state.touch.fingers(), 1);
    assert!(harness.state.pointer.is_grabbed(), "the finger holds the pointer's button");

    // The last touchscreen goes with a finger on it: the finger lets go.
    harness.state.touch_set_present(false);
    assert!(harness.state.seat.get_touch().is_none());
    assert!(!harness.state.pointer.is_grabbed());
    harness.state.touch_up(finger(0), 3, PHYSICAL);
    assert_eq!(harness.state.touch.fingers(), 0);
}

#[test]
fn fingers_on_a_window_are_the_applications_and_fingers_elsewhere_are_the_pointer() {
    let _watchdog = Watchdog::new("fingers");
    let Some(mut harness) = Harness::new() else {
        return;
    };
    harness.add_output("A", (1920, 1080), (0, 0));
    harness.state.touch_set_present(true);
    let mut app = harness.connect();
    let (_toplevel, mapped, centre, origin) = window(&mut harness, &mut app);
    let _touch = app.touch(&mut harness);
    let desktop = point(5.0, 5.0);
    assert!(harness.state.surface_under(desktop).is_none(), "nothing of a client's in the corner");
    // The pointer starts away from the window, and the window without the focus.
    harness.state.pointer_motion_to(desktop, 1, PHYSICAL);
    harness.state.pointer_button(0x110, smithay::backend::input::ButtonState::Pressed, 2, PHYSICAL);
    harness.state.pointer_button(0x110, smithay::backend::input::ButtonState::Released, 3, PHYSICAL);
    assert!(harness.state.focused_window().is_none());
    app.sync(&mut harness);
    app.events();

    // Two fingers: the second, off the window, joins the first.
    harness.state.touch_down(finger(0), centre, 10, PHYSICAL);
    harness.state.touch_down(finger(1), desktop, 11, PHYSICAL);
    harness.state.touch_frame();
    harness.state.touch_motion(finger(0), centre + point(10.0, 5.0), 12, PHYSICAL);
    harness.state.touch_frame();
    // (Nothing happened since: no second frame.)
    harness.state.touch_frame();
    harness.state.touch_up(finger(1), 13, PHYSICAL);
    harness.state.touch_up(finger(0), 14, PHYSICAL);
    harness.state.touch_frame();
    let (local, far) = (centre - origin, desktop - origin);
    app.sync(&mut harness);
    let seen = app.events();
    assert_eq!(
        seen.iter().filter(|event| event.starts_with("touch.")).cloned().collect::<Vec<_>>(),
        [
            format!("touch.down 0 {} {}", local.x, local.y),
            format!("touch.down 1 {} {}", far.x, far.y),
            "touch.frame".to_owned(),
            format!("touch.motion 0 {} {}", local.x + 10.0, local.y + 5.0),
            "touch.frame".to_owned(),
            "touch.up 1".to_owned(),
            "touch.up 0".to_owned(),
            "touch.frame".to_owned(),
        ]
    );
    assert!(
        seen.iter().all(|event| !event.starts_with("pointer.")),
        "the fingers were not the pointer as well: {seen:?}"
    );
    assert!(
        harness.state.focused_window().is_some_and(|focused| focused == mapped),
        "the first finger focused the window as a click does"
    );
    assert_eq!(harness.pointer(), desktop, "the pointer stayed where it was");
    assert_eq!(harness.state.touch.fingers(), 0);

    // No cursor after a finger pointed, until a mouse moves.
    assert_eq!(harness.state.cursor_status, CursorImageStatus::Hidden);
    harness
        .state
        .pointer_motion_relative(point(1.0, 0.0), point(1.0, 0.0), 20_000, PHYSICAL);
    assert_ne!(harness.state.cursor_status, CursorImageStatus::Hidden);

    // A finger on the bare desktop is the pointer with its button down: the click that takes
    // the focus from the window.
    let elsewhere = point(40.0, 900.0);
    harness.state.touch_down(finger(0), elsewhere, 30, PHYSICAL);
    assert_eq!(harness.pointer(), elsewhere);
    assert!(harness.state.pointer.is_grabbed(), "the pointer's button is held");
    assert!(harness.state.focused_window().is_none());
    // A second finger is nothing meanwhile, even on the window.
    harness.state.touch_down(finger(1), centre, 31, PHYSICAL);
    harness.state.touch_motion(finger(1), centre + point(3.0, 3.0), 32, PHYSICAL);
    harness.state.touch_motion(finger(0), elsewhere + point(20.0, -10.0), 33, PHYSICAL);
    assert_eq!(harness.pointer(), elsewhere + point(20.0, -10.0));
    harness.state.touch_up(finger(0), 34, PHYSICAL);
    assert!(!harness.state.pointer.is_grabbed());
    harness.state.touch_up(finger(1), 35, PHYSICAL);
    harness.state.touch_frame();
    assert_eq!(harness.state.touch.fingers(), 0);
    assert_eq!(events(&mut app, &mut harness, "touch."), Vec::<String>::new());
    assert!(harness.state.focused_window().is_none(), "the dropped finger focused nothing");
}

#[test]
fn a_finger_picks_from_a_menu_and_dismisses_it_as_a_click_does() {
    let _watchdog = Watchdog::new("a finger and a menu");
    let Some(mut harness) = Harness::new() else {
        return;
    };
    harness.add_output("A", (1920, 1080), (0, 0));
    harness.state.touch_set_present(true);
    let mut app = harness.connect();
    let (toplevel, _mapped, centre, _origin) = window(&mut harness, &mut app);
    let _touch = app.touch(&mut harness);
    app.events();

    // A tap on the window, which answers it with a menu that grabs.
    harness.state.touch_down(finger(0), centre, 10, PHYSICAL);
    harness.state.touch_up(finger(0), 11, PHYSICAL);
    harness.state.touch_frame();
    app.sync(&mut harness);
    let _menu = app.menu(&mut harness, &toplevel);
    assert!(harness.state.pointer.is_grabbed(), "the menu holds the pointer");
    app.events();

    // The next finger is the pointer, whatever it is on: off the window it is the click
    // outside that closes the menu.
    let desktop = point(5.0, 5.0);
    harness.state.touch_down(finger(0), desktop, 20, PHYSICAL);
    harness.state.touch_up(finger(0), 21, PHYSICAL);
    harness.state.touch_frame();
    assert_eq!(events(&mut app, &mut harness, "popup."), ["popup.done"]);
    assert!(!harness.state.pointer.is_grabbed());
    assert_eq!(harness.state.touch.fingers(), 0);
}

#[test]
fn a_finger_drags_a_window_whose_client_asks_to_be_moved() {
    let _watchdog = Watchdog::new("a finger moves a window");
    let Some(mut harness) = Harness::new() else {
        return;
    };
    harness.add_output("A", (1920, 1080), (0, 0));
    harness.state.touch_set_present(true);
    let mut app = harness.connect();
    let (toplevel, mapped, centre, _origin) = window(&mut harness, &mut app);
    let _touch = app.touch(&mut harness);
    let before = harness.state.space.element_location(&mapped).expect("mapped");
    app.events();

    // A finger on the client's header bar, which answers with `xdg_toplevel.move`.
    harness.state.touch_down(finger(0), centre, 10, PHYSICAL);
    harness.state.touch_frame();
    app.sync(&mut harness);
    toplevel.start_move(&app);
    app.sync(&mut harness);
    assert_eq!(
        harness.state.interactive,
        Some(Interactive::Move(mapped.clone())),
        "the finger's serial starts the move"
    );
    assert_eq!(harness.pointer(), centre, "the pointer is where the finger is");
    // The client hears that its finger is no longer its own, and nothing of the pointer.
    let seen = app.events();
    assert!(seen.contains(&"touch.cancel".to_owned()), "{seen:?}");
    assert!(seen.iter().all(|event| !event.starts_with("pointer.button")), "{seen:?}");

    // The finger goes on as the pointer: the window follows it.
    harness.state.touch_motion(finger(0), centre + point(60.0, 35.0), 11, PHYSICAL);
    harness.state.touch_frame();
    harness.dispatch();
    assert_eq!(
        harness.state.space.element_location(&mapped),
        Some(before + Point::from((60, 35)))
    );
    harness.state.touch_up(finger(0), 12, PHYSICAL);
    harness.state.touch_frame();
    assert_eq!(harness.state.interactive, None, "lifting the finger ends the move");
    assert!(!harness.state.pointer.is_grabbed());
    assert!(!harness.state.pointer.is_grabbed());
    assert_eq!(harness.state.touch.fingers(), 0);
    assert_eq!(events(&mut app, &mut harness, "touch."), Vec::<String>::new());

    // A serial that is no finger's (nor a click's) moves nothing.
    toplevel.start_move(&app);
    app.sync(&mut harness);
    assert_eq!(harness.state.interactive, None);
}

#[test]
fn locking_the_session_takes_the_fingers_from_the_applications() {
    let _watchdog = Watchdog::new("fingers and the lock");
    let Some(mut harness) = Harness::new() else {
        return;
    };
    harness.add_output("A", (1920, 1080), (0, 0));
    harness.state.touch_set_present(true);
    let mut app = harness.connect();
    let (_toplevel, _mapped, centre, _origin) = window(&mut harness, &mut app);
    let _touch = app.touch(&mut harness);
    app.events();

    harness.state.touch_down(finger(0), centre, 10, PHYSICAL);
    harness.state.touch_frame();
    assert_eq!(events(&mut app, &mut harness, "touch.").len(), 2);
    harness.state.touch_cancel_all();
    // (A finger that rested is said to be where it is, and then to be gone.)
    assert_eq!(
        events(&mut app, &mut harness, "touch.").last().map(String::as_str),
        Some("touch.cancel")
    );
    // The finger is still down, and nobody's.
    harness.state.touch_motion(finger(0), centre + point(4.0, 4.0), 11, PHYSICAL);
    harness.state.touch_up(finger(0), 12, PHYSICAL);
    harness.state.touch_frame();
    assert_eq!(events(&mut app, &mut harness, "touch."), Vec::<String>::new());
    assert_eq!(harness.state.touch.fingers(), 0);
}
