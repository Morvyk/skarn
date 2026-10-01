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

use serde::{de, Deserialize, Deserializer, Serialize};

use skarn_ipc::{action::SwitchDirection, ActionReply};

use crate::{
    config::{parse_chord, Action, BindFlags, BindOrigin, Keybind},
    ipc::actions::{ActionContext, IpcError},
    state::Skarn,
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

/// Puts the switcher's chords among `binds`, the compiled `[binds]` ([`crate::config::compile_binds`]):
/// a chord that `[binds]` binds to something stays the user's, one that only Skarn's defaults bind
/// (`Super+Tab` is `cycle-window`) is taken over, and the exit chord is never touched. They repeat
/// while held, so that holding Tab walks the windows.
pub fn add_binds(binds: &mut Vec<Keybind>, config: &SwitcherConfig) {
    if !config.enabled {
        return;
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
            Some(index) if binds[index].origin == BindOrigin::Config || binds[index].action == Action::EXIT => {}
            Some(index) => binds[index] = bind,
            None => binds.push(bind),
        }
    }
}

/// The notes `--check-config` prints about the switcher's chords, from the compiled `binds`: a
/// chord a `[binds]` entry keeps for itself (the switcher does not take it), and a default it
/// takes over.
pub fn notes(config: &SwitcherConfig, binds: &[Keybind]) -> Vec<String> {
    if !config.enabled {
        return Vec::new();
    }
    let defaults = crate::config::default_bind_table();
    let mut notes = Vec::new();
    for ((chord, direction), name) in config.chords().into_iter().zip(["forward", "backward"]) {
        let Ok(parsed) = parse_chord(chord) else {
            continue;
        };
        let Some(bound) = binds.iter().find(|bind| bind.chord() == parsed) else {
            continue;
        };
        match &bound.action {
            Action::SwitchWindow { direction: bound } if *bound == direction => {
                let replaced = defaults
                    .iter()
                    .find(|(default, _)| parse_chord(default).is_ok_and(|default| default == parsed));
                if let Some((default, value)) = replaced {
                    notes.push(format!(
                        "[switcher] {name} = {chord:?} replaces the default {default} = {}; bind that action to \
                         another chord in [binds] to keep it",
                        match value {
                            crate::config::BindValue::Bind { action, .. } => action.name(),
                            crate::config::BindValue::Unbind => "none",
                        }
                    ));
                }
            }
            other => notes.push(format!(
                "[switcher] {name} = {chord:?} is not used: [binds] binds it to {other}; the switcher has no \
                 {name} chord until one of them changes"
            )),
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

impl Skarn {
    /// `switch-window`.
    pub(crate) fn switcher_action(
        &mut self,
        _direction: SwitchDirection,
        _ctx: &ActionContext,
    ) -> Result<ActionReply, IpcError> {
        Ok(ActionReply::default())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{compile_all_binds as compile_binds, parse};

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
        let binds = compile_binds(&Config::default());
        let forward = bound(&binds, "Alt+Tab").expect("Alt+Tab is bound");
        assert_eq!(
            forward.action,
            Action::SwitchWindow {
                direction: SwitchDirection::Forward
            }
        );
        assert!(forward.repeat, "holding Tab walks the windows");
        assert_eq!(forward.origin, BindOrigin::Default);
        let backward = bound(&binds, "Alt+Shift+Tab").expect("Alt+Shift+Tab is bound");
        assert_eq!(
            backward.action,
            Action::SwitchWindow {
                direction: SwitchDirection::Backward
            }
        );
        // Skarn's own Super+Tab is still there.
        assert_eq!(bound(&binds, "Super+Tab").unwrap().action, Action::CycleWindow {});
    }

    #[test]
    fn the_example_shows_the_defaults() {
        let example = parse(include_str!("../config.example.toml")).unwrap();
        assert_eq!(example.switcher, SwitcherConfig::default());
    }

    #[test]
    fn a_disabled_switcher_binds_nothing() {
        let config = parse("[switcher]\nenabled = false\n").unwrap();
        let binds = compile_binds(&config);
        assert!(bound(&binds, "Alt+Tab").is_none() && bound(&binds, "Alt+Shift+Tab").is_none());
        assert!(notes(&config.switcher, &binds).is_empty());
    }

    #[test]
    fn the_users_binds_win_over_the_switchers_chords_and_the_defaults_give_way() {
        let config = parse("[binds]\n\"Alt+Tab\" = { spawn = \"rofi\" }\n").unwrap();
        let binds = compile_binds(&config);
        assert!(matches!(bound(&binds, "Alt+Tab").unwrap().action, Action::Spawn { .. }));
        assert!(
            bound(&binds, "Alt+Shift+Tab").is_some(),
            "the other chord is still the switcher's"
        );
        let said = notes(&config.switcher, &binds);
        assert_eq!(said.len(), 1, "{said:?}");
        assert!(said[0].contains("forward") && said[0].contains("spawn"), "{}", said[0]);

        // A chord only Skarn's defaults bind is the switcher's once it names it.
        let config = parse("[switcher]\nforward = \"Super+Tab\"\n").unwrap();
        let binds = compile_binds(&config);
        assert_eq!(
            bound(&binds, "Super+Tab").unwrap().action,
            Action::SwitchWindow {
                direction: SwitchDirection::Forward
            },
            "an explicit [switcher] chord replaces Skarn's default"
        );
        let said = notes(&config.switcher, &binds);
        assert_eq!(said.len(), 1, "{said:?}");
        assert!(
            said[0].contains("replaces the default Super+Tab = cycle-window"),
            "{}",
            said[0]
        );
    }

    #[test]
    fn the_exit_chord_is_never_taken() {
        let config = parse("[switcher]\nforward = \"Super+Shift+E\"\n").unwrap();
        let binds = compile_binds(&config);
        assert_eq!(bound(&binds, "Super+Shift+E").unwrap().action, Action::EXIT);
    }

    #[test]
    fn a_reload_changes_the_chords() {
        // `[switcher]` is read when the binds are compiled, which a reload does again.
        let before = compile_binds(&parse("").unwrap());
        let after = compile_binds(&parse("[switcher]\nforward = \"Ctrl+Tab\"\n").unwrap());
        assert!(bound(&before, "Alt+Tab").is_some() && bound(&before, "Ctrl+Tab").is_none());
        assert!(bound(&after, "Alt+Tab").is_none() && bound(&after, "Ctrl+Tab").is_some());
    }

    use crate::config::Config;
}
