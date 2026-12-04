//! Window, layer and panel effects: opacity and blur by rule (contract `docs/design/effects/00-contract.md`).
//!
//! Rules are TOML tables (`[[window_rule]]`, `[[layer_rule]]`, `[[panel_rule]]`, the panel's
//! `[panel.effects]`) with match fields and effect fields; one engine ([`rules`]) resolves them for
//! any subject, in file order, the later rule's field winning per field. This module is built in
//! layers, one package each:
//!
//! * [`config`]: the serde types, their ranges and their `--check-config` descriptions (EFX.1);
//! * [`pattern`]: whole-value regular expressions (EFX.1);
//! * [`rules`]: the pure engine: subjects, resolution, the `uses_*` bits and the subject hash that
//!   let an evaluation be skipped (EFX.1);
//! * [`subject`], [`state`], [`window`], [`layer`]: the subjects read from live objects, the
//!   [`Effects`] state with its generation and counters, and where a window's and a layer
//!   surface's resolution is stored and recomputed (EFX.4);
//! * [`view`]: what the list builders read: the alpha of a window or a layer surface, the
//!   [`view::EffectsMode`] of a list, and a window's surfaces with its popups left opaque (EFX.7);
//! * [`blurred`], [`backdrop`], [`track`], [`context`]: blur as the display draws it (EFX.8): the
//!   decision ([`blurred::blur_spec`]) and the list builders' [`blurred::BlurScene`], the
//!   [`backdrop::BackdropElement`] in the list, the tracking arithmetic, and the
//!   [`context::BlurContext`] that keeps every backdrop's picture current (`track`, `execute`),
//!   its pool and its budgets;
//! * [`stats`]: what is counted and shown: the `effects-state` reply, the `skarn::effects` log's rate
//!   limit and `SKARN_EFFECTS_TIMING` (EFX.13).

pub mod backdrop;
pub mod blurred;
pub mod client;
pub mod config;
pub mod context;
pub mod layer;
pub mod opening;
pub mod pattern;
pub mod protocol;
pub mod rules;
pub mod state;
pub mod stats;
pub mod subject;
pub mod track;
pub mod view;
pub mod window;

// The re-exports are the API of the packages that follow (the list builders, the panel host, the
// IPC); nothing uses them through this path yet.
#[allow(unused_imports)]
pub use config::{BlurConfig, BlurSetting, EffectFields, LayerRule, PanelEffects, PanelKind, PanelRule, WindowRule};
#[allow(unused_imports)]
pub use state::{Effects, EvalCounts};
#[allow(unused_imports)]
pub use rules::{
    resolve_layer, resolve_panel, resolve_window, BlurMode, BlurOverrides, BlurParams, EffectSet, LayerSubject,
    PanelSubject, Resolution, Resolved, Rules, Subject, WindowSubject, X11Subject,
};

#[cfg(test)]
mod blur_tests;
#[cfg(test)]
mod capture_tests;
#[cfg(test)]
pub(crate) mod render_tests;
#[cfg(test)]
mod seat_tests;
