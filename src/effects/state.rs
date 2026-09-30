//! The compositor's effects state: the compiled rules of the configuration, the generation that
//! says when they were rebuilt, and the counters of how often the engine ran (contract §2.6).
//!
//! What a rule gives a window or a layer surface is stored with the object itself
//! ([`super::window::WindowEffects`], [`super::layer::LayerEffects`]); a panel surface keeps its own
//! in the host's `Surface` and compares the [`Effects::generation`] it resolved under with the
//! current one. The engine never runs at render time.

use std::cell::Cell;

use smithay::desktop::Window;

use super::{
    config::{BlurConfig, PanelEffects},
    rules::{resolve_panel, PanelSubject, Resolution, Rules},
};
use crate::config::Config;

/// How many times the engine ran, for the tests and (EFX.13) the `effects-state` verb: a
/// retitle nobody matches on must cost nothing, and the numbers prove it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct EvalCounts {
    /// Window resolutions run.
    pub window: u64,
    /// Layer surface resolutions run.
    pub layer: u64,
    /// Panel surface resolutions run.
    pub panel: u64,
    /// Evaluations that built a subject and found its hash unchanged: nothing resolved.
    pub skipped: u64,
}

/// The effects state of the compositor (`Skarn::effects`).
#[derive(Debug)]
pub struct Effects {
    rules: Rules,
    blur: BlurConfig,
    generation: u64,
    /// The window the evaluation believes has the focus, so that a focus change re-evaluates the
    /// one that lost it as well as the one that got it ([`crate::hooks`] reports only the new focus).
    pub(super) focused: Option<Window>,
    counts: Cell<EvalCounts>,
}

impl Default for Effects {
    fn default() -> Self {
        Effects::new(&Config::default())
    }
}

impl Effects {
    /// The state of `config`: no rules until a config with some is applied.
    pub fn new(config: &Config) -> Effects {
        Effects {
            rules: Self::compile(config),
            blur: config.blur.clone(),
            generation: 1,
            focused: None,
            counts: Cell::default(),
        }
    }

    /// `[panel.effects]` lives in `[panel]`, which EFX.9 extends with the field; until then the
    /// tables are empty.
    fn compile(config: &Config) -> Rules {
        Rules::from_config(config, &PanelEffects::default())
    }

    /// Replaces the rules and the global look with those of `config` and moves the generation on:
    /// every stored resolution is stale from now on. Called for every config apply (startup and
    /// each reload), changed or not, so that no table is ever compared by hand.
    pub fn apply_config(&mut self, config: &Config) {
        self.rules = Self::compile(config);
        self.blur = config.blur.clone();
        self.generation += 1;
    }

    /// The compiled rules.
    pub fn rules(&self) -> &Rules {
        &self.rules
    }

    /// The global `[blur]` look: what a surface's resolved overrides are laid over
    /// ([`super::BlurOverrides::over`]).
    pub fn blur(&self) -> &BlurConfig {
        &self.blur
    }

    /// Starts at 1 and grows by one with every config apply. A stored resolution is current only
    /// for the generation it was made under; a panel surface compares it lazily.
    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// How often the engine ran since the compositor started.
    pub fn counts(&self) -> EvalCounts {
        self.counts.get()
    }

    fn count(&self, change: impl FnOnce(&mut EvalCounts)) {
        let mut counts = self.counts.get();
        change(&mut counts);
        self.counts.set(counts);
    }

    pub(super) fn count_window(&self) {
        self.count(|counts| counts.window += 1);
    }

    pub(super) fn count_layer(&self) {
        self.count(|counts| counts.layer += 1);
    }

    pub(super) fn count_skip(&self) {
        self.count(|counts| counts.skipped += 1);
    }

    /// Resolves a panel surface (`ShellHost::open`, and again when [`Effects::generation`] moved).
    /// The caller stores the result with the generation it read before calling; the skip by
    /// [`Rules::panel_hash`] is the host's too, as it owns the stored subject.
    pub fn resolve_panel(&self, subject: &PanelSubject) -> Resolution {
        self.count(|counts| counts.panel += 1);
        resolve_panel(&self.rules, subject)
    }
}
