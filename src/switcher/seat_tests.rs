//! The switcher on a whole compositor ([`crate::input::seat_tests`]'s harness: a real [`Skarn`]
//! without devices, wayland-client windows over socket pairs): keys go through the keyboard filter
//! and the dialogs' grabs as a keyboard's do, and what the switcher did is read back from the
//! keyboard focus, the dialogs' state and what they would draw.
//!
//! On a machine without a DRM render node for the backend to name, the tests print why and pass.

use std::time::Duration;

use smithay::{
    backend::input::{ButtonState, KeyState},
    desktop::Window,
    input::pointer::CursorIcon,
    reexports::wayland_server::Resource,
    utils::{Logical, Point, Rectangle, Size},
    wayland::seat::WaylandFocus,
};

use crate::{
    config::compile_all_binds,
    input::{
        seat_tests::{App, Harness, Toplevel, Watchdog},
        InputSource,
    },
    ipc::actions::{ActionContext, ActionStart},
    state::Skarn,
    ui::{
        kit::{Frame, Theme, WidgetId, WidgetState},
        switcher::tile_id,
        Activation, Dialog, Modal, ModalOwner, Reaction,
    },
};

/// Key codes (evdev codes + 8, as xkb has them).
const ESCAPE: u32 = 9;
const RETURN: u32 = 36;
const TAB: u32 = 23;
const ALT: u32 = 64;
const SHIFT: u32 = 50;
const SUPER: u32 = 133;
const RIGHT: u32 = 114;

const BTN_LEFT: u32 = 0x110;

/// A compositor with one output, `count` windows of one client, opened one after the other
/// (so the last has the focus and the history is newest first), and the keys of a keyboard.
struct Rig {
    harness: Harness,
    app: App,
    windows: Vec<Window>,
    toplevels: Vec<Option<Toplevel>>,
}

impl Rig {
    fn new(count: usize) -> Option<Rig> {
        let mut harness = Harness::new()?;
        harness.add_output("A", (1920, 1080), (0, 0));
        let mut app = harness.connect();
        let (mut windows, mut toplevels) = (Vec::new(), Vec::new());
        for n in 0..count {
            let toplevel = app.window(&mut harness, 300, 200);
            toplevel.set_title(&format!("window {n}"));
            app.sync(&mut harness);
            harness.dispatch();
            harness.state.capture_refresh();
            let client_id = wayland_client::Proxy::id(&toplevel.surface).protocol_id();
            let window = harness
                .state
                .managed_windows()
                .find(|window| {
                    window
                        .wl_surface()
                        .is_some_and(|surface| surface.id().protocol_id() == client_id)
                })
                .cloned()
                .expect("the window is managed");
            windows.push(window);
            toplevels.push(Some(toplevel));
        }
        Some(Rig {
            harness,
            app,
            windows,
            toplevels,
        })
    }

    fn state(&mut self) -> &mut Skarn {
        &mut self.harness.state
    }

    /// What a turn of the main loop does after its events: the sources, the capture pass.
    fn turn(&mut self) {
        self.harness.dispatch();
        self.harness.state.capture_refresh();
    }

    fn down(&mut self, key: u32) {
        self.harness.key(key, KeyState::Pressed, InputSource::Physical, true);
        self.turn();
    }

    fn up(&mut self, key: u32) {
        self.harness.key(key, KeyState::Released, InputSource::Physical, true);
        self.turn();
    }

    fn tap(&mut self, key: u32) {
        self.down(key);
        self.up(key);
    }

    /// Alt held, Tab pressed and let go: the card is up (or pending).
    fn alt_tab(&mut self) {
        self.down(ALT);
        self.tap(TAB);
    }

    fn focused(&self) -> Option<Window> {
        self.harness.state.focused_window()
    }

    fn modal(&self) -> bool {
        self.harness.state.ui.is_modal()
    }

    fn draws(&mut self) -> bool {
        self.harness.state.ui.draws()
    }

    /// The window the selection is on.
    fn selected(&self) -> Option<Window> {
        let focused = self.harness.state.ui.widget_state()?.focused?;
        self.windows
            .iter()
            .find(|window| tile_id(&self.id_of(window)) == focused)
            .cloned()
    }

    /// The window's identifier in the toplevel list.
    fn id_of(&self, window: &Window) -> String {
        self.harness
            .state
            .capture
            .toplevels()
            .find(|toplevel| toplevel.window == window)
            .map(|toplevel| toplevel.identifier.to_string())
            .expect("the window is listed")
    }

    fn tile(&self, window: &Window) -> WidgetId {
        tile_id(&self.id_of(window))
    }

    /// Runs the IPC's `switch-window`.
    fn switch(&mut self, direction: &str) {
        let action = format!(r#"{{"switch-window":"{direction}"}}"#).parse().unwrap();
        let ActionStart::Done(done) = self.harness.state.run_action(&action, &ActionContext::bind()) else {
            panic!("switch-window answers at once");
        };
        done.expect("switch-window works");
        self.turn();
    }

    fn focus_window(&mut self, window: &Window) {
        let window = window.clone();
        self.harness
            .state
            .activate_window(&window, crate::workspace::ActivationSource::Bind);
        self.turn();
    }

    /// The titles of the windows the switcher would offer now, in order.
    fn offered(&mut self) -> Vec<String> {
        self.harness
            .state
            .switcher_entries()
            .into_iter()
            .map(|entry| entry.title)
            .collect()
    }
}

/// Makes the switcher appear at once (no delay to wait for), so that a test sees its card.
fn show_at_once(rig: &mut Rig) {
    rig.state().config.switcher.delay_ms = 0;
}

#[test]
fn a_quick_tap_flips_between_the_last_two_windows_and_never_draws_the_card() {
    let Some(mut rig) = Rig::new(3) else {
        return;
    };
    let _watchdog = Watchdog::new("a quick Alt+Tab");
    let (c, b, a) = (rig.windows[2].clone(), rig.windows[1].clone(), rig.windows[0].clone());
    assert_eq!(rig.focused(), Some(c.clone()));
    // The history, newest first: C, B, A.
    assert_eq!(rig.offered(), ["window 2", "window 1", "window 0"]);

    rig.alt_tab();
    assert!(rig.modal(), "the switcher holds the seat from the first Tab");
    assert!(!rig.draws(), "but it draws nothing before the delay is over");
    rig.up(ALT);
    assert!(!rig.modal());
    assert!(!rig.draws());
    assert_eq!(rig.focused(), Some(b.clone()));

    // Again: back to C. And a third time with the history [C, B, A]: B.
    rig.alt_tab();
    rig.up(ALT);
    assert_eq!(rig.focused(), Some(c.clone()));
    rig.alt_tab();
    rig.up(ALT);
    assert_eq!(rig.focused(), Some(b));
    assert_ne!(rig.focused(), Some(a));
}

#[test]
fn the_card_appears_after_the_delay_and_releasing_alt_focuses_the_selection() {
    let Some(mut rig) = Rig::new(3) else {
        return;
    };
    let _watchdog = Watchdog::new("Alt+Tab held");
    rig.state().config.switcher.delay_ms = 40;
    let (b, a) = (rig.windows[1].clone(), rig.windows[0].clone());

    rig.alt_tab();
    assert!(!rig.draws(), "before the delay");
    std::thread::sleep(Duration::from_millis(80));
    rig.turn();
    assert!(rig.draws(), "after it the card and the scrim are drawn");
    assert_eq!(rig.selected(), Some(b));

    // Tab again: the next window; the card stays while Alt is held.
    rig.tap(TAB);
    assert_eq!(rig.selected(), Some(a.clone()));
    assert!(rig.modal() && rig.draws());
    rig.up(ALT);
    assert!(!rig.modal() && !rig.draws(), "nothing of it is left to draw");
    assert_eq!(rig.focused(), Some(a));
}

#[test]
fn shift_tab_starts_from_the_oldest_window_and_wraps_around() {
    let Some(mut rig) = Rig::new(4) else {
        return;
    };
    show_at_once(&mut rig);
    let w: Vec<Window> = rig.windows.clone();
    rig.down(ALT);
    rig.down(SHIFT);
    rig.tap(TAB);
    assert_eq!(rig.selected(), Some(w[0].clone()), "the oldest");
    rig.tap(TAB);
    assert_eq!(rig.selected(), Some(w[1].clone()), "going back");
    rig.up(SHIFT);
    assert!(rig.modal(), "Shift alone does not confirm");
    rig.tap(TAB);
    assert_eq!(rig.selected(), Some(w[0].clone()), "forward again");
    // Past the oldest window forward wraps to the newest, the one that has the focus.
    rig.tap(TAB);
    assert_eq!(rig.selected(), Some(w[3].clone()), "wrapped around");
    rig.tap(TAB);
    rig.up(ALT);
    assert_eq!(rig.focused(), Some(w[2].clone()));
}

#[test]
fn escape_cancels_and_the_focus_stays_where_it_was() {
    let Some(mut rig) = Rig::new(3) else {
        return;
    };
    show_at_once(&mut rig);
    let c = rig.windows[2].clone();
    rig.alt_tab();
    assert!(rig.draws());
    rig.tap(ESCAPE);
    assert!(!rig.modal() && !rig.draws());
    assert_eq!(rig.focused(), Some(c.clone()));
    rig.up(ALT);
    assert_eq!(rig.focused(), Some(c), "the release of Alt after it changes nothing");
}

#[test]
fn a_window_that_closes_leaves_the_selection_on_the_tile_that_took_its_place() {
    let Some(mut rig) = Rig::new(4) else {
        return;
    };
    show_at_once(&mut rig);
    // History: 3, 2, 1, 0; the first step selects 2.
    rig.alt_tab();
    assert_eq!(rig.selected(), Some(rig.windows[2].clone()));
    let closing = rig.toplevels[2].take().unwrap();
    closing.destroy();
    rig.app.sync(&mut rig.harness);
    rig.turn();
    assert!(rig.modal(), "the switcher stays");
    assert_eq!(rig.selected(), Some(rig.windows[1].clone()), "the next one");
    // The window that went is not offered; the others are.
    assert_eq!(rig.offered(), ["window 3", "window 1", "window 0"]);
    rig.up(ALT);
    assert_eq!(rig.focused(), Some(rig.windows[1].clone()));
}

#[test]
fn nothing_opens_with_fewer_than_two_windows_or_when_disabled() {
    let Some(mut rig) = Rig::new(1) else {
        return;
    };
    show_at_once(&mut rig);
    rig.alt_tab();
    assert!(!rig.modal(), "one window: nothing to switch to");
    rig.up(ALT);
    let only = rig.windows[0].clone();
    assert_eq!(rig.focused(), Some(only));
    // One compositor at a time.
    drop(rig);

    let Some(mut rig) = Rig::new(0) else {
        return;
    };
    rig.alt_tab();
    assert!(!rig.modal(), "no window");
    rig.up(ALT);
    drop(rig);

    let Some(mut rig) = Rig::new(3) else {
        return;
    };
    rig.state().config.switcher.enabled = false;
    rig.switch("forward");
    assert!(!rig.modal(), "disabled: switch-window does nothing");
    rig.state().config.switcher.enabled = true;
    rig.switch("forward");
    assert!(rig.modal());
}

#[test]
fn switch_window_without_modifiers_stays_until_enter_and_follows_tab() {
    let Some(mut rig) = Rig::new(3) else {
        return;
    };
    // The default delay: with nothing to wait for the card shows at once all the same.
    rig.switch("forward");
    assert!(rig.modal() && rig.draws());
    assert_eq!(rig.selected(), Some(rig.windows[1].clone()));
    // The action again steps it.
    rig.switch("forward");
    assert_eq!(rig.selected(), Some(rig.windows[0].clone()));
    rig.switch("backward");
    assert_eq!(rig.selected(), Some(rig.windows[1].clone()));
    // Plain Tab and the arrows move it too.
    rig.tap(TAB);
    assert_eq!(rig.selected(), Some(rig.windows[0].clone()));
    rig.tap(RIGHT);
    assert_eq!(rig.selected(), Some(rig.windows[2].clone()), "wrapped");
    rig.tap(RIGHT);
    rig.tap(RETURN);
    assert!(!rig.modal());
    assert_eq!(rig.focused(), Some(rig.windows[1].clone()));
}

#[test]
fn a_minimized_window_is_offered_and_restored_when_chosen() {
    let Some(mut rig) = Rig::new(3) else {
        return;
    };
    let b = rig.windows[1].clone();
    rig.state().minimize_window(&b);
    rig.turn();
    assert!(rig.harness.state.is_minimized(&b));
    assert_eq!(rig.offered(), ["window 2", "window 1", "window 0"]);

    rig.alt_tab();
    rig.up(ALT);
    assert!(!rig.harness.state.is_minimized(&b), "restored");
    assert_eq!(rig.focused(), Some(b.clone()));

    // Without minimized windows in the offer the first step goes to the next window.
    rig.state().minimize_window(&b);
    rig.state().config.switcher.include_minimized = false;
    assert_eq!(rig.offered(), ["window 2", "window 0"]);
    rig.alt_tab();
    rig.up(ALT);
    assert_eq!(rig.focused(), Some(rig.windows[0].clone()));
}

#[test]
fn another_dialog_up_ignores_the_chords() {
    struct Blocker;
    impl Dialog for Blocker {
        fn layout(&self, _theme: &Theme, _state: &WidgetState, _host: Size<i32, Logical>) -> Frame {
            Frame::new(Size::default())
        }

        fn activate(&mut self, _id: WidgetId, _how: Activation, _now: Duration) -> Reaction {
            Reaction::Ignored
        }
    }

    let Some(mut rig) = Rig::new(3) else {
        return;
    };
    show_at_once(&mut rig);
    rig.state().ui_open(Modal::new(Blocker), ModalOwner::Polkit(1), None);
    assert!(rig.modal());
    rig.alt_tab();
    rig.switch("forward");
    let owners: Vec<ModalOwner> = rig.harness.state.ui.modals().map(|(owner, _)| owner.clone()).collect();
    assert_eq!(owners, [ModalOwner::Polkit(1)], "no switcher next to it");
}

#[test]
fn a_chord_that_is_not_alt_tab_confirms_when_its_own_modifier_comes_up() {
    let Some(mut rig) = Rig::new(3) else {
        return;
    };
    show_at_once(&mut rig);
    let config = rig.harness.state.config.clone();
    let mut config = config;
    config.switcher.forward = "Super+Tab".into();
    config.switcher.backward = "Super+Shift+Tab".into();
    (rig.harness.state.binds, rig.harness.state.switcher_binds) = compile_all_binds(&config);
    rig.down(SUPER);
    rig.tap(TAB);
    assert!(rig.modal() && rig.draws());
    rig.up(SUPER);
    assert!(!rig.modal());
    assert_eq!(rig.focused(), Some(rig.windows[1].clone()));
}

#[test]
fn holding_tab_repeats_the_chord_once_the_card_is_up() {
    let Some(mut rig) = Rig::new(3) else {
        return;
    };
    show_at_once(&mut rig);
    rig.down(ALT);
    rig.down(TAB);
    assert!(rig.modal());
    assert!(
        rig.harness.state.bind_repeat.is_repeating(),
        "armed after the card opened"
    );
    // The next press of Tab is a key of the open switcher's: it steps it, and repeats.
    rig.up(TAB);
    rig.down(TAB);
    assert!(rig.harness.state.bind_repeat.is_repeating());
    assert_eq!(rig.selected(), Some(rig.windows[0].clone()));
    rig.up(TAB);
    rig.up(ALT);
    assert!(!rig.modal());
}

#[test]
fn the_pointer_selects_by_moving_and_a_click_confirms() {
    let Some(mut rig) = Rig::new(4) else {
        return;
    };
    show_at_once(&mut rig);
    let _watchdog = Watchdog::new("the switcher's pointer");
    rig.alt_tab();
    assert_eq!(rig.selected(), Some(rig.windows[2].clone()));
    let target = rig.windows[0].clone();
    let id = rig.tile(&target);
    let at = rig.harness.state.ui.centre_of(id).expect("the tile is on the card");
    let host = rig.harness.state.ui.host().expect("a host output");
    let origin = rig.harness.state.space.output_geometry(&host).unwrap().loc.to_f64();
    rig.harness
        .state
        .pointer_motion_to(origin + at, 10, InputSource::Physical);
    rig.harness.dispatch();
    assert_eq!(rig.selected(), Some(target.clone()), "hover selects");
    assert_eq!(rig.harness.state.ui_cursor, Some(CursorIcon::Pointer));

    rig.harness
        .state
        .pointer_button(BTN_LEFT, ButtonState::Pressed, 11, InputSource::Physical);
    rig.harness
        .state
        .pointer_button(BTN_LEFT, ButtonState::Released, 12, InputSource::Physical);
    rig.harness.dispatch();
    assert!(!rig.modal(), "a click confirms");
    assert_eq!(rig.focused(), Some(target));
}

/// The close button on the tile under the pointer: the window is asked to close, the switcher
/// stays up with the keyboard, and the tile goes when the window has; what is selected then is
/// what Alt coming up switches to.
#[test]
fn the_close_button_of_a_tile_closes_its_window_and_the_switcher_stays() {
    use crate::ui::switcher::close_id;

    let Some(mut rig) = Rig::new(4) else {
        return;
    };
    show_at_once(&mut rig);
    let _watchdog = Watchdog::new("the switcher's close button");
    rig.alt_tab();
    let target = rig.windows[0].clone();
    let identifier = rig.id_of(&target);
    let host = rig.harness.state.ui.host().expect("a host output");
    let origin = rig.harness.state.space.output_geometry(&host).unwrap().loc.to_f64();
    // Onto the tile, then onto the button in its corner.
    let tile = rig.harness.state.ui.centre_of(tile_id(&identifier)).expect("the tile");
    rig.harness.state.pointer_motion_to(origin + tile, 10, InputSource::Physical);
    rig.harness.dispatch();
    let button = rig.harness.state.ui.centre_of(close_id(&identifier)).expect("its close button");
    assert_ne!(button, tile);
    rig.harness.state.pointer_motion_to(origin + button, 11, InputSource::Physical);
    rig.harness.dispatch();
    assert_eq!(rig.selected(), Some(target.clone()), "the button is a part of its tile");
    rig.harness
        .state
        .pointer_button(BTN_LEFT, ButtonState::Pressed, 12, InputSource::Physical);
    rig.harness
        .state
        .pointer_button(BTN_LEFT, ButtonState::Released, 13, InputSource::Physical);
    rig.harness.dispatch();
    rig.app.sync(&mut rig.harness);
    assert!(rig.modal(), "the switcher stays");
    let asked: Vec<bool> = rig
        .toplevels
        .iter()
        .map(|toplevel| toplevel.as_ref().unwrap().asked_to_close(&rig.app))
        .collect();
    assert_eq!(asked, [true, false, false, false], "that window was asked to close, and no other");
    // Asked is not gone: the tile is there until the window is.
    assert_eq!(rig.offered().len(), 4);
    rig.toplevels.remove(0).unwrap().destroy();
    rig.windows.remove(0);
    rig.app.sync(&mut rig.harness);
    rig.turn();
    assert!(rig.modal());
    assert_eq!(rig.offered(), ["window 3", "window 2", "window 1"]);
    let selected = rig.selected().expect("a tile is selected");
    assert_ne!(selected, target);
    rig.up(ALT);
    assert!(!rig.modal());
    assert_eq!(rig.focused(), Some(selected));
}

#[test]
fn a_pointer_resting_under_the_card_does_not_take_the_selection() {
    let Some(mut rig) = Rig::new(4) else {
        return;
    };
    show_at_once(&mut rig);
    // The pointer is where the card's tile will be: the middle of the output.
    let middle: Point<f64, Logical> = (960.0, 540.0).into();
    rig.harness.state.pointer_motion_to(middle, 5, InputSource::Physical);
    rig.alt_tab();
    assert!(rig.draws());
    assert_eq!(
        rig.selected(),
        Some(rig.windows[2].clone()),
        "the keyboard's choice stands"
    );
}

fn area_of(state: &Skarn, window: &Window) -> Option<Rectangle<i32, Logical>> {
    state.space.element_geometry(window)
}

#[test]
fn every_workspace_is_offered_with_scope_all_and_chosen_ones_are_shown() {
    let Some(mut rig) = Rig::new(2) else {
        return;
    };
    let run = |rig: &mut Rig, action: &str| {
        let action = action.parse().unwrap();
        let ActionStart::Done(done) = rig.harness.state.run_action(&action, &ActionContext::bind()) else {
            panic!("answers at once");
        };
        done.expect("the action works");
    };
    // A third window on workspace 2, then back to workspace 1.
    run(&mut rig, r#"{"focus-workspace": 2}"#);
    let mut other = rig.harness.connect();
    let toplevel = other.window(&mut rig.harness, 300, 200);
    toplevel.set_title("window 2");
    other.sync(&mut rig.harness);
    run(&mut rig, r#"{"focus-workspace": 1}"#);
    rig.turn();

    assert_eq!(
        rig.offered(),
        ["window 1", "window 0"],
        "the workspace the output shows"
    );
    rig.state().config.switcher.scope = crate::switcher::Scope::Output;
    assert_eq!(rig.offered().len(), 3, "every workspace on the output");
    rig.state().config.switcher.scope = crate::switcher::Scope::All;
    assert_eq!(rig.offered().len(), 3);

    show_at_once(&mut rig);
    rig.down(ALT);
    // Step until the window of workspace 2 is selected.
    for _ in 0..3 {
        rig.tap(TAB);
        let selected = rig.harness.state.ui.widget_state().and_then(|state| state.focused);
        let windows = rig.harness.state.switcher_entries();
        let on_two = windows.iter().find(|entry| entry.title == "window 2").unwrap();
        if selected == Some(tile_id(&on_two.identifier)) {
            break;
        }
    }
    rig.up(ALT);
    let shown = rig.harness.state.workspaces.set.focused_output().map(str::to_owned);
    assert_eq!(shown.as_deref(), Some("A"));
    let focused = rig.focused().expect("a window has the focus");
    assert_eq!(crate::window::title(&focused), "window 2");
    assert!(
        area_of(&rig.harness.state, &focused).is_some(),
        "its workspace is shown"
    );
}

#[test]
fn over_a_fullscreen_window_the_card_draws_only_while_shown_and_a_tap_draws_nothing() {
    let Some(mut rig) = Rig::new(3) else {
        return;
    };
    let _watchdog = Watchdog::new("the switcher over a fullscreen window");
    let (c, b) = (rig.windows[2].clone(), rig.windows[1].clone());
    rig.state().toggle_fullscreen(&c);
    rig.turn();
    let output = rig.harness.state.space.outputs().next().cloned().unwrap();
    assert_eq!(crate::shell::fullscreen_window(&output), Some(c.clone()));

    // A tap: the seat is held, but nothing of the switcher is ever drawn, so the fullscreen
    // window keeps the output to itself (and its direct scanout) while it is held. The window
    // the tap chose is above it once the focus moves: the fullscreen window stops covering.
    rig.alt_tab();
    assert!(rig.modal() && !rig.draws());
    assert_eq!(crate::shell::fullscreen_window(&output), Some(c.clone()), "covering while held");
    rig.up(ALT);
    assert!(!rig.modal() && !rig.draws());
    assert_eq!(rig.focused(), Some(b));
    assert_eq!(crate::shell::fullscreen_window(&output), None, "behind the window that was chosen");

    // Held past the delay: the card and the scrim are drawn over it; when they close nothing
    // is, and the output is drawn again at once (the scanout decision is the compositor's, per
    // frame, from what is drawn).
    rig.state().config.switcher.delay_ms = 20;
    rig.focus_window(&c);
    assert_eq!(crate::shell::fullscreen_window(&output), Some(c.clone()), "covering again when focused");
    rig.alt_tab();
    std::thread::sleep(Duration::from_millis(50));
    rig.turn();
    assert!(rig.draws(), "drawn over the fullscreen window");
    rig.up(ALT);
    assert!(!rig.draws(), "and gone with it");
}

#[test]
fn a_config_reload_changes_the_chords_and_the_switcher_at_once() {
    const CTRL: u32 = 37;
    let Some(mut rig) = Rig::new(3) else {
        return;
    };
    show_at_once(&mut rig);
    let reload = |rig: &mut Rig, text: &str| {
        let config = crate::config::parse(text).unwrap();
        rig.harness.state.apply_input_config(&config);
        rig.harness.state.config = config;
    };

    reload(
        &mut rig,
        "[switcher]\nforward = \"Ctrl+Tab\"\nbackward = \"Ctrl+Shift+Tab\"\ndelay_ms = 0\n",
    );
    rig.alt_tab();
    assert!(!rig.modal(), "Alt+Tab is not the switcher's any more");
    rig.up(ALT);
    rig.down(CTRL);
    rig.tap(TAB);
    assert!(rig.modal() && rig.draws(), "Ctrl+Tab is");
    rig.up(CTRL);
    assert!(!rig.modal());
    assert_eq!(rig.focused(), Some(rig.windows[1].clone()));

    reload(&mut rig, "[switcher]\nenabled = false\n");
    rig.down(CTRL);
    rig.tap(TAB);
    assert!(!rig.modal(), "disabled: no chord opens it");
    rig.up(CTRL);

    reload(&mut rig, "");
    rig.alt_tab();
    assert!(rig.modal(), "and the defaults are back");
    rig.up(ALT);
}
