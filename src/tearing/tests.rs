//! Tearing as its clients and the outputs see it: the hint of wp-tearing-control on a whole
//! compositor (the seat harness), and what an output does with it. No test here tears a frame:
//! that takes a display, and a driver with page flips that do not wait for the vertical blank.
//! The frame-by-frame part (which flips may tear, and giving up on a driver that refuses) is
//! tested where it lives, in the vendored Smithay (`backend::drm::compositor::tearing`).

use std::time::{Duration, Instant};

use smithay::{
    desktop::Window,
    output::Output,
    reexports::wayland_server::Resource,
    wayland::seat::WaylandFocus,
};
use wayland_protocols::wp::tearing_control::v1::client::wp_tearing_control_v1::PresentationHint as Hint;

use super::*;
use crate::{
    backend::{
        device::OutputId,
        headless::{headless_for_tests, HeadlessOutputSpec},
        surface::Tearing,
    },
    config::{parse, Config, OutputConfig},
    input::seat_tests::{Harness, Toplevel, Watchdog},
};

/// The window of `toplevel`, once the compositor mapped it.
fn window_of(state: &Skarn, toplevel: &Toplevel) -> Window {
    let id = wayland_client::Proxy::id(&toplevel.surface).protocol_id();
    state
        .managed_windows()
        .find(|window| {
            window
                .wl_surface()
                .is_some_and(|surface| surface.id().protocol_id() == id)
        })
        .cloned()
        .expect("the window is managed")
}

/// What the compositor holds of the window's hint, as committed.
fn hint(state: &Skarn, toplevel: &Toplevel) -> bool {
    surface_hint(&window_of(state, toplevel).wl_surface().unwrap())
}

#[test]
fn frames_tear_only_on_an_opted_in_output_for_a_fullscreen_window_that_asks() {
    for allowed in [false, true] {
        for supported in [false, true] {
            for fullscreen in [None, Some(false), Some(true)] {
                assert_eq!(
                    wanted(allowed, supported, fullscreen),
                    allowed && supported && fullscreen == Some(true),
                    "allowed={allowed} supported={supported} fullscreen={fullscreen:?}"
                );
            }
        }
    }
    // The one case that tears.
    assert!(wanted(true, true, Some(true)));
    // What a program asks for is not enough: the output must have been opted in.
    assert!(!wanted(false, true, Some(true)));
}

#[test]
fn no_output_tears_unless_its_configuration_says_so() {
    assert!(!OutputConfig::default().tearing);
    assert!(!Tearing::default().allowed);
    let config = parse("[outputs.\"DP-1\"]\nvrr = \"on\"\n").unwrap();
    assert!(!config.outputs["DP-1"].tearing);
    assert!(!Config::default().outputs.values().any(|output| output.tearing));
    let config = parse("[outputs.\"DP-1\"]\ntearing = true\n").unwrap();
    assert!(config.outputs["DP-1"].tearing);
    // The shipped example opts nothing in either.
    let example = parse(include_str!("../../config.example.toml")).unwrap();
    assert!(!example.outputs.values().any(|output| output.tearing));
}

#[test]
fn a_hint_applies_with_the_next_commit_and_ends_with_its_control() {
    let _watchdog = Watchdog::new("a_hint_applies_with_the_next_commit_and_ends_with_its_control");
    let Some(mut harness) = Harness::new() else {
        return;
    };
    harness.add_output("A", (1920, 1080), (0, 0));
    let mut app = harness.connect();
    let toplevel = app.window(&mut harness, 200, 100);
    assert!(!hint(&harness.state, &toplevel), "a surface without a control does not ask");

    let control = app.tearing_control(&toplevel.surface);
    app.sync(&mut harness);
    assert!(!hint(&harness.state, &toplevel), "a control alone asks for nothing");

    // Double-buffered: asked for, and in force only once the surface commits.
    control.set_presentation_hint(Hint::Async);
    app.sync(&mut harness);
    assert!(!hint(&harness.state, &toplevel));
    toplevel.surface.commit();
    app.sync(&mut harness);
    assert!(hint(&harness.state, &toplevel));

    // Back to whole frames, the same way.
    control.set_presentation_hint(Hint::Vsync);
    app.sync(&mut harness);
    assert!(hint(&harness.state, &toplevel));
    toplevel.surface.commit();
    app.sync(&mut harness);
    assert!(!hint(&harness.state, &toplevel));

    // A control that goes takes its hint along, with the next commit.
    control.set_presentation_hint(Hint::Async);
    toplevel.surface.commit();
    app.sync(&mut harness);
    assert!(hint(&harness.state, &toplevel));
    control.destroy();
    app.sync(&mut harness);
    assert!(hint(&harness.state, &toplevel));
    toplevel.surface.commit();
    app.sync(&mut harness);
    assert!(!hint(&harness.state, &toplevel));

    // And the surface may have a control again.
    let again = app.tearing_control(&toplevel.surface);
    again.set_presentation_hint(Hint::Async);
    toplevel.surface.commit();
    app.sync(&mut harness);
    assert!(hint(&harness.state, &toplevel));
    assert_eq!(app.protocol_error(&mut harness), None);
}

#[test]
fn a_surface_has_one_tearing_control_at_a_time() {
    let _watchdog = Watchdog::new("a_surface_has_one_tearing_control_at_a_time");
    let Some(mut harness) = Harness::new() else {
        return;
    };
    harness.add_output("A", (1920, 1080), (0, 0));
    let mut app = harness.connect();
    let toplevel = app.window(&mut harness, 200, 100);
    let _first = app.tearing_control(&toplevel.surface);
    app.sync(&mut harness);
    let _second = app.tearing_control(&toplevel.surface);
    let error = app.protocol_error(&mut harness).expect("the second control is a protocol error");
    assert_eq!(error, ("wp_tearing_control_manager_v1".to_owned(), 0));
}

/// The output's tearing state.
fn tearing_of(harness: &Harness, output: &Output) -> Tearing {
    let id = output.user_data().get::<OutputId>().unwrap();
    harness.state.backend.devices[&id.node].surfaces[&id.crtc].tearing
}

fn tearing_mut<'a>(harness: &'a mut Harness, output: &Output) -> &'a mut Tearing {
    let id = *output.user_data().get::<OutputId>().unwrap();
    &mut harness
        .state
        .backend
        .devices
        .get_mut(&id.node)
        .unwrap()
        .surfaces
        .get_mut(&id.crtc)
        .unwrap()
        .tearing
}

/// Has the output draw a frame, and turns the event loop until `done` holds.
fn frames_until(harness: &mut Harness, output: &Output, what: &str, mut done: impl FnMut(&Harness) -> bool) {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        harness.state.schedule_repaint_output(output);
        harness
            .event_loop
            .dispatch(Some(Duration::from_millis(5)), &mut harness.state)
            .expect("the event loop dispatches");
        harness.state.display_handle.flush_clients().expect("the clients are flushed");
        if done(harness) {
            return;
        }
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
    }
}

/// Some frames of the output, for what must not happen.
fn some_frames(harness: &mut Harness, output: &Output) {
    let until = Instant::now() + Duration::from_millis(150);
    frames_until(harness, output, "time to pass", |_| Instant::now() >= until);
}

#[test]
fn an_output_asks_its_frames_to_tear_only_while_all_three_hold() {
    let _watchdog = Watchdog::new("an_output_asks_its_frames_to_tear_only_while_all_three_hold");
    let Some(mut harness) = Harness::new() else {
        return;
    };
    if let Err(why) = headless_for_tests(&mut harness.state) {
        eprintln!("skipped: {why}");
        return;
    }
    let spec = HeadlessOutputSpec::parse("HEADLESS-1=320x240@60").unwrap();
    harness.state.config.outputs.insert(
        spec.name.clone(),
        OutputConfig {
            tearing: true,
            ..OutputConfig::default()
        },
    );
    let output = harness
        .state
        .add_headless_output(&spec)
        .expect("the output is added")
        .expect("the output is enabled");
    // Opted in, but nothing is scanned out of a headless output: it cannot tear.
    assert_eq!(
        tearing_of(&harness, &output),
        Tearing {
            allowed: true,
            ..Tearing::default()
        }
    );

    let mut app = harness.connect();
    let toplevel = app.window(&mut harness, 200, 100);
    let control = app.tearing_control(&toplevel.surface);
    control.set_presentation_hint(Hint::Async);
    toplevel.surface.commit();
    app.sync(&mut harness);
    let window = window_of(&harness.state, &toplevel);
    harness.state.fullscreen_window_on(&window, Some(output.clone()), None);
    app.sync(&mut harness);
    app.sync(&mut harness);
    assert!(crate::shell::fullscreen_window(&output).is_some(), "the window is fullscreen");
    assert!(hint(&harness.state, &toplevel));
    some_frames(&mut harness, &output);
    assert!(!tearing_of(&harness, &output).wanted, "a driver without such flips is never asked");

    // As on a driver that has them: now all three hold.
    tearing_mut(&mut harness, &output).supported = true;
    frames_until(&mut harness, &output, "the frames to be asked to tear", |harness| {
        tearing_of(harness, &output).wanted
    });
    // Nothing was scanned out, so no frame tore.
    assert!(!tearing_of(&harness, &output).tore);

    // The window stops asking.
    control.set_presentation_hint(Hint::Vsync);
    toplevel.surface.commit();
    app.sync(&mut harness);
    frames_until(&mut harness, &output, "tearing to end with the hint", |harness| {
        !tearing_of(harness, &output).wanted
    });
    control.set_presentation_hint(Hint::Async);
    toplevel.surface.commit();
    app.sync(&mut harness);
    frames_until(&mut harness, &output, "tearing to come back with the hint", |harness| {
        tearing_of(harness, &output).wanted
    });

    // The output is opted out again (a configuration reload).
    tearing_mut(&mut harness, &output).allowed = false;
    frames_until(&mut harness, &output, "tearing to end with the opt-in", |harness| {
        !tearing_of(harness, &output).wanted
    });
    tearing_mut(&mut harness, &output).allowed = true;
    frames_until(&mut harness, &output, "tearing to come back with the opt-in", |harness| {
        tearing_of(harness, &output).wanted
    });

    // The window leaves fullscreen.
    harness.state.unfullscreen_window(&window);
    app.sync(&mut harness);
    app.sync(&mut harness);
    assert!(crate::shell::fullscreen_window(&output).is_none());
    frames_until(&mut harness, &output, "tearing to end with fullscreen", |harness| {
        !tearing_of(harness, &output).wanted
    });
    some_frames(&mut harness, &output);
    assert!(!tearing_of(&harness, &output).wanted);
}
