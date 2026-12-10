//! The Alt+Tab window switcher: `[switcher]`, the order and scope of the windows it offers, and
//! the compositor's side of its dialog ([`crate::ui::switcher`]).
//!
//! `docs/SWITCHER.md` is the user's guide and `docs/design/switcher.md` the design; this is what
//! lives outside the dialog.
//!
//! # Order
//!
//! Most recently used first. Every window carries a focus stamp ([`crate::window::focus_stamp`])
//! that renews whenever it becomes the active window, so no history list can drift: a window that
//! closed is gone, one that was minimized or moved to another workspace keeps its stamp. Windows
//! that were never active (stamp 0) follow in stacking order, topmost first ([`order`]).
//!
//! # Scope
//!
//! `workspace` offers the windows of the workspaces the focused output shows, `output` those of
//! every workspace on the focused output, `all` every window. Activating a window of a workspace
//! that is hidden shows it on the focused output ([`Skarn::activate_window`]), which is how `all`
//! switches workspace.

use std::time::Duration;

use serde::{de, Deserialize, Deserializer, Serialize};
use skarn_ipc::{action::SwitchDirection, ActionReply};
use smithay::{desktop::Window, utils::IsAlive};
use tracing::debug;

use crate::{
    config::{parse_chord, Action, BindFlags, BindOrigin, Config, Keybind},
    decor::with_decoration,
    ipc::actions::{ActionContext, IpcError},
    state::Skarn,
    ui::{
        picker::is_portal_dialog,
        switcher::{first_selection, Entry, Hold, Spec, Switcher},
        Modal, ModalOwner, SwitcherOutcome,
    },
    workspace::ActivationSource,
};

/// Which windows the switcher offers.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Scope {
    /// The windows of the workspaces the focused output shows (its active and special one).
    #[default]
    Workspace,
    /// The windows of every workspace that is on the focused output.
    Output,
    /// Every window.
    All,
}

impl Scope {
    /// The config spelling.
    pub fn as_str(self) -> &'static str {
        match self {
            Scope::Workspace => "workspace",
            Scope::Output => "output",
            Scope::All => "all",
        }
    }
}

/// `[switcher]`: the Alt+Tab window switcher.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct SwitcherConfig {
    /// Whether the switcher's binds exist and `switch-window` does anything.
    pub enabled: bool,
    /// The chord that opens the switcher and moves to the next window; a modifier in it is
    /// the one whose release confirms.
    #[serde(deserialize_with = "chord::forward")]
    pub forward: String,
    /// The chord that opens it on the last window and moves back.
    #[serde(deserialize_with = "chord::backward")]
    pub backward: String,
    /// Milliseconds the modifiers must stay down before the card is drawn; released sooner, the
    /// switch happens without it. 0 shows it at once.
    #[serde(deserialize_with = "delay::checked")]
    pub delay_ms: u32,
    /// Which windows are offered.
    pub scope: Scope,
    /// Offer minimized windows, which are restored when chosen.
    pub include_minimized: bool,
    /// The most tiles in a row; unset, as many as fit.
    #[serde(deserialize_with = "columns::checked", skip_serializing_if = "Option::is_none")]
    pub columns_max: Option<u32>,
    /// Show each window's title and icon under its picture.
    pub show_titles: bool,
}

impl Default for SwitcherConfig {
    fn default() -> Self {
        SwitcherConfig {
            enabled: true,
            forward: "Alt+Tab".to_owned(),
            backward: "Alt+Shift+Tab".to_owned(),
            delay_ms: 150,
            scope: Scope::Workspace,
            include_minimized: true,
            columns_max: None,
            show_titles: true,
        }
    }
}

impl SwitcherConfig {
    /// The longest delay, five seconds: anything longer is a typo rather than a wish.
    pub const MAX_DELAY_MS: u32 = 5000;
    /// The most columns `columns_max` may ask for.
    pub const MAX_COLUMNS: u32 = 16;

    /// For `--check-config`.
    pub fn describe(&self) -> String {
        format!(
            "enabled={} forward={:?} backward={:?} delay_ms={} scope={} include_minimized={} columns_max={} show_titles={}",
            self.enabled,
            self.forward,
            self.backward,
            self.delay_ms,
            self.scope.as_str(),
            self.include_minimized,
            self.columns_max.map_or_else(|| "auto".to_owned(), |max| max.to_string()),
            self.show_titles
        )
    }

    /// The two chords with the way each goes.
    pub fn chords(&self) -> [(&str, SwitchDirection); 2] {
        [
            (&self.forward, SwitchDirection::Forward),
            (&self.backward, SwitchDirection::Backward),
        ]
    }
}

/// The checks of `[switcher]`'s values, as `deserialize_with` functions: the key's name goes into
/// the message, since the error itself only carries the value's line and column.
mod chord {
    use super::*;

    fn checked<'de, D: Deserializer<'de>>(deserializer: D, key: &str) -> Result<String, D::Error> {
        let text = String::deserialize(deserializer)?;
        match parse_chord(&text) {
            Ok(_) => Ok(text),
            Err(err) => Err(de::Error::custom(format!("{key}: {err}"))),
        }
    }

    pub fn forward<'de, D: Deserializer<'de>>(deserializer: D) -> Result<String, D::Error> {
        checked(deserializer, "forward")
    }

    pub fn backward<'de, D: Deserializer<'de>>(deserializer: D) -> Result<String, D::Error> {
        checked(deserializer, "backward")
    }
}

mod delay {
    use super::*;

    pub fn checked<'de, D: Deserializer<'de>>(deserializer: D) -> Result<u32, D::Error> {
        let value = i64::deserialize(deserializer)?;
        match u32::try_from(value) {
            Ok(ms) if ms <= SwitcherConfig::MAX_DELAY_MS => Ok(ms),
            _ => Err(de::Error::custom(format!(
                "delay_ms {value} is outside 0 ..= {} (milliseconds; 0 = show at once)",
                SwitcherConfig::MAX_DELAY_MS
            ))),
        }
    }
}

mod columns {
    use super::*;

    pub fn checked<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<u32>, D::Error> {
        let value = i64::deserialize(deserializer)?;
        match u32::try_from(value) {
            Ok(columns) if (1..=SwitcherConfig::MAX_COLUMNS).contains(&columns) => Ok(Some(columns)),
            _ => Err(de::Error::custom(format!(
                "columns_max {value} is outside 1 ..= {} (leave it out for as many as fit)",
                SwitcherConfig::MAX_COLUMNS
            ))),
        }
    }
}

/// The switcher's two chords as key bindings, taken out of what `[binds]` leaves: `binds` is the
/// compiled `[binds]` ([`crate::config::compile_binds`]). A chord `[binds]` binds to something stays
/// the user's and is left out; one that only Skarn's defaults bind (`Super+Tab` is `cycle-window`)
/// is taken over, which removes the default; the exit chord is never touched. The chords repeat
/// while held, so that holding Tab walks the windows. They are matched after the runtime binds and
/// the global shortcuts ([`crate::input::KeyFilter`]), so a shell that registered Alt+Tab keeps it.
pub fn claim_binds(binds: &mut Vec<Keybind>, config: &SwitcherConfig) -> Vec<Keybind> {
    let mut claimed = Vec::new();
    if !config.enabled {
        return claimed;
    }
    for (chord, direction) in config.chords() {
        let flags = BindFlags {
            repeat: true,
            ..BindFlags::default()
        };
        let Ok(mut bind) = crate::config::parse_bind(chord, Action::SwitchWindow { direction }, flags) else {
            continue;
        };
        bind.origin = BindOrigin::Default;
        match binds.iter().position(|bound| bound.chord() == bind.chord()) {
            Some(index) if binds[index].origin == BindOrigin::Config || binds[index].action == Action::EXIT => continue,
            Some(index) => {
                binds.remove(index);
            }
            None => {}
        }
        claimed.push(bind);
    }
    claimed
}

/// The notes `--check-config` prints about the switcher's chords: a chord a `[binds]` entry keeps
/// for itself (the switcher does not take it), and a default it takes over.
pub fn notes(config: &Config) -> Vec<String> {
    let switcher = &config.switcher;
    if !switcher.enabled {
        return Vec::new();
    }
    let binds = crate::config::compile_binds(config);
    let defaults = crate::config::default_bind_table();
    let mut notes = Vec::new();
    for ((chord, _), name) in switcher.chords().into_iter().zip(["forward", "backward"]) {
        let Ok(parsed) = parse_chord(chord) else {
            continue;
        };
        let Some(bound) = binds.iter().find(|bind| bind.chord() == parsed) else {
            continue;
        };
        if bound.origin == BindOrigin::Default && bound.action != Action::EXIT {
            let default = defaults
                .iter()
                .find(|(default, _)| parse_chord(default).is_ok_and(|default| default == parsed))
                .map(|(default, _)| default.as_str())
                .unwrap_or(chord);
            notes.push(format!(
                "[switcher] {name} = {chord:?} replaces the default {default} = {}; bind that action to another \
                 chord in [binds] to keep it",
                bound.action.name()
            ));
        } else {
            notes.push(format!(
                "[switcher] {name} = {chord:?} is not used: [binds] binds it to {}; the switcher has no {name} \
                 chord until one of them changes",
                bound.action.name()
            ));
        }
    }
    notes
}

/// What the switcher orders: a window's focus stamp and its place in the stacking order (0 =
/// topmost).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rank {
    /// [`crate::window::focus_stamp`]; 0 = never active.
    pub stamp: u64,
    /// How many windows are above it.
    pub depth: usize,
}

/// `ranks` in the order the switcher offers them: the most recently active first, windows that
/// were never active after them, topmost first. Returns the indices into `ranks`.
pub fn order(ranks: &[Rank]) -> Vec<usize> {
    let mut indices: Vec<usize> = (0..ranks.len()).collect();
    indices.sort_by_key(|&index| (std::cmp::Reverse(ranks[index].stamp), ranks[index].depth));
    indices
}

/// A window the switcher can offer, with what its tile shows.
struct Candidate {
    window: Window,
    entry: Entry,
}

impl Skarn {
    /// `switch-window`: with the switcher up it moves its selection on (or back); otherwise it
    /// opens one on the windows [`Skarn::switcher_candidates`] gives. Nothing happens with the
    /// switcher disabled, the session locked, another dialog up, or no window to switch to; a
    /// single window that does not have the focus gets it.
    pub(crate) fn switcher_action(
        &mut self,
        direction: SwitchDirection,
        _ctx: &ActionContext,
    ) -> Result<ActionReply, IpcError> {
        let backward = direction == SwitchDirection::Backward;
        if self.ui.cycle(backward) {
            self.ui_apply();
            return Ok(ActionReply::default());
        }
        if !self.config.switcher.enabled || self.is_locked() || self.ui.modals().next().is_some() {
            return Ok(ActionReply::default());
        }
        let (candidates, current_first) = self.switcher_candidates();
        match candidates.len() {
            0 => return Ok(ActionReply::default()),
            1 => {
                if !current_first {
                    self.activate_window(&candidates[0].window, ActivationSource::Bind);
                }
                return Ok(ActionReply::default());
            }
            _ => {}
        }
        let held = self
            .seat
            .get_keyboard()
            .map(|keyboard| Hold::of(&keyboard.modifier_state()))
            .unwrap_or_default();
        let config = &self.config.switcher;
        // Nothing to wait for: the card is there at once and stays until Enter, a click or Esc.
        let delay = if held.is_empty() {
            Duration::ZERO
        } else {
            Duration::from_millis(config.delay_ms.into())
        };
        let spec = Spec {
            delay,
            hold: held,
            columns_max: config.columns_max,
            show_titles: config.show_titles,
            host: self.focused_output().map(|output| output.name()),
        };
        let selected = first_selection(candidates.len(), current_first, backward);
        let entries = candidates.into_iter().map(|candidate| candidate.entry).collect();
        debug!(?held, ?delay, "window switcher opened");
        self.ui_open(
            Modal::new(Switcher::new(spec, entries, selected)),
            ModalOwner::Switcher,
            None,
        );
        if !delay.is_zero() {
            self.ui_wake_after(delay);
        }
        Ok(ActionReply::default())
    }

    /// The switcher's answer: the window chosen is activated (a minimized one is restored, a
    /// hidden workspace shown). The seat is still held; the focus goes where the dialogs'
    /// session puts it when it ends.
    pub(crate) fn switcher_answered(&mut self, outcome: SwitcherOutcome) {
        let SwitcherOutcome::Activate(identifier) = outcome else {
            return;
        };
        let window = self
            .capture
            .toplevel(&identifier)
            .map(|toplevel| toplevel.window.clone())
            .filter(|window| window.alive());
        match window {
            Some(window) => self.activate_window(&window, ActivationSource::Bind),
            None => debug!(identifier, "the window the switcher chose is gone"),
        }
    }

    /// The close button of a tile: the window is asked to close, as its titlebar's button asks.
    /// The switcher stays, and drops the tile when the window has gone
    /// ([`Skarn::ui_window_closed`]); a window that asks first whether to save keeps its tile.
    pub(crate) fn switcher_close(&mut self, identifier: &str) {
        let window = self
            .capture
            .toplevel(identifier)
            .map(|toplevel| toplevel.window.clone())
            .filter(|window| window.alive());
        match window {
            Some(window) => {
                debug!(identifier, "closing a window from the window switcher");
                self.anim_close_requested(&window);
                crate::window::send_close(&window);
            }
            None => debug!(identifier, "the window the switcher was to close is gone"),
        }
    }

    /// The tiles the switcher offers now, in order ([`Dialog::refresh`]).
    pub(crate) fn switcher_entries(&mut self) -> Vec<Entry> {
        let (candidates, _) = self.switcher_candidates();
        candidates.into_iter().map(|candidate| candidate.entry).collect()
    }

    /// The windows `[switcher]` offers, most recently used first ([`order`]); and whether the
    /// first is the window that has the keyboard focus, which the first step leaves.
    ///
    /// Listed windows (what the screencast picker offers: captured and named the same) that are
    /// managed (not closed), not the portal's dialogs and not X11 menus; in the workspaces
    /// `scope` says; minimized ones only with `include_minimized`; a dialog is left out when its
    /// parent is offered, since focusing the parent brings the dialog with it.
    fn switcher_candidates(&mut self) -> (Vec<Candidate>, bool) {
        let config = self.config.switcher.clone();
        let shown = self.focused_output_workspaces();
        let output = self.focused_output().map(|output| output.name());
        let mut stacking: Vec<Window> = self.managed_windows().cloned().collect();
        let mapped = self.space.elements().count().min(stacking.len());
        stacking[..mapped].reverse();
        let in_scope = |state: &Skarn, window: &Window| {
            let workspace = state.workspaces.set.workspace_of(window);
            match config.scope {
                Scope::All => true,
                Scope::Workspace => shown.is_empty() || workspace.is_some_and(|id| shown.contains(&id)),
                Scope::Output => {
                    let on = workspace
                        .and_then(|id| state.workspaces.set.get(id))
                        .and_then(|workspace| workspace.output.clone());
                    output.is_none() || on == output
                }
            }
        };
        let mut listed: Vec<(Window, String, String, String)> = self
            .capture
            .toplevels()
            .filter(|toplevel| {
                let window = toplevel.window;
                window.alive()
                    && stacking.contains(window)
                    && !crate::window::is_override_redirect(window)
                    && !is_portal_dialog(window)
                    && (config.include_minimized || !self.is_minimized(window))
                    && in_scope(self, window)
            })
            .map(|toplevel| {
                (
                    toplevel.window.clone(),
                    toplevel.identifier.to_string(),
                    toplevel.title.to_owned(),
                    toplevel.app_id.to_owned(),
                )
            })
            .collect();
        let offered: Vec<Window> = listed.iter().map(|(window, ..)| window.clone()).collect();
        listed.retain(|(window, ..)| {
            !crate::window::transient_parent_window(window).is_some_and(|parent| offered.contains(&parent))
        });
        let ranks: Vec<Rank> = listed
            .iter()
            .map(|(window, ..)| Rank {
                stamp: crate::window::focus_stamp(window),
                depth: stacking.iter().position(|other| other == window).unwrap_or(usize::MAX),
            })
            .collect();
        let mut candidates: Vec<Candidate> = order(&ranks)
            .into_iter()
            .map(|index| {
                let (window, identifier, title, app_id) = listed[index].clone();
                let mut icon = with_decoration(&window, |deco| deco.icon_source.clone());
                if icon.app_id.is_empty() {
                    icon.app_id = app_id;
                }
                let minimized = self.is_minimized(&window);
                Candidate {
                    window,
                    entry: Entry {
                        identifier,
                        title,
                        icon,
                        minimized,
                    },
                }
            })
            .collect();
        // The window with the keyboard focus (or the one a dialog of it belongs to) leads, so that
        // the first step goes to the one used before it.
        let mut focused = self.focused_window();
        while let Some(parent) = focused
            .as_ref()
            .and_then(crate::window::transient_parent_window)
            .filter(|parent| offered.contains(parent) && Some(parent) != focused.as_ref())
        {
            focused = Some(parent);
        }
        let current = focused.and_then(|focused| candidates.iter().position(|candidate| candidate.window == focused));
        if let Some(index) = current {
            let lead = candidates.remove(index);
            candidates.insert(0, lead);
        }
        (candidates, current.is_some())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{compile_all_binds, parse};

    fn rank(stamp: u64, depth: usize) -> Rank {
        Rank { stamp, depth }
    }

    #[test]
    fn the_most_recently_active_window_comes_first_and_the_never_active_follow_topmost_first() {
        // A (stamp 9, top), B (5), C (7), D never active (0, above E), E never active.
        let ranks = [rank(9, 0), rank(5, 1), rank(7, 2), rank(0, 3), rank(0, 4)];
        assert_eq!(order(&ranks), [0, 2, 1, 3, 4]);
        assert_eq!(order(&[]), Vec::<usize>::new());
        assert_eq!(order(&[rank(3, 0)]), [0]);
    }

    #[test]
    fn a_tap_from_a_goes_to_b_when_the_history_is_a_b_c() {
        // The stack is not the history: C is on top but A was used last, then B.
        let ranks = [rank(2, 0), rank(10, 1), rank(8, 2)];
        let order = order(&ranks);
        assert_eq!(order, [1, 2, 0], "A (1), B (2), C (0)");
    }

    #[test]
    fn the_defaults_are_alt_tab_with_a_short_delay() {
        let config = parse("").unwrap().switcher;
        assert_eq!(config, SwitcherConfig::default());
        assert!(config.enabled && config.include_minimized && config.show_titles);
        assert_eq!(
            (config.forward.as_str(), config.backward.as_str()),
            ("Alt+Tab", "Alt+Shift+Tab")
        );
        assert_eq!(
            (config.delay_ms, config.scope, config.columns_max),
            (150, Scope::Workspace, None)
        );
        assert_eq!(parse("[switcher]\n").unwrap().switcher, config);
    }

    #[test]
    fn every_key_parses_and_a_bad_value_names_its_line_and_column() {
        let config = parse(
            "[switcher]\nenabled = false\nforward = \"Super+grave\"\nbackward = \"Super+Shift+grave\"\n\
             delay_ms = 0\nscope = \"all\"\ninclude_minimized = false\ncolumns_max = 4\nshow_titles = false\n",
        )
        .unwrap()
        .switcher;
        assert!(!config.enabled && !config.include_minimized && !config.show_titles);
        assert_eq!(
            (config.delay_ms, config.scope, config.columns_max),
            (0, Scope::All, Some(4))
        );
        assert_eq!(
            parse("[switcher]\nscope = \"output\"\n").unwrap().switcher.scope,
            Scope::Output
        );

        for (text, line, what) in [
            ("[switcher]\nscope = \"everything\"\n", 2, "unknown variant"),
            ("[switcher]\ndelay_ms = -1\n", 2, "delay_ms"),
            ("[switcher]\ndelay_ms = 60000\n", 2, "delay_ms"),
            ("[switcher]\ncolumns_max = 0\n", 2, "columns_max"),
            ("[switcher]\ncolumns_max = 99\n", 2, "columns_max"),
            ("[switcher]\nenabled = \"yes\"\n", 2, "invalid type"),
            ("[switcher]\n\nforward = \"Alt+Banana\"\n", 3, "forward"),
            ("[switcher]\nbackward = \"Hyper+Tab\"\n", 2, "backward"),
            ("[switcher]\nforwards = \"Alt+Tab\"\n", 2, "unknown field"),
        ] {
            let err = parse(text).unwrap_err();
            assert!(err.starts_with(&format!("line {line}, column ")), "{text:?}: {err}");
            assert!(err.contains(what), "{text:?}: {err}");
        }
    }

    fn bound<'a>(binds: &'a [Keybind], chord: &str) -> Option<&'a Keybind> {
        let chord = parse_chord(chord).unwrap();
        binds.iter().find(|bind| bind.chord() == chord)
    }

    #[test]
    fn the_default_binds_open_the_switcher_and_repeat() {
        let (binds, switcher) = compile_all_binds(&Config::without_panel());
        let forward = bound(&switcher, "Alt+Tab").expect("Alt+Tab is the switcher's");
        assert_eq!(
            forward.action,
            Action::SwitchWindow {
                direction: SwitchDirection::Forward
            }
        );
        assert!(forward.repeat, "holding Tab walks the windows");
        assert_eq!(forward.origin, BindOrigin::Default);
        let backward = bound(&switcher, "Alt+Shift+Tab").expect("Alt+Shift+Tab is bound");
        assert_eq!(
            backward.action,
            Action::SwitchWindow {
                direction: SwitchDirection::Backward
            }
        );
        // They are not among `[binds]`: runtime binds and global shortcuts are not refused their chords.
        assert!(bound(&binds, "Alt+Tab").is_none() && bound(&binds, "Alt+Shift+Tab").is_none());
        // Skarn's own binds are still there.
        assert_eq!(bound(&binds, "Super+Shift+E").unwrap().action, Action::EXIT);
    }

    #[test]
    fn the_example_shows_the_defaults() {
        let example = parse(include_str!("../config.example.toml")).unwrap();
        assert_eq!(example.switcher, SwitcherConfig::default());
    }

    #[test]
    fn a_disabled_switcher_binds_nothing() {
        let config = parse("[switcher]\nenabled = false\n").unwrap();
        let (_, switcher) = compile_all_binds(&config);
        assert!(switcher.is_empty());
        assert!(notes(&config).is_empty());
    }

    #[test]
    fn the_users_binds_win_over_the_switchers_chords_and_the_defaults_give_way() {
        let config = parse("[binds]\n\"Alt+Tab\" = { spawn = \"rofi\" }\n").unwrap();
        let (binds, switcher) = compile_all_binds(&config);
        assert!(matches!(bound(&binds, "Alt+Tab").unwrap().action, Action::Spawn { .. }));
        assert!(
            bound(&switcher, "Alt+Tab").is_none(),
            "the user's chord is left to them"
        );
        assert!(
            bound(&switcher, "Alt+Shift+Tab").is_some(),
            "the other chord is still the switcher's"
        );
        let said = notes(&config);
        assert_eq!(said.len(), 1, "{said:?}");
        assert!(said[0].contains("forward") && said[0].contains("spawn"), "{}", said[0]);

        // A chord only Skarn's defaults bind is the switcher's once it names it.
        let config = parse("[switcher]\nforward = \"Super+1\"\n").unwrap();
        let (binds, switcher) = compile_all_binds(&config);
        assert_eq!(
            bound(&switcher, "Super+1").unwrap().action,
            Action::SwitchWindow {
                direction: SwitchDirection::Forward
            },
            "an explicit [switcher] chord replaces Skarn's default"
        );
        assert!(bound(&binds, "Super+1").is_none(), "focus-workspace gave the chord up");
        let said = notes(&config);
        assert_eq!(said.len(), 1, "{said:?}");
        assert!(
            said[0].contains("replaces the default Super+1 = "),
            "{}",
            said[0]
        );
    }

    #[test]
    fn the_exit_chord_is_never_taken() {
        let config = parse("[switcher]\nforward = \"Super+Shift+E\"\n").unwrap();
        let (binds, switcher) = compile_all_binds(&config);
        assert_eq!(bound(&binds, "Super+Shift+E").unwrap().action, Action::EXIT);
        assert!(bound(&switcher, "Super+Shift+E").is_none());
    }

    #[test]
    fn a_reload_changes_the_chords() {
        // `[switcher]` is read when the binds are compiled, which a reload does again.
        let before = compile_all_binds(&parse("").unwrap()).1;
        let after = compile_all_binds(&parse("[switcher]\nforward = \"Ctrl+Tab\"\n").unwrap()).1;
        assert!(bound(&before, "Alt+Tab").is_some() && bound(&before, "Ctrl+Tab").is_none());
        assert!(bound(&after, "Alt+Tab").is_none() && bound(&after, "Ctrl+Tab").is_some());
    }
}

#[cfg(test)]
mod seat_tests;
