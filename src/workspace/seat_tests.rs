//! The workspaces on a whole compositor ([`crate::input::seat_tests`]'s harness: a real
//! [`Skarn`] without devices, outputs mapped as a backend maps them, wayland-client windows over
//! socket pairs): the actions go through [`Skarn::run_action`] as a bind's do, and what they do is
//! read back from the space, the model and the keyboard focus.
//!
//! On a machine without a DRM render node for the backend to name, the tests print why and pass.

use smithay::{
    desktop::Window,
    reexports::wayland_server::Resource,
    utils::{Logical, Point},
    wayland::seat::WaylandFocus,
};

use crate::{
    input::seat_tests::{App, Harness, Watchdog},
    ipc::actions::{ActionContext, ActionStart},
    state::Skarn,
    workspace::ActivationSource,
};

/// Runs `action` (its TOML/JSON form) as a key binding does; its reply's workspace, or the error
/// code.
fn run(harness: &mut Harness, action: &str) -> Result<Option<String>, String> {
    let action: skarn_ipc::Action = action.parse().expect("a valid action");
    match harness.state.run_action(&action, &ActionContext::bind()) {
        ActionStart::Done(Ok(reply)) => Ok(reply.workspace),
        ActionStart::Done(Err(err)) => Err(err.code.as_str().to_owned()),
        ActionStart::Pending(_) => panic!("workspace actions answer at once"),
    }
}

/// Opens a window of `app` and returns it once the compositor has mapped and placed it.
fn open(harness: &mut Harness, app: &mut App) -> Window {
    let toplevel = app.window(harness, 300, 200);
    let client_id = wayland_client::Proxy::id(&toplevel.surface).protocol_id();
    harness
        .state
        .managed_windows()
        .find(|window| {
            window
                .wl_surface()
                .is_some_and(|surface| surface.id().protocol_id() == client_id)
        })
        .cloned()
        .expect("the window is managed")
}

fn location(state: &Skarn, window: &Window) -> Option<Point<i32, Logical>> {
    state.space.element_location(window)
}

/// The reference of the workspace `window` is on, and the output that workspace is on.
fn workspace_of(state: &Skarn, window: &Window) -> (String, Option<String>) {
    let set = &state.workspaces.set;
    let ws = set.workspace_of(window).and_then(|id| set.get(id)).expect("a member");
    (ws.reference().to_string(), ws.output.clone())
}

fn check(state: &Skarn) {
    if let Err(err) = state.workspaces.set.check() {
        panic!("{err}\n{:#?}", state.workspaces.set);
    }
}

/// Two 1920 × 1080 outputs side by side, A (focused, showing 1) and B (showing 2).
fn two_outputs() -> Option<Harness> {
    let mut harness = Harness::new()?;
    harness.add_output("A", (1920, 1080), (0, 0));
    harness.add_output("B", (1920, 1080), (1920, 0));
    check(&harness.state);
    Some(harness)
}

#[test]
fn each_output_shows_a_workspace_and_new_windows_join_the_focused_one() {
    let Some(mut harness) = two_outputs() else {
        return;
    };
    let set = &harness.state.workspaces.set;
    let shown: Vec<String> = set
        .outputs()
        .iter()
        .map(|slot| set.get(slot.active).unwrap().reference().to_string())
        .collect();
    assert_eq!(shown, ["1", "2"]);
    assert_eq!(set.focused_output(), Some("A"));

    let mut app = harness.connect();
    let first = open(&mut harness, &mut app);
    assert_eq!(workspace_of(&harness.state, &first), ("1".into(), Some("A".into())));
    assert!(
        location(&harness.state, &first).is_some_and(|at| at.x < 1920),
        "placed on A"
    );

    // `focus-output` makes B the focused output: the next window opens on its workspace.
    assert_eq!(
        run(
            &mut harness,
            r#"{"focus-output": {"output": "B", "warp_pointer": false}}"#
        ),
        Ok(Some("2".into()))
    );
    let second = open(&mut harness, &mut app);
    assert_eq!(workspace_of(&harness.state, &second), ("2".into(), Some("B".into())));
    assert!(
        location(&harness.state, &second).is_some_and(|at| at.x >= 1920),
        "placed on B"
    );
    assert_eq!(harness.state.focused_window(), Some(second));
    check(&harness.state);
}

/// Focusing a window on the output that is not the focused one (a click on it without
/// `focus_follows_pointer`, an activation) moves the focused output there from inside Smithay's
/// report of the focus change, which holds the keyboard's lock. Settling the workspace focus
/// asked the keyboard for its focus there, and the compositor froze.
#[test]
fn focusing_a_window_on_another_output_makes_that_output_the_focused_one() {
    let Some(mut harness) = two_outputs() else {
        return;
    };
    let mut app = harness.connect();
    let first = open(&mut harness, &mut app);
    run(
        &mut harness,
        r#"{"focus-output": {"output": "B", "warp_pointer": false}}"#,
    )
    .unwrap();
    let second = open(&mut harness, &mut app);
    run(
        &mut harness,
        r#"{"focus-output": {"output": "A", "warp_pointer": false}}"#,
    )
    .unwrap();
    assert_eq!(harness.state.focused_window(), Some(first));
    assert_eq!(harness.state.workspaces.set.focused_output(), Some("A"));

    let _watchdog = Watchdog::new("focusing a window on another output");
    harness
        .state
        .focus_window(&second, smithay::utils::SERIAL_COUNTER.next_serial());
    harness.dispatch();
    assert_eq!(harness.state.focused_window(), Some(second));
    assert_eq!(harness.state.workspaces.set.focused_output(), Some("B"));
    check(&harness.state);
}

#[test]
fn a_hidden_workspace_parks_its_windows_and_showing_it_brings_them_back() {
    let Some(mut harness) = two_outputs() else {
        return;
    };
    let mut app = harness.connect();
    let window = open(&mut harness, &mut app);
    let at = location(&harness.state, &window).expect("mapped");
    assert_eq!(harness.state.focused_window().as_ref(), Some(&window));

    assert_eq!(run(&mut harness, r#"{"focus-workspace": 3}"#), Ok(Some("3".into())));
    check(&harness.state);
    assert_eq!(location(&harness.state, &window), None, "out of the space");
    assert!(harness.state.workspaces.set.is_hidden_member(&window));
    assert_eq!(harness.state.focused_window(), None, "an empty workspace has no focus");
    // Still managed: found by its surface, listed, placed on its workspace's output.
    let surface = window.wl_surface().unwrap().into_owned();
    assert_eq!(harness.state.window_for_surface(&surface).as_ref(), Some(&window));
    let placement = harness.state.window_placement(&window);
    assert!(placement.hidden && !placement.visible && !placement.minimized);
    assert_eq!(placement.output.map(|output| output.name()), Some("A".into()));

    // Back: the same place, and the window has the keyboard again.
    assert_eq!(
        run(&mut harness, r#"{"focus-workspace": "previous"}"#),
        Ok(Some("1".into()))
    );
    check(&harness.state);
    assert_eq!(location(&harness.state, &window), Some(at));
    assert_eq!(harness.state.focused_window().as_ref(), Some(&window));
    // Workspace 3, empty and hidden, goes in the next refresh.
    harness.state.workspace_refresh();
    assert!(harness.state.workspace_infos().iter().all(|info| info.reference != "3"));
}

#[test]
fn a_workspace_shown_on_another_output_is_swapped_onto_the_focused_one() {
    let Some(mut harness) = two_outputs() else {
        return;
    };
    let mut app = harness.connect();
    let on_a = open(&mut harness, &mut app);
    run(
        &mut harness,
        r#"{"focus-output": {"output": "B", "warp_pointer": false}}"#,
    )
    .unwrap();
    let on_b = open(&mut harness, &mut app);
    let (at_a, at_b) = (
        location(&harness.state, &on_a).unwrap(),
        location(&harness.state, &on_b).unwrap(),
    );
    run(&mut harness, r#"{"focus-output": "A"}"#).unwrap();
    assert!(
        harness
            .state
            .space
            .output_under(harness.pointer())
            .any(|output| output.name() == "A"),
        "warped"
    );

    // Workspace 2 comes to A, and B shows what A showed (`on_other_output = "swap"`).
    assert_eq!(run(&mut harness, r#"{"focus-workspace": 2}"#), Ok(Some("2".into())));
    check(&harness.state);
    assert_eq!(workspace_of(&harness.state, &on_b), ("2".into(), Some("A".into())));
    assert_eq!(workspace_of(&harness.state, &on_a), ("1".into(), Some("B".into())));
    // Each keeps its place relative to its output.
    let shift = Point::from((1920, 0));
    assert_eq!(location(&harness.state, &on_b), Some(at_b - shift));
    assert_eq!(location(&harness.state, &on_a), Some(at_a + shift));
    assert_eq!(harness.state.focused_window().as_ref(), Some(&on_b));
}

#[test]
fn moving_a_window_to_a_workspace_follows_it_or_leaves_it() {
    let Some(mut harness) = two_outputs() else {
        return;
    };
    let mut app = harness.connect();
    let first = open(&mut harness, &mut app);
    let second = open(&mut harness, &mut app);
    assert_eq!(harness.state.focused_window().as_ref(), Some(&second));

    // Without follow: the window goes to a new hidden workspace 4, the focus stays on 1.
    let moved = run(
        &mut harness,
        r#"{"move-window-to-workspace": {"workspace": 4, "follow": false}}"#,
    );
    assert_eq!(moved, Ok(Some("4".into())));
    check(&harness.state);
    assert_eq!(location(&harness.state, &second), None);
    assert_eq!(workspace_of(&harness.state, &second).0, "4");
    assert_eq!(harness.state.focused_window().as_ref(), Some(&first));

    // With follow (the default): the first window goes to 4 as well, which is shown on A.
    let at = location(&harness.state, &first).unwrap();
    assert_eq!(
        run(&mut harness, r#"{"move-window-to-workspace": 4}"#),
        Ok(Some("4".into()))
    );
    check(&harness.state);
    assert_eq!(location(&harness.state, &first), Some(at));
    assert!(location(&harness.state, &second).is_some());
    assert_eq!(harness.state.focused_window().as_ref(), Some(&first));

    // To the other output's active workspace, and the focus follows it there.
    let sent = run(&mut harness, r#"{"move-window-to-output": "right"}"#);
    assert_eq!(sent, Ok(Some("2".into())));
    check(&harness.state);
    assert_eq!(workspace_of(&harness.state, &first), ("2".into(), Some("B".into())));
    assert_eq!(location(&harness.state, &first), Some(at + Point::from((1920, 0))));
    assert_eq!(harness.state.workspaces.set.focused_output(), Some("B"));
    assert_eq!(harness.state.focused_window().as_ref(), Some(&first));

    // Nothing focused, nothing to move.
    run(&mut harness, r#"{"focus-workspace": 7}"#).unwrap();
    assert_eq!(
        run(&mut harness, r#"{"move-window-to-workspace": 1}"#),
        Err("no-focused-window".into())
    );
    assert_eq!(
        run(
            &mut harness,
            r#"{"move-window-to-workspace": {"workspace": 1, "id": "nope"}}"#
        ),
        Err("no-such-window".into())
    );
}

#[test]
fn activating_a_window_on_a_hidden_workspace_shows_it_on_the_focused_output() {
    let Some(mut harness) = two_outputs() else {
        return;
    };
    let mut app = harness.connect();
    let window = open(&mut harness, &mut app);
    let at = location(&harness.state, &window).unwrap();
    run(&mut harness, r#"{"focus-workspace": 5}"#).unwrap();
    run(
        &mut harness,
        r#"{"focus-output": {"output": "B", "warp_pointer": false}}"#,
    )
    .unwrap();

    // Workspace 1 is hidden on A; the focused output is B: it is shown there (contract A6).
    harness.state.activate_window(&window, ActivationSource::Ipc);
    check(&harness.state);
    assert_eq!(workspace_of(&harness.state, &window), ("1".into(), Some("B".into())));
    assert_eq!(location(&harness.state, &window), Some(at + Point::from((1920, 0))));
    assert_eq!(harness.state.focused_window().as_ref(), Some(&window));
}

#[test]
fn a_minimized_window_keeps_its_workspace_and_restoring_it_shows_that_workspace() {
    let Some(mut harness) = two_outputs() else {
        return;
    };
    let mut app = harness.connect();
    let window = open(&mut harness, &mut app);
    let at = location(&harness.state, &window).unwrap();
    run(&mut harness, "minimize-window").unwrap();
    assert!(harness.state.is_minimized(&window));
    run(&mut harness, r#"{"focus-workspace": 3}"#).unwrap();
    check(&harness.state);
    assert_eq!(workspace_of(&harness.state, &window).0, "1", "still a member of 1");

    // `restore-window` finds none on what A shows now, so it takes the last one anywhere and
    // shows its workspace.
    run(&mut harness, "restore-window").unwrap();
    check(&harness.state);
    assert!(!harness.state.is_minimized(&window));
    assert_eq!(location(&harness.state, &window), Some(at));
    assert_eq!(harness.state.focused_window().as_ref(), Some(&window));
}

#[test]
fn special_workspaces_toggle_over_the_focused_output() {
    let Some(mut harness) = two_outputs() else {
        return;
    };
    let mut app = harness.connect();
    let regular = open(&mut harness, &mut app);
    assert_eq!(
        run(&mut harness, r#"{"toggle-special-workspace": "magic"}"#),
        Ok(Some("special:magic".into()))
    );
    check(&harness.state);
    // A window opened now joins the special workspace, above the regular one.
    let scratch = open(&mut harness, &mut app);
    assert_eq!(
        workspace_of(&harness.state, &scratch),
        ("special:magic".into(), Some("A".into()))
    );
    let stack: Vec<Window> = harness.state.space.elements().cloned().collect();
    assert_eq!(stack, [regular.clone(), scratch.clone()]);
    // Focusing the regular window keeps the scratchpad on top.
    harness
        .state
        .focus_window(&regular, smithay::utils::SERIAL_COUNTER.next_serial());
    assert_eq!(harness.state.space.elements().last(), Some(&scratch));

    // Toggled again it hides, and the regular workspace has the keyboard.
    run(&mut harness, r#"{"toggle-special-workspace": "magic"}"#).unwrap();
    check(&harness.state);
    assert_eq!(location(&harness.state, &scratch), None);
    assert_eq!(harness.state.focused_window().as_ref(), Some(&regular));
}

#[test]
fn an_unplugged_output_hides_its_workspaces_and_they_come_back_with_it() {
    let Some(mut harness) = two_outputs() else {
        return;
    };
    let mut app = harness.connect();
    run(
        &mut harness,
        r#"{"focus-output": {"output": "B", "warp_pointer": false}}"#,
    )
    .unwrap();
    let window = open(&mut harness, &mut app);
    let at = location(&harness.state, &window).unwrap();
    run(&mut harness, r#"{"focus-output": "A"}"#).unwrap();

    let b = harness.state.output_named("B").unwrap();
    harness.state.on_output_removed(&b);
    harness.state.space.unmap_output(&b);
    check(&harness.state);
    assert_eq!(location(&harness.state, &window), None, "hidden on A");
    assert_eq!(workspace_of(&harness.state, &window), ("2".into(), Some("A".into())));

    harness.add_output("B", (1920, 1080), (1920, 0));
    check(&harness.state);
    assert_eq!(workspace_of(&harness.state, &window), ("2".into(), Some("B".into())));
    assert_eq!(location(&harness.state, &window), Some(at), "back where it was");
}

#[test]
fn workspace_errors_are_answered_with_their_codes() {
    let Some(mut harness) = two_outputs() else {
        return;
    };
    assert_eq!(
        run(&mut harness, r#"{"rename-workspace": "web"}"#),
        Ok(Some("1".into()))
    );
    assert_eq!(
        run(&mut harness, r#"{"focus-workspace": "name:web"}"#),
        Ok(Some("1".into()))
    );
    assert_eq!(
        run(&mut harness, r#"{"rename-workspace": {"workspace": 2, "name": "web"}}"#),
        Err("name-taken".into())
    );
    assert_eq!(
        run(&mut harness, r#"{"rename-workspace": {"workspace": 2, "name": "a:b"}}"#),
        Err("invalid-name".into())
    );
    assert_eq!(
        run(&mut harness, r#"{"rename-workspace": {"workspace": 9, "name": "x"}}"#),
        Err("no-such-workspace".into())
    );
    assert_eq!(
        run(&mut harness, r#"{"focus-output": "HDMI-A-1"}"#),
        Err("no-such-output".into())
    );
    assert_eq!(
        run(&mut harness, r#"{"focus-output": "*"}"#),
        Err("invalid-params".into())
    );
    run(&mut harness, r#"{"toggle-special-workspace": "magic"}"#).unwrap();
    assert_eq!(
        run(
            &mut harness,
            r#"{"rename-workspace": {"workspace": "special:magic", "name": "x"}}"#
        ),
        Err("wrong-workspace-kind".into())
    );
    // Moving workspace 1 to B shows it there; A falls back to another.
    assert_eq!(
        run(
            &mut harness,
            r#"{"move-workspace-to-output": {"workspace": 1, "output": "B"}}"#
        ),
        Ok(Some("1".into()))
    );
    check(&harness.state);
    assert_eq!(harness.state.workspaces.set.focused_output(), Some("B"));
}
