//! Windows kept on top, windows on every workspace, and windows opened by rule.
//!
//! **Always on top** (`set-window-always-on-top`, the window menu, a rule's `open_on_top`). A
//! window so marked, and its dialogs, lie above every window that is not, whatever is focused or
//! raised. Smithay's space keeps one stack and raises on every mapping, and windows are raised
//! from many places (a focus, a workspace coming up, a snap, an X client's request), so the
//! order is not defended at each of them: once per turn of the loop ([`Skarn::on_top_refresh`])
//! the stack is looked at, and when a window that is not on top lies above one that is, the
//! on-top windows are raised again in their own order, with the menus of X clients after them.
//! A fullscreen window that covers its output covers it whole, as it covers the panel
//! ([`crate::covering`]): what stays on top comes back when something else has the focus.
//!
//! **Pinned** (`set-window-pinned`, the window menu, a rule's `open_pinned`). A window belongs
//! to one workspace; a pinned one changes it whenever its output shows another, before the old
//! one is hidden ([`Skarn::carry_pinned`]), so it never leaves the screen and does not slide
//! with the workspaces. Its dialogs go along. A fullscreen window stays where it is: fullscreen
//! is a workspace's. Special workspaces are shown over a workspace, not instead of one, and
//! carry nothing.
//!
//! **Opening by rule** ([`crate::effects::opening`]). The `open_*` keys of the window rules that
//! match a window are applied once: when a Wayland window commits for the first time (it has
//! said its application id and its title, and has no size yet, so its first configure carries
//! the rule's), when an X11 window asks to be mapped. The position waits for the window's first
//! picture, which is when its frame has a size to place.

use smithay::{
    desktop::Window,
    utils::{Logical, Point, Size},
};
use tracing::{debug, warn};

use crate::{
    effects::{
        opening::{self, OpenFields},
        rules::{resolve_opening, WindowUses},
    },
    hooks::WindowChange,
    state::Skarn,
    window as win,
    workspace::{
        model::{Change, WorkspaceId},
        reference::WorkspaceTarget,
    },
};

/// Whether the stack `on_top` describes (bottom to top; `Some(true)` on top, `Some(false)` not,
/// `None` for what takes no part: an X client's menus) has a window that is not on top above one
/// that is.
pub fn out_of_order(on_top: impl IntoIterator<Item = Option<bool>>) -> bool {
    let mut seen_top = false;
    for kept in on_top.into_iter().flatten() {
        if kept {
            seen_top = true;
        } else if seen_top {
            return true;
        }
    }
    false
}

impl Skarn {
    /// Keeps `window` above the windows that are not kept so (`on`), or lets it back among them;
    /// `true` when that changed it.
    pub(crate) fn set_window_on_top(&mut self, window: &Window, on: bool) -> bool {
        if !win::set_on_top(window, on) {
            return false;
        }
        debug!(on, title = win::title(window), "a window's always-on-top mark changed");
        self.on_top_any |= on;
        self.on_window_changed(window, WindowChange::PLACEMENT);
        self.on_top_refresh();
        self.schedule_repaint_all();
        true
    }

    /// Puts `window` on every workspace of its output (`on`), or leaves it on the one it is on;
    /// `true` when that changed it. A window pinned on a workspace that is not shown comes to
    /// the one its output shows.
    pub(crate) fn set_window_pinned(&mut self, window: &Window, on: bool) -> bool {
        if !win::set_pinned(window, on) {
            return false;
        }
        debug!(on, title = win::title(window), "a window's pin changed");
        self.on_window_changed(window, WindowChange::PLACEMENT);
        if on {
            let set = &self.workspaces.set;
            let shown = set
                .workspace_of(window)
                .filter(|id| !set.is_visible(*id))
                .and_then(|id| set.get(id))
                .filter(|ws| !ws.is_special())
                .and_then(|ws| ws.output.as_deref())
                .and_then(|output| set.slot(output))
                .map(|slot| slot.active);
            if let Some(active) = shown {
                if let Err(err) = self.move_window_to_workspace(window, &WorkspaceTarget::Id(active), false) {
                    debug!("a pinned window stays on its hidden workspace: {err:?}");
                }
            }
        }
        true
    }

    /// Whether `window` stays above the others: it is marked, or a window it is a dialog of is,
    /// however far up (a dialog lies over its window wherever that is).
    pub(crate) fn stays_on_top(&self, window: &Window) -> bool {
        let mut current = window.clone();
        for _ in 0..8 {
            if win::is_on_top(&current) {
                return true;
            }
            match self.window_parent(&current) {
                Some(parent) if parent != current => current = parent,
                _ => return false,
            }
        }
        false
    }

    /// Once per turn: the windows kept on top are above the others again, if something raised
    /// one of the others over them (see the [module docs](self)).
    pub(crate) fn on_top_refresh(&mut self) {
        if !self.on_top_any {
            return;
        }
        let stack: Vec<Window> = self.space.elements().cloned().collect();
        if !stack.iter().any(win::is_on_top) {
            // None on screen: none left at all, unless one waits on a hidden workspace.
            let any = self.managed_windows().any(win::is_on_top);
            self.on_top_any = any;
            return;
        }
        let kept: Vec<Option<bool>> = stack
            .iter()
            .map(|window| (!win::is_override_redirect(window)).then(|| self.stays_on_top(window)))
            .collect();
        if !out_of_order(kept.iter().copied()) {
            return;
        }
        // The on-top windows in their own order, then what was never part of the order.
        let raised: Vec<&Window> = stack
            .iter()
            .zip(&kept)
            .filter(|(_, kept)| **kept == Some(true))
            .chain(stack.iter().zip(&kept).filter(|(_, kept)| kept.is_none()))
            .map(|(window, _)| window)
            .collect();
        for window in &raised {
            self.space.raise_element(window, false);
        }
        for window in &raised {
            self.raise_x11_window(window);
        }
        self.refresh_pointer_focus();
        self.schedule_repaint_all();
    }

    /// A batch of workspace changes is about to be applied: for every output that hides one
    /// regular workspace and shows another, the pinned windows of the one join the other, with
    /// their dialogs, and the moves are returned to be applied with the batch. The model has them
    /// in the shown workspace before the old one is hidden, so the hiding leaves them on screen.
    pub(crate) fn carry_pinned(&mut self, changes: &[Change<Window>]) -> Vec<Change<Window>> {
        let mut moves = Vec::new();
        let regular = |id: WorkspaceId| self.workspaces.set.get(id).is_some_and(|ws| !ws.is_special());
        let pairs: Vec<(WorkspaceId, WorkspaceId, String)> = changes
            .iter()
            .filter_map(|change| match change {
                Change::Hide { workspace, output } if regular(*workspace) => Some((*workspace, output)),
                _ => None,
            })
            .filter_map(|(from, output)| {
                let to = changes.iter().find_map(|change| match change {
                    Change::Show { workspace, output: shown_on } if shown_on == output && regular(*workspace) => {
                        Some(*workspace)
                    }
                    _ => None,
                })?;
                (from != to).then(|| (from, to, output.clone()))
            })
            .collect();
        for (from, to, output) in pairs {
            let set = &self.workspaces.set;
            let Some(ws) = set.get(from) else {
                continue;
            };
            let members: Vec<Window> = ws.members.iter().map(|member| member.window.clone()).collect();
            let pinned: Vec<Window> = members
                .iter()
                .filter(|window| win::is_pinned(window) && !win::is_fullscreen(window))
                .cloned()
                .collect();
            if pinned.is_empty() {
                continue;
            }
            let origin = set.output_area(&output).map(|area| area.loc).unwrap_or_default();
            // Each pinned window with its dialogs, in the order of the stack so that they come
            // up in it.
            let mut family: Vec<Window> = Vec::new();
            for window in &pinned {
                for member in self.window_family(window) {
                    if members.contains(&member) && !family.contains(&member) {
                        family.push(member);
                    }
                }
            }
            let stacked: Vec<Window> = self.space.elements().filter(|shown| family.contains(shown)).cloned().collect();
            let hidden = family.iter().filter(|window| !stacked.contains(window)).cloned();
            let carried: Vec<(Window, Point<i32, Logical>)> = hidden
                .chain(stacked.iter().cloned())
                .map(|window| {
                    let offset = self
                        .space
                        .element_location(&window)
                        .map(|location| location - origin)
                        .unwrap_or_default();
                    (window, offset)
                })
                .collect();
            let carried = self.workspaces.set.carry(&carried, from, to);
            for change in &carried {
                let Change::Moved { window, .. } = change else {
                    continue;
                };
                if stacked.contains(window) {
                    // It is shown again with its new workspace, from an offset on the output:
                    // the geometry it returns to is kept the same way meanwhile, as for a
                    // window that was hidden.
                    crate::shell::shift_saved_geometry(window, Point::default() - origin);
                    // And it holds still if the output slides.
                    self.anim.hold_still(&output, window.clone());
                }
            }
            moves.extend(carried);
        }
        moves
    }

    /// The `open_*` keys of the window rules that match `window`, applied but for the position
    /// (see the [module docs](self)); what they were. Called once per window.
    pub(crate) fn open_by_rule(&mut self, window: &Window) -> OpenFields {
        if !self.effects.rules().has_openings() {
            return OpenFields::default();
        }
        let subject = self.window_subject(window, WindowUses::all());
        let open = resolve_opening(self.effects.rules(), &subject);
        if open.is_empty() {
            return open;
        }
        debug!(app_id = subject.app_id, title = subject.title, rules = open.describe(), "a window opens by rule");
        // Where: a dialog opens with the window it belongs to.
        if win::transient_parent(window).is_none() {
            let target = match (&open.workspace, &open.output) {
                (Some(workspace), _) => Some(WorkspaceTarget::Ref(workspace.clone())),
                (None, Some(output)) => {
                    let active = self.workspaces.set.slot(output).map(|slot| slot.active);
                    if active.is_none() {
                        debug!(output, "open_output names no output that is on: the window opens where it would");
                    }
                    active.map(WorkspaceTarget::Id)
                }
                (None, None) => None,
            };
            if let Some(target) = target {
                if let Err(err) = self.move_window_to_workspace(window, &target, false) {
                    warn!("a window rule's workspace could not take the window: {err:?}");
                }
            }
        }
        if open.on_top == Some(true) {
            self.set_window_on_top(window, true);
        }
        if open.pinned == Some(true) {
            self.set_window_pinned(window, true);
        }
        if open.focus == Some(false) {
            crate::shell::open_without_focus(window);
        }
        if let Some(size) = open.size {
            if let Some(area) = self.window_work_area(window) {
                let client = self.client_size_for_open(window, size, area.size);
                let location = self.window_location(window).unwrap_or(area.loc);
                win::set_size(window, Some(client), Some(smithay::utils::Rectangle::new(location, client)));
            }
        }
        if open.fullscreen == Some(true) {
            self.fullscreen_window_request(window, None);
        } else if open.maximized == Some(true) {
            self.maximize_window(window);
        }
        crate::shell::set_open_position(window, open.position);
        open
    }

    /// The client size that gives `window` a frame of `size` in a work area of `area`: the frame
    /// less the titlebar and the border Skarn draws for it, or all of it when the client draws
    /// its own.
    fn client_size_for_open(&self, window: &Window, size: opening::OpenSize, area: Size<i32, Logical>) -> Size<i32, Logical> {
        let frame = opening::frame_size(size, area, Size::from((1, 1)));
        if win::wants_decorations(window) {
            crate::decor::client_size_for_frame(self.decorations.config(), frame, false)
        } else {
            frame
        }
    }

    /// The first picture of `window` is here: its frame goes where the rules that opened it said
    /// (`open_position`), and `true`; `false` when none did, or it opened maximized or
    /// fullscreen, which is a place of its own.
    pub(crate) fn place_by_rule(&mut self, window: &Window) -> bool {
        let Some(position) = crate::shell::take_open_position(window) else {
            return false;
        };
        if win::is_fullscreen(window) || win::is_maximized(window) {
            return false;
        }
        let Some(area) = self.window_work_area(window) else {
            return false;
        };
        let (frame, offset) = self.frame_size_and_offset(window);
        let corner = opening::frame_position(position, frame, area);
        self.map_window(window, corner + offset, false);
        self.configure_x11_from_space(window);
        true
    }
}

#[cfg(test)]
mod tests {
    use smithay::{
        reexports::wayland_server::Resource,
        utils::SERIAL_COUNTER,
        wayland::seat::WaylandFocus,
    };

    use super::*;
    use crate::{
        input::seat_tests::{App, Harness, Toplevel, Watchdog},
        ipc::actions::{ActionContext, ActionStart},
    };

    #[test]
    fn the_stack_is_out_of_order_when_something_lies_over_what_stays_on_top() {
        let order = |stack: &[Option<bool>]| out_of_order(stack.iter().copied());
        assert!(!order(&[]));
        assert!(!order(&[Some(false), Some(false)]));
        assert!(!order(&[Some(false), Some(true), Some(true)]));
        assert!(!order(&[Some(true)]));
        assert!(order(&[Some(true), Some(false)]));
        assert!(order(&[Some(false), Some(true), Some(false), Some(true)]));
        // An X client's menu is no part of the order, wherever it lies.
        assert!(!order(&[Some(false), None, Some(true), None]));
        assert!(order(&[Some(true), None, Some(false)]));
    }

    fn window_of(state: &Skarn, toplevel: &Toplevel) -> Window {
        let id = wayland_client::Proxy::id(&toplevel.surface).protocol_id();
        state
            .managed_windows()
            .find(|window| window.wl_surface().is_some_and(|surface| surface.id().protocol_id() == id))
            .cloned()
            .expect("the window is managed")
    }

    fn open(harness: &mut Harness, app: &mut App) -> Window {
        let toplevel = app.window(harness, 300, 200);
        window_of(&harness.state, &toplevel)
    }

    fn open_as(harness: &mut Harness, app: &mut App, app_id: &str) -> Window {
        let toplevel = app.window_of_app(harness, app_id, 300, 200);
        window_of(&harness.state, &toplevel)
    }

    fn run(harness: &mut Harness, action: &str) {
        let action: skarn_ipc::Action = action.parse().expect("a valid action");
        match harness.state.run_action(&action, &ActionContext::bind()) {
            ActionStart::Done(Ok(_)) => {}
            ActionStart::Done(Err(err)) => panic!("{action}: {}", err.code.as_str()),
            ActionStart::Pending(_) => panic!("{action} answers at once"),
        }
    }

    /// What a turn of the loop does after the events: the workspaces, then the stack.
    fn turn(harness: &mut Harness) {
        harness.state.workspace_refresh();
        harness.state.on_top_refresh();
    }

    fn top(state: &Skarn) -> Window {
        state.space.elements().last().cloned().expect("a window on screen")
    }

    fn shown(state: &Skarn, window: &Window) -> bool {
        state.space.elements().any(|element| element == window)
    }

    fn workspace(state: &Skarn, window: &Window) -> String {
        let set = &state.workspaces.set;
        let ws = set.workspace_of(window).and_then(|id| set.get(id)).expect("a member");
        ws.reference().to_string()
    }

    fn check(state: &Skarn) {
        if let Err(err) = state.workspaces.set.check() {
            panic!("{err}\n{:#?}", state.workspaces.set);
        }
    }

    #[test]
    fn a_window_kept_on_top_lies_over_what_is_focused_and_raised() {
        let _watchdog = Watchdog::new("always on top");
        let Some(mut harness) = Harness::new() else {
            return;
        };
        harness.add_output("A", (1920, 1080), (0, 0));
        let mut app = harness.connect();
        let (video, editor, terminal) =
            (open(&mut harness, &mut app), open(&mut harness, &mut app), open(&mut harness, &mut app));
        assert_eq!(top(&harness.state), terminal);
        assert!(!harness.state.on_top_any);

        // The action names the focused window; here, the one it is told.
        harness.state.focus_window(&video, SERIAL_COUNTER.next_serial());
        run(&mut harness, "set-window-always-on-top");
        assert!(win::is_on_top(&video) && harness.state.on_top_any);
        // Whatever takes the keyboard and comes up, it lies under the one kept on top.
        for window in [&editor, &terminal, &editor] {
            harness.state.focus_window(window, SERIAL_COUNTER.next_serial());
            turn(&mut harness);
            let stack: Vec<Window> = harness.state.space.elements().cloned().collect();
            assert_eq!(stack.last(), Some(&video));
            assert_eq!(&stack[stack.len() - 2], window, "the focused window is the top of the others");
            assert_eq!(harness.state.focused_window().as_ref(), Some(window), "and keeps the keyboard");
        }
        // A new window opens under it too.
        let late = open(&mut harness, &mut app);
        turn(&mut harness);
        assert_eq!(top(&harness.state), video);
        assert!(shown(&harness.state, &late));
        // Two of them keep their own order.
        assert!(harness.state.set_window_on_top(&terminal, true));
        assert!(!harness.state.set_window_on_top(&terminal, true), "nothing changed the second time");
        harness.state.focus_window(&terminal, SERIAL_COUNTER.next_serial());
        harness.state.focus_window(&editor, SERIAL_COUNTER.next_serial());
        turn(&mut harness);
        let stack: Vec<Window> = harness.state.space.elements().cloned().collect();
        assert_eq!(stack[stack.len() - 2..], [video.clone(), terminal.clone()]);

        // Let go, they are windows like the others, and the stack is not looked at any more.
        harness.state.focus_window(&video, SERIAL_COUNTER.next_serial());
        run(&mut harness, r#"{"set-window-always-on-top": "off"}"#);
        assert!(!win::is_on_top(&video));
        harness.state.set_window_on_top(&terminal, false);
        harness.state.focus_window(&editor, SERIAL_COUNTER.next_serial());
        turn(&mut harness);
        assert_eq!(top(&harness.state), editor);
        assert!(!harness.state.on_top_any);
    }

    #[test]
    fn a_pinned_window_is_on_the_workspace_its_output_shows() {
        let _watchdog = Watchdog::new("pinned windows");
        let Some(mut harness) = Harness::new() else {
            return;
        };
        harness.add_output("A", (1920, 1080), (0, 0));
        harness.add_output("B", (1920, 1080), (1920, 0));
        let mut app = harness.connect();
        // Both open on A's workspace 1.
        let (notes, editor) = (open(&mut harness, &mut app), open(&mut harness, &mut app));
        harness.state.focus_window(&notes, SERIAL_COUNTER.next_serial());
        run(&mut harness, "set-window-pinned");
        assert!(win::is_pinned(&notes));
        let place = harness.state.space.element_location(&notes).expect("on screen");

        run(&mut harness, r#"{"focus-workspace": 5}"#);
        turn(&mut harness);
        check(&harness.state);
        assert_eq!(workspace(&harness.state, &notes), "5");
        assert_eq!(harness.state.space.element_location(&notes), Some(place), "it did not move");
        assert_eq!(workspace(&harness.state, &editor), "1");
        assert!(!shown(&harness.state, &editor));
        // Alone on the workspace, it has the keyboard.
        assert_eq!(harness.state.focused_window().as_ref(), Some(&notes));

        run(&mut harness, r#"{"focus-workspace": 1}"#);
        turn(&mut harness);
        check(&harness.state);
        assert_eq!(workspace(&harness.state, &notes), "1");
        assert_eq!(harness.state.space.element_location(&notes), Some(place));
        assert!(shown(&harness.state, &editor));

        // Sent to the other output it is pinned there: A's switches leave it alone, B's take it.
        run(&mut harness, r#"{"move-window-to-output": "B"}"#);
        turn(&mut harness);
        let on_b = harness.state.space.element_location(&notes).expect("on screen");
        assert!(on_b.x >= 1920, "{on_b:?}");
        let before = workspace(&harness.state, &notes);
        harness.state.focus_window(&editor, SERIAL_COUNTER.next_serial());
        run(&mut harness, r#"{"focus-workspace": 5}"#);
        turn(&mut harness);
        assert_eq!(workspace(&harness.state, &notes), before);
        assert_eq!(harness.state.space.element_location(&notes), Some(on_b));
        // Maximized on B, then B shows another workspace: where it returns to is still on B.
        harness.state.focus_window(&notes, SERIAL_COUNTER.next_serial());
        run(&mut harness, "maximize-window");
        run(&mut harness, r#"{"focus-workspace": 7}"#);
        turn(&mut harness);
        check(&harness.state);
        assert_eq!(workspace(&harness.state, &notes), "7");
        assert!(win::is_maximized(&notes) || win::is_maximized_pending(&notes));
        // (The test's client does not draw again, so the maximize is still the pending state.)
        harness.state.unmaximize_window(&notes);
        assert_eq!(harness.state.space.element_location(&notes), Some(on_b), "back where it was on B");

        // Unpinned, it stays behind like any window.
        run(&mut harness, r#"{"set-window-pinned": "off"}"#);
        run(&mut harness, r#"{"focus-workspace": 8}"#);
        turn(&mut harness);
        check(&harness.state);
        assert_eq!(workspace(&harness.state, &notes), "7");
        assert!(!shown(&harness.state, &notes));
        // Pinned while its workspace is hidden, it comes to the one its output shows.
        assert!(harness.state.set_window_pinned(&notes, true));
        turn(&mut harness);
        check(&harness.state);
        assert_eq!(workspace(&harness.state, &notes), "8");
        assert!(shown(&harness.state, &notes));
    }

    #[test]
    fn the_rules_open_a_window_where_and_how_they_say() {
        let _watchdog = Watchdog::new("opening by rule");
        let Some(mut harness) = Harness::new() else {
            return;
        };
        harness.add_output("A", (1920, 1080), (0, 0));
        harness.add_output("B", (1920, 1080), (1920, 0));
        let rules = crate::config::parse(
            r#"
            [[window_rule]]
            app_id = "mail"
            open_workspace = 9
            open_focus = false

            [[window_rule]]
            app_id = "player"
            open_output = "B"
            open_size = "50%x400"
            open_position = "100%,100%"
            open_on_top = true
            open_pinned = true

            [[window_rule]]
            app_id = "viewer"
            open_maximized = true

            [[window_rule]]
            app_id = "quiet"
            open_position = "0,0"
            open_focus = false
            "#,
        )
        .expect("the rules parse");
        harness.state.effects_apply_config(&rules);
        let mut app = harness.connect();
        let plain = open(&mut harness, &mut app);
        assert_eq!(harness.state.focused_window().as_ref(), Some(&plain));
        assert_eq!(workspace(&harness.state, &plain), "1");

        // On a workspace that is not shown, which stays so, and the keyboard stays where it is.
        let mail = open_as(&mut harness, &mut app, "mail");
        turn(&mut harness);
        check(&harness.state);
        assert_eq!(workspace(&harness.state, &mail), "9");
        assert!(!shown(&harness.state, &mail));
        assert_eq!(harness.state.focused_window().as_ref(), Some(&plain));
        assert_eq!(workspace(&harness.state, &plain), "1");

        // On the other output, in its bottom right corner, at the size asked for, on top and
        // pinned.
        let player = open_as(&mut harness, &mut app, "player");
        turn(&mut harness);
        check(&harness.state);
        assert_eq!(workspace(&harness.state, &player), "2", "what B shows");
        let asked = player.toplevel().expect("a Wayland window").with_committed_state(|state| state.and_then(|state| state.size));
        let (frame, offset) = harness.state.frame_size_and_offset(&player);
        let decoration = (frame.w - player.geometry().size.w, frame.h - player.geometry().size.h);
        assert_eq!(asked, Some(Size::from((960 - decoration.0, 400 - decoration.1))), "a frame of half the output by 400");
        let area = harness.state.window_work_area(&player).expect("B's work area");
        let corner = harness.state.space.element_location(&player).expect("on screen") - offset;
        assert_eq!(
            (corner.x + frame.w, corner.y + frame.h),
            (area.loc.x + area.size.w, area.loc.y + area.size.h),
            "its frame ends in the corner"
        );
        assert!(win::is_on_top(&player) && win::is_pinned(&player));

        // Maximized from its first picture.
        let viewer = open_as(&mut harness, &mut app, "viewer");
        turn(&mut harness);
        assert!(win::is_maximized(&viewer) || win::is_maximized_pending(&viewer));
        assert_eq!(harness.state.focused_window().as_ref(), Some(&viewer), "and focused as a window that opens is");

        // In a corner, without the keyboard.
        let quiet = open_as(&mut harness, &mut app, "quiet");
        turn(&mut harness);
        let (_, offset) = harness.state.frame_size_and_offset(&quiet);
        let area = harness.state.window_work_area(&quiet).expect("a work area");
        assert_eq!(harness.state.space.element_location(&quiet).map(|at| at - offset), Some(area.loc));
        assert_eq!(harness.state.focused_window().as_ref(), Some(&viewer));
        // The rules are asked once: a window that changes what it is stays where it is.
        assert_eq!(workspace(&harness.state, &plain), "1");
    }
}
