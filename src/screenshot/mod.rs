//! Skarn's native screenshot tool (03): stills rendered offscreen from the composited scene, an
//! editor in Skarn's UI kit, and a worker that encodes, saves and runs OCR.
//!
//! This is the skeleton the rest of the tool is built into: the `[screenshot]` table
//! ([`config`]), the ids and outcomes every stage names ([`request`]), and [`ScreenshotState`],
//! which [`crate::state::Skarn`] keeps as `screenshot` and which takes each (re)loaded config.
//! Until the capture engine lands, the `screenshot` action answers `unsupported` from `run_action`
//! (`src/ipc/actions.rs`).
//!
//! The CPU half of the pipeline is here too: the annotations ([`annotate`]), and the worker
//! thread ([`worker`]) that draws them, encodes ([`png`]), saves ([`save`]) and runs OCR ([`ocr`]).

// The editor (SHOT.7) and the capture engine (SHOT.4) are what use these outside the tests.
#[allow(dead_code)]
pub mod annotate;
pub mod config;
#[allow(dead_code)]
pub mod ocr;
pub mod png;
pub mod request;
pub mod save;
#[allow(dead_code)]
pub mod worker;

pub use config::ScreenshotConfig;
#[allow(unused_imports)] // Named by the capture engine and the editor (SHOT.4, SHOT.7).
pub use request::{FinishAction, ScreenshotId};

/// What the screenshot tool keeps between screenshots (03 §2.4). Jobs, limits, the worker and the
/// notification thumbnails join it with the packages that use them.
#[derive(Debug)]
pub struct ScreenshotState {
    /// The config the next screenshot uses: replaced on every (re)load, while an open editor keeps
    /// the snapshot it started with (contract §1.3).
    config: ScreenshotConfig,
    /// The id the next accepted screenshot gets.
    next_id: u64,
}

impl ScreenshotState {
    pub fn new(config: &ScreenshotConfig) -> ScreenshotState {
        ScreenshotState {
            config: config.clone(),
            next_id: 1,
        }
    }

    /// Takes a (re)loaded config; it applies from the next screenshot on.
    pub fn apply_config(&mut self, config: &ScreenshotConfig) {
        if self.config != *config {
            self.config = config.clone();
        }
    }

    /// The config the next screenshot uses.
    #[allow(dead_code)] // Read by the capture engine (SHOT.4).
    pub fn config(&self) -> &ScreenshotConfig {
        &self.config
    }

    /// A new screenshot's id: from 1, never reused while Skarn runs.
    #[allow(dead_code)] // Called when a screenshot is accepted (SHOT.4).
    pub fn next_id(&mut self) -> ScreenshotId {
        let id = ScreenshotId(self.next_id);
        self.next_id += 1;
        id
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_count_from_one_and_reload_applies() {
        let mut state = ScreenshotState::new(&ScreenshotConfig::default());
        assert_eq!(state.next_id(), ScreenshotId(1));
        assert_eq!(state.next_id(), ScreenshotId(2));
        let reloaded = ScreenshotConfig {
            save: false,
            ..ScreenshotConfig::default()
        };
        state.apply_config(&reloaded);
        assert_eq!(state.config(), &reloaded);
        // A reload does not restart the ids.
        assert_eq!(state.next_id(), ScreenshotId(3));
    }
}
