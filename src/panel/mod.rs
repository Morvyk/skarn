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
pub mod host;
pub mod react;
pub mod stats;
#[cfg(test)]
pub(crate) mod testkit;
pub mod theme;
pub mod zone;
pub mod bar;
pub mod calendar;
pub mod clock;
pub mod component;
pub mod desk;
pub mod fixtures;
pub mod fixtures_bt;
pub mod fixtures_net;
pub mod preview;
pub mod strings;
pub mod tooltip;
pub mod notifications;
pub mod tray;
pub mod workspaces;
pub mod tasks;
pub mod idle;
pub mod lock_screen;
pub mod mixer;
pub mod bluetooth;
pub mod network;
pub mod placeholder;
pub mod launcher;
pub mod wallpaper;
pub mod polkit;
pub mod control_centre;
pub mod power_grid;
// The clipboard manager (CMP.12).
pub mod clipboard;
pub mod window_menu;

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
    /// The wall clock (A15): what time the panel shows, and a timer that fires only when that
    /// can change. Attached while the panel is on (KIT.7).
    pub clock: crate::ui::kit::time::WallClock,
    /// The non-modal host of the panel's surfaces: bands, placement, painting (KIT.7).
    pub host: host::ShellHost,
    /// A source that fills the host's surfaces in place of the components: the host's tests and
    /// previews (KIT.7, KIT.8, KIT.14). `None` in a running Skarn.
    pub stand_in: Option<StandIn>,
    /// The bar's strip on each output that shows one, taken from the windows' work area (KIT.9).
    pub zone: zone::BarZone,
    /// The components, the compositor's facts they draw from and what they have open (CMP.1).
    pub ui: component::PanelUi,
    /// The idle lock and screen-off timer (CMP.14).
    pub idle: idle::PanelIdle,
    /// The request the polkit dialog shows (CMP.15).
    pub polkit: polkit::PolkitUi,
}

impl Panel {
    /// The host and the source that fills its surfaces, borrowed apart.
    pub fn host_and_source(&mut self) -> (&mut host::ShellHost, &dyn host::ShellSource) {
        (&mut self.host, source(&self.stand_in, &self.ui))
    }
}

/// The source of the host's surfaces: the stand-in when there is one, else the components
/// (CMP.1).
fn source<'a>(stand_in: &'a Option<StandIn>, ui: &'a component::PanelUi) -> &'a dyn host::ShellSource {
    match stand_in {
        Some(stand_in) => stand_in.0.as_ref(),
        None => ui,
    }
}

/// A [`host::ShellSource`] standing in for the components ([`Panel::stand_in`]).
pub struct StandIn(pub Box<dyn host::ShellSource>);

impl std::fmt::Debug for StandIn {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("StandIn")
    }
}
