//! Which fullscreen window covers its output (see `docs/design/fullscreen-focus.md`).
//!
//! The fullscreen cache of an output ([`crate::shell::fullscreen_window`]) names the window that
//! covers it: the fullscreen window of what the output shows on top, while no other window of
//! the output has the focus after it. A fullscreen window that does not cover is a window of the
//! stack like any other, still fullscreen-sized and running; what took the focus is drawn over
//! it, with the panel and the wallpaper, and it covers again once it is focused again.
//! `[general] fullscreen_unfocus` picks what happens instead: `"minimize"` hides it, `"keep"`
//! lets it cover whatever has the focus.

use smithay::{desktop::Window, utils::IsAlive};
use tracing::debug;

use crate::{
    config::FullscreenUnfocus,
    state::Skarn,
    window::{self as win},
};

/// A window of a fullscreen window's workspace, as far as covering goes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Ranked {
    /// The window's focus stamp ([`win::focus_stamp`]).
    pub stamp: u64,
    /// The window is the fullscreen window or one of its transient descendants.
    pub family: bool,
}

/// Whether a fullscreen window covers its output: its family (the window and its dialogs) took
/// the focus, or went fullscreen (`cover_stamp`), after every other window of the workspace did.
/// A window nothing focused (stamp 0) never uncovers it, nor does a focus that is no window's
/// (a layer surface, a panel popup, a dialog of the UI), which stamps nothing.
pub fn covers(cover_stamp: u64, windows: &[Ranked]) -> bool {
    let rank = windows
        .iter()
        .filter(|window| window.family)
        .map(|window| window.stamp)
        .fold(cover_stamp, u64::max);
    windows
        .iter()
        .filter(|window| !window.family)
        .all(|window| window.stamp <= rank)
}

impl Skarn {
    /// Sets the fullscreen cache of output `name` (read by the renderer, VRR, hit testing and
    /// the panel) from the workspace model and the focus: the fullscreen window of the workspace
    /// the output shows on top (the special one when one is shown, whose lack of one leaves the
    /// output composited normally), when it covers ([`covers`]).
    pub(crate) fn refresh_covering(&mut self, name: &str) {
        let Some(output) = self.output_named(name) else {
            return;
        };
        let policy = self.config.general.fullscreen_unfocus;
        let set = &self.workspaces.set;
        let workspace = set
            .slot(name)
            .map(|slot| slot.special.unwrap_or(slot.active))
            .and_then(|id| set.get(id));
        let fullscreen = workspace
            .and_then(|ws| ws.fullscreen.clone())
            .filter(|window| self.space.elements().any(|shown| shown == window));
        let mut covering = None;
        let mut raise = None;
        let mut minimize = None;
        if let (Some(window), Some(ws)) = (fullscreen, workspace) {
            let on_screen: Vec<&Window> = ws
                .members
                .iter()
                .filter(|member| {
                    member.parked.is_none() && !win::is_override_redirect(&member.window)
                })
                .map(|member| &member.window)
                .collect();
            let stack: Vec<Window> = self
                .space
                .elements()
                .filter(|shown| on_screen.contains(shown))
                .cloned()
                .collect();
            let family = win::transient_descendants(&stack, &window, win::transient_parent_window);
            let ranked: Vec<Ranked> = stack
                .iter()
                .map(|member| Ranked {
                    stamp: win::focus_stamp(member),
                    family: *member == window || family.contains(member),
                })
                .collect();
            if policy == FullscreenUnfocus::Keep || covers(win::cover_stamp(&window), &ranked) {
                covering = Some(window);
            } else {
                // What took the focus has to be seen: above the fullscreen window.
                let top = stack
                    .iter()
                    .zip(&ranked)
                    .filter(|(_, ranked)| !ranked.family)
                    .max_by_key(|(_, ranked)| ranked.stamp)
                    .map(|(member, _)| member.clone());
                let position = |target: &Window| stack.iter().position(|member| member == target);
                raise = top.filter(|top| position(top) < position(&window));
                if policy == FullscreenUnfocus::Minimize {
                    minimize = Some(window);
                }
            }
        }
        let previous = crate::shell::fullscreen_window(&output);
        if crate::shell::set_fullscreen_cache(&output, covering.clone()) {
            debug!(
                output = name,
                covering = covering.as_ref().map(win::title),
                "the covering window changed"
            );
            // The swapchain buffers are stale after direct scanout: force a full redraw.
            self.backend.reset_buffers(&output);
            if let Some(previous) = previous.filter(|previous| covering.as_ref() != Some(previous))
            {
                self.release_pointer_constraint_of(&previous);
            }
            self.ipc.touch(skarn_ipc::Topic::Outputs);
            self.panel_desk_dirty();
            // Hit testing changed under a pointer that did not move; a constraint of the window
            // that covers again takes effect.
            self.refresh_pointer_focus();
            self.schedule_repaint_all();
        }
        if let Some(window) = raise {
            self.raise_window(&window);
        }
        if let Some(window) = minimize {
            // The keyboard may be locked by the focus report that brought us here.
            if !self.defer_while_keyboard_busy({
                let window = window.clone();
                move |state| state.minimize_for_focus(&window)
            }) {
                self.minimize_for_focus(&window);
            }
        }
    }

    /// [`Skarn::refresh_covering`] for every output.
    pub(crate) fn refresh_covering_all(&mut self) {
        let names: Vec<String> = self.space.outputs().map(|output| output.name()).collect();
        for name in names {
            self.refresh_covering(&name);
        }
    }

    /// `[general] fullscreen_unfocus = "minimize"`: hides `window`, which stopped covering, to
    /// bring it back fullscreen when it is restored. Not when it covers again by now.
    fn minimize_for_focus(&mut self, window: &Window) {
        if !window.alive() || !self.is_fullscreen_in_model(window) || self.is_minimized(window) {
            return;
        }
        let covering = self
            .space
            .outputs()
            .any(|output| crate::shell::fullscreen_window(output).as_ref() == Some(window));
        if covering {
            return;
        }
        self.minimize_window(window);
        if let Some(minimized) = self
            .minimized
            .iter_mut()
            .find(|minimized| minimized.window == *window)
        {
            minimized.refullscreen = true;
        }
    }

    /// Lets a pointer lock or confinement of `window` go: it is not the window the user plays
    /// in any more.
    fn release_pointer_constraint_of(&mut self, window: &Window) {
        let Some(surface) = self.pointer.current_focus() else {
            return;
        };
        if self.window_for_surface_tree(&surface).as_ref() != Some(window) {
            return;
        }
        let pointer = self.pointer.clone();
        smithay::wayland::pointer_constraints::with_pointer_constraint(
            &surface,
            &pointer,
            |constraint| {
                if let Some(constraint) = constraint.filter(|constraint| constraint.is_active()) {
                    constraint.deactivate();
                }
            },
        );
    }

    /// Whether the workspace model has `window` fullscreen (its configure may not be out yet).
    pub(crate) fn is_fullscreen_in_model(&self, window: &Window) -> bool {
        let set = &self.workspaces.set;
        set.workspace_of(window)
            .and_then(|id| set.get(id))
            .is_some_and(|ws| ws.fullscreen.as_ref() == Some(window))
    }

    /// Whether some output shows a fullscreen window that covers it now (the fullscreen cache,
    /// [`crate::shell::fullscreen_window`]); one that was left behind by another window's focus
    /// does not count.
    pub(crate) fn any_fullscreen_covering(&self) -> bool {
        self.space
            .outputs()
            .any(|output| crate::shell::fullscreen_window(output).is_some())
    }

    /// Whether `window` is fullscreen but does not cover its output now: a pointer constraint
    /// of it stays inactive then.
    pub(crate) fn is_uncovered_fullscreen(&self, window: &Window) -> bool {
        self.is_fullscreen_in_model(window)
            && !self
                .space
                .outputs()
                .any(|output| crate::shell::fullscreen_window(output).as_ref() == Some(window))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ranked(stamp: u64, family: bool) -> Ranked {
        Ranked { stamp, family }
    }

    #[test]
    fn a_fullscreen_window_alone_covers() {
        assert!(covers(0, &[ranked(0, true)]));
        assert!(covers(7, &[ranked(3, true)]));
    }

    #[test]
    fn a_window_focused_after_it_uncovers_it_and_refocusing_it_covers_again() {
        // A (family) focused at 4, B focused at 5.
        assert!(!covers(1, &[ranked(4, true), ranked(5, false)]));
        // A focused again at 6.
        assert!(covers(1, &[ranked(6, true), ranked(5, false)]));
    }

    #[test]
    fn going_fullscreen_covers_over_windows_focused_before() {
        assert!(covers(9, &[ranked(0, true), ranked(5, false)]));
        assert!(!covers(9, &[ranked(0, true), ranked(10, false)]));
    }

    #[test]
    fn a_window_nothing_focused_does_not_uncover() {
        assert!(covers(
            2,
            &[ranked(2, true), ranked(0, false), ranked(0, false)]
        ));
    }

    #[test]
    fn a_dialog_of_the_fullscreen_window_keeps_it_covering() {
        // The dialog (family) focused last.
        assert!(covers(
            1,
            &[ranked(3, true), ranked(5, true), ranked(4, false)]
        ));
        // Another window after the dialog.
        assert!(!covers(
            1,
            &[ranked(3, true), ranked(5, true), ranked(6, false)]
        ));
    }

    #[test]
    fn the_last_other_window_leaving_lets_it_cover_again() {
        assert!(!covers(1, &[ranked(2, true), ranked(5, false)]));
        // The window closed: it is not in the list any more.
        assert!(covers(1, &[ranked(2, true)]));
    }

    #[test]
    fn another_output_never_counts() {
        // Windows of other outputs are other workspaces' and not listed: only A is.
        assert!(covers(1, &[ranked(2, true)]));
    }
}
