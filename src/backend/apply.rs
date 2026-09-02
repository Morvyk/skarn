//! Applying a (re)loaded configuration to the running compositor: outputs (mode, position,
//! scale, transform, enabled, HDR mode and metadata), cursor and keyboard settings.
//!
//! NOTE: stub; the real implementation replaces the body.

use crate::{config::Config, state::Skarn};

impl Skarn {
    /// Applies `config` to every output and device. Called at startup and on every successful
    /// config reload; must be idempotent and must never panic on a bad value (log and skip).
    pub fn apply_config(&mut self, config: &Config) {
        let _ = config;
    }
}
