//! What the effects code counts and how it is shown (contract §9.2, EFX.13).
//!
//! The counters themselves live where the events happen: [`BlurStats`](super::context::BlurStats)
//! in each output's [`BlurContext`](super::context::BlurContext), [`EvalCounts`] in
//! [`Effects`](super::Effects). This module is their presentation:
//!
//! * [`EffectsStats`]: one output's snapshot (the counters, the memory, the backdrops of the last
//!   list, the GPU time) in the shape the test socket's `effects-state` verb answers with
//!   ([`EffectsState`]);
//! * the `skarn::effects` log, one line per batch of jobs, at most one every [`LOG_INTERVAL`]
//!   with the count of those left out ([`LogGate`]); `RUST_LOG=skarn::effects=trace` writes every
//!   batch:
//!
//! ```text
//! RUST_LOG=skarn::effects=debug skarn
//! ```
//!
//! * `SKARN_EFFECTS_TIMING=1` ([`timing_enabled`]): GPU timestamps around the blur chains, reported
//!   in `gpu_ms` of the log line and in [`GpuTime`]. Off by default, and then no query is ever
//!   created and nothing reads the GPU back.

use std::{
    sync::OnceLock,
    time::{Duration, Instant},
};

use serde::Serialize;

use super::EvalCounts;
use crate::panel::stats::DamageRect;

/// The shortest time between two `skarn::effects` log lines (the ones in between are counted).
pub const LOG_INTERVAL: Duration = Duration::from_millis(100);

/// The environment variable that turns the GPU timestamps on.
pub const TIMING_VAR: &str = "SKARN_EFFECTS_TIMING";

/// Whether `SKARN_EFFECTS_TIMING=1` was set when Skarn started (read once).
pub fn timing_enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| std::env::var(TIMING_VAR).is_ok_and(|value| value == "1"))
}

/// The rate limit of a log line: lets one through per [`LOG_INTERVAL`] and counts the rest.
#[derive(Clone, Debug, Default)]
pub struct LogGate {
    last: Option<Instant>,
    skipped: u64,
}

impl LogGate {
    /// `Some(n)` when a line may be written now, `n` being the lines held back since the last one;
    /// `None` when this one is held back. `unlimited` (trace level) lets every line through.
    pub fn admit(&mut self, now: Instant, unlimited: bool) -> Option<u64> {
        if !unlimited
            && self
                .last
                .is_some_and(|last| now.saturating_duration_since(last) < LOG_INTERVAL)
        {
            self.skipped += 1;
            return None;
        }
        self.last = Some(now);
        Some(std::mem::take(&mut self.skipped))
    }
}

/// The GPU time of the blur chains, measured with timestamps (`SKARN_EFFECTS_TIMING=1`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
pub struct GpuTime {
    /// Chains whose time was read back.
    pub chains: u64,
    /// Their times together, nanoseconds.
    pub total_ns: u64,
    /// The most recent chain's time.
    pub last_ns: u64,
    /// The longest chain's time.
    pub max_ns: u64,
}

impl GpuTime {
    /// Records the time of one chain.
    pub fn record(&mut self, ns: u64) {
        self.chains += 1;
        self.total_ns += ns;
        self.last_ns = ns;
        self.max_ns = self.max_ns.max(ns);
    }
}

/// One backdrop of the last list.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct BackdropInfo {
    /// The surface it belongs to: the element id of its owner (a window's, a layer's or a panel
    /// surface's root), which is stable for as long as the surface lives.
    pub owner: String,
    /// What it blurs: disjoint rectangles in physical pixels of the output.
    pub shape: Vec<DamageRect>,
    /// The plan of its chain.
    pub levels: u32,
    pub offset: f32,
    pub reach: u32,
    /// Whether it shares the one job of the xray backdrops of its plan.
    pub xray: bool,
    /// Its alpha in the last list.
    pub alpha: f32,
    /// `current`: its picture is up to date; `pending`: a job is owed (this turn's or the
    /// budget's); `none`: it has no picture (its region is off the output, or a job failed).
    pub state: &'static str,
    /// Why the job that made its picture last ran (`new`, `key`, `beneath`), `null` before one.
    pub reason: Option<&'static str>,
}

/// One output's effects counters, as `effects-state` answers them.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct EffectsStats {
    /// Backdrops in the last list.
    pub backdrops: usize,
    /// Jobs the last list needed (an xray slot is one).
    pub planned_jobs: usize,
    /// Jobs run since the counters began: an `S` draw and a chain each.
    pub jobs: u64,
    /// The area of the regions they processed, pixels.
    pub job_pixels: u64,
    /// Backdrop-frames that needed no job.
    pub cache_hits: u64,
    /// Jobs that waited a turn for the budget.
    pub budget_deferred: u64,
    pub pool_hits: u64,
    pub pool_misses: u64,
    /// Images waiting in the pool.
    pub pooled: usize,
    /// The video memory the images take, the pool's included.
    pub allocated_bytes: usize,
    /// Requests a limit refused.
    pub refusals: u64,
    /// Jobs or allocations that failed.
    pub failures: u64,
    /// The reasons of the most recent jobs, oldest first (at most eight).
    pub reasons: Vec<&'static str>,
    /// The generation of the renderer's images (moves on when they were lost).
    pub generation: u64,
    /// `SKARN_EFFECTS_TIMING=1` was set.
    pub timing: bool,
    /// The chains' GPU time; all zero unless `timing`.
    pub gpu: GpuTime,
    /// The backdrops of the last list.
    pub list: Vec<BackdropInfo>,
}

/// How often the rule engine ran ([`EvalCounts`] in the reply's shape).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
pub struct Evaluations {
    pub window: u64,
    pub layer: u64,
    pub panel: u64,
    pub skipped: u64,
}

impl From<EvalCounts> for Evaluations {
    fn from(counts: EvalCounts) -> Evaluations {
        Evaluations {
            window: counts.window,
            layer: counts.layer,
            panel: counts.panel,
            skipped: counts.skipped,
        }
    }
}

/// `effects-state`'s answer: `{"generation", "eval", "outputs": {NAME: stats}}`. The rule
/// engine's counters and the configuration generation are the compositor's, not an output's.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct EffectsState {
    /// [`Effects::generation`](super::Effects), bumped at every configuration apply.
    pub generation: u64,
    pub eval: Evaluations,
    pub outputs: std::collections::BTreeMap<String, EffectsStats>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_log_gate_lets_one_line_through_per_interval_and_counts_the_rest() {
        let mut gate = LogGate::default();
        let t0 = Instant::now();
        assert_eq!(gate.admit(t0, false), Some(0));
        assert_eq!(gate.admit(t0 + Duration::from_millis(10), false), None);
        assert_eq!(gate.admit(t0 + Duration::from_millis(99), false), None);
        assert_eq!(gate.admit(t0 + LOG_INTERVAL, false), Some(2));
        assert_eq!(gate.admit(t0 + LOG_INTERVAL + Duration::from_millis(1), true), Some(0));
        assert_eq!(gate.admit(t0 + LOG_INTERVAL + Duration::from_millis(2), true), Some(0));
    }

    #[test]
    fn gpu_time_keeps_the_last_the_longest_and_the_sum() {
        let mut gpu = GpuTime::default();
        gpu.record(90_000);
        gpu.record(40_000);
        assert_eq!(
            gpu,
            GpuTime {
                chains: 2,
                total_ns: 130_000,
                last_ns: 40_000,
                max_ns: 90_000
            }
        );
    }
}
