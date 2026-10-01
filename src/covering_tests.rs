//! A fullscreen window and the focus on a whole compositor ([`crate::input::seat_tests`]'s
//! harness): what covers the output is read back from the fullscreen cache after the focus moves
//! the ways a user moves it. On a machine without a DRM render node the tests print why and pass.

use smithay::{
    desktop::Window, output::Output, reexports::wayland_server::Resource,
    wayland::seat::WaylandFocus,
};

use crate::{
    config::FullscreenUnfocus,
    input::seat_tests::{App, Harness, Toplevel},
    ipc::actions::{ActionContext, ActionStart},
    shell::fullscreen_window,
    state::Skarn,
};

struct Rig {
    harness: Harness,
    app: App,
}

impl Rig {
    fn new(outputs: &[(&str, (i32, i32))]) -> Option<Rig> {
        let mut harness = Harness::new()?;
        for (name, at) in outputs {
            harness.add_output(name, (1920, 1080), *at);
        }
        let app = harness.connect();
        Some(Rig { harness, app })
    }

    fn state(&mut self) -> &mut Skarn {
        &mut self.harness.state
    }

    /// Opens a window (it takes the focus, as a new window does) and finds it in the space.
    fn open(&mut self) -> (Window, Toplevel) {
        let toplevel = self.app.window(&mut self.harness, 300, 200);
        let client_id = wayland_client::Proxy::id(&toplevel.surface).protocol_id();
        let window = self
            .harness
            .state
            .managed_windows()
            .find(|window| {
                window
                    .wl_surface()
                    .is_some_and(|surface| surface.id().protocol_id() == client_id)
            })
            .cloned()
            .expect("the window is managed");
        (window, toplevel)
    }

    fn output(&self, name: &str) -> Output {
        self.harness.state.output_named(name).expect("the output")
    }

    fn covering(&self, name: &str) -> Option<Window> {
        fullscreen_window(&self.output(name))
    }

    fn focus(&mut self, window: &Window) {
        self.state()
            .activate_window(window, crate::workspace::ActivationSource::Bind);
    }

    /// The stack position of `window` (0 = bottom).
    fn level(&self, window: &Window) -> usize {
        self.harness
            .state
            .space
            .elements()
            .position(|shown| shown == window)
            .expect("on screen")
    }

    /// Makes `window` fullscreen and lets its client acknowledge the configure.
    fn fullscreen(&mut self, window: &Window, toplevel: &Toplevel) {
        self.state().fullscreen_window_request(window, None);
        self.app.sync(&mut self.harness);
        toplevel.surface.commit();
        self.app.sync(&mut self.harness);
        self.harness.dispatch();
    }

    fn set_policy(&mut self, policy: FullscreenUnfocus) {
        self.state().config.general.fullscreen_unfocus = policy;
    }
}

#[test]
fn the_focus_moving_to_another_window_lowers_the_fullscreen_window_and_refocusing_it_covers() {
    let Some(mut rig) = Rig::new(&[("A", (0, 0))]) else {
        return;
    };
    let (a, ta) = rig.open();
    let (b, _tb) = rig.open();
    rig.fullscreen(&a, &ta);
    // Fullscreen makes it cover, though `b` has the focus.
    assert_eq!(rig.covering("A"), Some(a.clone()));

    rig.focus(&a);
    assert_eq!(rig.covering("A"), Some(a.clone()));

    // The switcher, a bind or the task list focuses `b`.
    rig.focus(&b);
    assert_eq!(rig.covering("A"), None, "the fullscreen window is behind");
    assert!(
        rig.level(&b) > rig.level(&a),
        "and what was chosen is in front of it"
    );
    assert!(
        rig.harness
            .state
            .workspaces
            .set
            .get(rig.harness.state.workspaces.set.workspace_of(&a).unwrap())
            .unwrap()
            .fullscreen
            .as_ref()
            == Some(&a),
        "it is still the workspace's fullscreen window"
    );

    // Focusing it again covers again.
    rig.focus(&a);
    assert_eq!(rig.covering("A"), Some(a.clone()));
    assert!(rig.level(&a) > rig.level(&b));
}

#[test]
fn a_focus_without_a_raise_still_puts_the_chosen_window_above() {
    let Some(mut rig) = Rig::new(&[("A", (0, 0))]) else {
        return;
    };
    let (a, ta) = rig.open();
    let (b, _tb) = rig.open();
    rig.fullscreen(&a, &ta);
    rig.focus(&a);
    assert!(rig.level(&a) > rig.level(&b));
    rig.state()
        .activate_window_no_raise(&b, crate::workspace::ActivationSource::Bind);
    assert_eq!(rig.covering("A"), None);
    assert!(
        rig.level(&b) > rig.level(&a),
        "never hidden behind what it was chosen over"
    );
}

#[test]
fn keep_covers_whatever_has_the_focus() {
    let Some(mut rig) = Rig::new(&[("A", (0, 0))]) else {
        return;
    };
    rig.set_policy(FullscreenUnfocus::Keep);
    let (a, ta) = rig.open();
    let (b, _tb) = rig.open();
    rig.fullscreen(&a, &ta);
    rig.focus(&b);
    assert_eq!(rig.covering("A"), Some(a));
}

#[test]
fn minimize_hides_the_fullscreen_window_and_restoring_it_makes_it_fullscreen_again() {
    let Some(mut rig) = Rig::new(&[("A", (0, 0))]) else {
        return;
    };
    rig.set_policy(FullscreenUnfocus::Minimize);
    let (a, ta) = rig.open();
    let (b, _tb) = rig.open();
    rig.fullscreen(&a, &ta);
    rig.focus(&a);
    assert_eq!(rig.covering("A"), Some(a.clone()));

    rig.focus(&b);
    rig.harness.dispatch();
    assert!(
        rig.state().is_minimized(&a),
        "minimized for the window that took the focus"
    );
    assert_eq!(rig.covering("A"), None);

    rig.state().restore_window(&a);
    assert!(!rig.state().is_minimized(&a));
    assert_eq!(
        rig.covering("A"),
        Some(a.clone()),
        "fullscreen and covering again"
    );
    assert_eq!(rig.harness.state.focused_window(), Some(a));
}

#[test]
fn a_window_on_another_output_does_not_uncover() {
    let Some(mut rig) = Rig::new(&[("A", (0, 0)), ("B", (1920, 0))]) else {
        return;
    };
    let (a, ta) = rig.open();
    rig.fullscreen(&a, &ta);
    rig.focus(&a);
    let focus_b: skarn_ipc::Action = r#"{"focus-output": {"output": "B", "warp_pointer": false}}"#
        .parse()
        .unwrap();
    assert!(matches!(
        rig.state().run_action(&focus_b, &ActionContext::bind()),
        ActionStart::Done(Ok(_))
    ));
    let (c, _tc) = rig.open();
    assert_eq!(rig.harness.state.focused_window(), Some(c));
    assert_eq!(
        rig.covering("A"),
        Some(a),
        "the other monitor is just in use"
    );
    assert_eq!(rig.covering("B"), None);
}

#[test]
fn the_window_that_took_the_focus_closing_lets_the_fullscreen_window_cover_again() {
    let Some(mut rig) = Rig::new(&[("A", (0, 0))]) else {
        return;
    };
    let (a, ta) = rig.open();
    let (b, tb) = rig.open();
    rig.fullscreen(&a, &ta);
    rig.focus(&a);
    rig.focus(&b);
    assert_eq!(rig.covering("A"), None);
    tb.destroy();
    rig.app.sync(&mut rig.harness);
    rig.harness.dispatch();
    assert_eq!(rig.harness.state.focused_window(), Some(a.clone()));
    assert_eq!(rig.covering("A"), Some(a));
}

#[test]
fn a_window_nothing_focused_and_no_focus_at_all_do_not_uncover() {
    let Some(mut rig) = Rig::new(&[("A", (0, 0))]) else {
        return;
    };
    let (a, ta) = rig.open();
    rig.fullscreen(&a, &ta);
    rig.focus(&a);
    // A layer surface or a panel popup holds the keyboard: nothing of the windows' is stamped.
    let keyboard = rig.harness.state.seat.get_keyboard().unwrap();
    keyboard.set_focus(
        rig.state(),
        None,
        smithay::utils::SERIAL_COUNTER.next_serial(),
    );
    rig.state().on_focus_changed(None);
    assert_eq!(rig.covering("A"), Some(a));
}

#[test]
fn unfullscreening_and_a_config_reload_follow_the_policy() {
    let Some(mut rig) = Rig::new(&[("A", (0, 0))]) else {
        return;
    };
    let (a, ta) = rig.open();
    let (b, _tb) = rig.open();
    rig.fullscreen(&a, &ta);
    rig.focus(&b);
    assert_eq!(rig.covering("A"), None);
    // `keep` in the file: it covers at once.
    let config = crate::config::parse("[general]\nfullscreen_unfocus = \"keep\"\n").unwrap();
    rig.state().apply_config(&config);
    assert_eq!(rig.covering("A"), Some(a.clone()));
    rig.state().unfullscreen_window(&a);
    assert_eq!(rig.covering("A"), None);
}
