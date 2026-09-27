//! Skarn's own panel (milestone S2, `docs/design/panel/`): a bar along the bottom of each output
//! with its popups, toasts, lock screen and wallpaper, all drawn by Skarn, with two helper
//! processes for D-Bus, PipeWire, the network and PAM.
//!
//! `[general] panel` switches it on (default off: then nothing of it exists, as in S1). Its
//! settings are `[panel]` ([`config`]), its colours `[decorations]` keys. Everything the panel
//! keeps lives in the one [`Panel`] at [`crate::state::Skarn::panel`] (contract A2): each package
//! that builds a part of it appends its field here.

pub mod apply;
pub mod config;
pub mod core;
pub mod stats;
pub mod theme;

/// The panel's state (contract A2).
#[derive(Debug, Default)]
pub struct Panel {
    /// `[general] panel` as last applied (CFG.3 applies it, on reload and at start).
    pub enabled: bool,
    /// `[panel]` as last applied.
    pub config: config::PanelConfig,
    /// The counters `panel-stats` answers with (A30).
    pub stats: stats::PanelStats,
    /// The panel's palette, font and bar height (KIT.1), from `[decorations]` and `[panel]`.
    pub theme: theme::PanelTheme,
    /// The helper, its link and the replicas of its domains (CORE.2): 01's `PanelState`.
    pub core: core::PanelCore,
}
