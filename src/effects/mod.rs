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
//!   let an evaluation be skipped (EFX.1).
//!
//! Nothing in EFX.1 touches a window, a layer surface, the renderer or the panel: the state that
//! stores the resolutions and the hooks that recompute them come with EFX.4, so until then the
//! engine's items are only used by their tests.

// Until EFX.4 and later packages call the engine, the binary uses only the configuration types.
#![allow(dead_code)]

pub mod client;
pub mod config;
pub mod pattern;
pub mod protocol;
pub mod rules;

#[allow(unused_imports)]
pub use config::{BlurConfig, BlurSetting, EffectFields, LayerRule, PanelEffects, PanelKind, PanelRule, WindowRule};
#[allow(unused_imports)]
pub use rules::{
    resolve_layer, resolve_panel, resolve_window, BlurMode, BlurOverrides, BlurParams, EffectSet, LayerSubject,
    PanelSubject, Resolution, Resolved, Rules, Subject, WindowSubject, X11Subject,
};
