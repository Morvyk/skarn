//! GPU time of the compositor's own frames: Vulkan timestamp queries around every frame
//! ([`GpuTimer`]), the `skarn::gpu` log and the samples the benchmark reads.
//!
//! Off by default (the default log filter holds `skarn::gpu` at `info`), and then nothing of it
//! touches Vulkan: no query pool, no extra command, one `Option` test per frame and per draw.
//! `RUST_LOG=skarn::gpu=debug` (or `skarn=debug`, or `SKARN_GPU_TIMING=1`)
//! brackets each frame with two timestamps; `RUST_LOG=skarn::gpu=trace` (or
//! `SKARN_GPU_TIMING=passes`) also writes one whenever the kind of draw changes, which splits
//! the frame's time per pass (clear, solid, texture, shadow, backdrop) at the price of a pipeline
//! drain at each change, so the total is slightly higher in that mode.
//!
//! The results are read once the timeline has passed the frame's submit, never by waiting. The
//! frames' figures cover the frame's whole command stream: the target's acquire barrier, every
//! draw and the release barriers. Blur chains are separate submits, timed by the chain timer
//! (`pass.rs`) and reported next to them.
//!
//! ```text
//! RUST_LOG=skarn::gpu=debug skarn
//! gpu: 240 frames, frame ms p50 0.112 p95 0.140 p99 0.151 max 0.160; chains 30 p50 0.310 ...
//! ```

use std::time::{Duration, Instant};

use ash::vk;

use super::frame::Pass;
use super::{Device, VulkanRenderer, MAX_FRAME_SLOTS};

/// Environment variable that turns the frame timestamps on: `1`, or `passes` for the split.
pub const TIMING_VAR: &str = "SKARN_GPU_TIMING";

/// Queries per frame slot: the frame's first timestamp, one per change of pass and the last.
const QUERIES_PER_SLOT: u32 = 48;

/// The most samples kept for [`VulkanRenderer::take_gpu_samples`] (older ones are dropped).
const MAX_SAMPLES: usize = 1 << 16;

/// How the GPU time of frames is measured.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GpuTiming {
    Off,
    /// Two timestamps per frame.
    Total,
    /// A timestamp at every change of the kind of draw as well.
    Passes,
}

impl GpuTiming {
    /// The mode the environment and the log filter ask for.
    pub(crate) fn from_environment() -> GpuTiming {
        match std::env::var(TIMING_VAR).as_deref() {
            Ok("passes") => return GpuTiming::Passes,
            Ok("1") => return GpuTiming::Total,
            _ => {}
        }
        if tracing::enabled!(target: "skarn::gpu", tracing::Level::TRACE) {
            GpuTiming::Passes
        } else if tracing::enabled!(target: "skarn::gpu", tracing::Level::DEBUG) {
            GpuTiming::Total
        } else {
            GpuTiming::Off
        }
    }
}

/// The GPU time of one frame, in nanoseconds.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct GpuSample {
    /// First timestamp to last.
    pub total_ns: u64,
    /// Start of the frame up to the first draw: the acquire barrier and the begin of rendering.
    /// Zero unless timing the passes.
    pub setup_ns: u64,
    /// Time spent in draws of each [`Pass`], indexed by `Pass as usize`. Zero unless timing the
    /// passes.
    pub pass_ns: [u64; PASS_KINDS],
}

/// The kinds of [`Pass`].
pub const PASS_KINDS: usize = 6;

/// The timestamps of a frame being recorded.
#[derive(Debug)]
pub(super) struct FrameTimestamps {
    first_query: u32,
    /// Timestamps written so far.
    written: u32,
    /// The kind of draw the frame is in; interval `i` of `kinds` is between timestamps `i` and
    /// `i + 1`, `None` being the setup before the first draw.
    current: Option<Pass>,
    kinds: Vec<Option<Pass>>,
    passes: bool,
}

/// A submitted frame waiting for its figures.
#[derive(Debug)]
struct Pending {
    value: u64,
    first_query: u32,
    written: u32,
    kinds: Vec<Option<Pass>>,
}

/// The query pool, the frames waiting to be read and the figures collected.
#[derive(Debug)]
pub(crate) struct GpuTimer {
    mode: GpuTiming,
    /// Whether to write the `skarn::gpu` summary.
    log: bool,
    pool: vk::QueryPool,
    period: f32,
    mask: u64,
    unsupported: bool,
    pending: Vec<Option<Pending>>,
    samples: Vec<GpuSample>,
    chains: Vec<u64>,
    window_start: Option<Instant>,
}

impl GpuTimer {
    pub(crate) fn new(mode: GpuTiming) -> GpuTimer {
        GpuTimer {
            mode,
            log: mode != GpuTiming::Off && tracing::enabled!(target: "skarn::gpu", tracing::Level::DEBUG),
            pool: vk::QueryPool::null(),
            period: 0.0,
            mask: u64::MAX,
            unsupported: false,
            pending: Vec::new(),
            samples: Vec::new(),
            chains: Vec::new(),
            window_start: None,
        }
    }

    /// Keeps the chain times a reader took, for the `skarn::gpu` summary and the benchmark.
    pub(crate) fn note_chains(&mut self, times: &[u64]) {
        if self.chains.len() + times.len() > MAX_SAMPLES {
            self.chains.clear();
        }
        self.chains.extend_from_slice(times);
    }

    pub(crate) fn mode(&self) -> GpuTiming {
        self.mode
    }

    pub(crate) fn set_mode(&mut self, mode: GpuTiming) {
        self.mode = mode;
    }

    /// Makes the pool the first time it is needed; `false` when the queue cannot time.
    fn ready(&mut self, device: &Device) -> bool {
        if self.pool != vk::QueryPool::null() {
            return true;
        }
        if self.unsupported {
            return false;
        }
        match timestamp_support(device) {
            Some((period, mask)) => {
                let info = vk::QueryPoolCreateInfo::default()
                    .query_type(vk::QueryType::TIMESTAMP)
                    .query_count(MAX_FRAME_SLOTS as u32 * QUERIES_PER_SLOT);
                // SAFETY: valid create info.
                match unsafe { device.device.create_query_pool(&info, None) } {
                    Ok(pool) => {
                        self.pool = pool;
                        self.period = period;
                        self.mask = mask;
                        self.pending.resize_with(MAX_FRAME_SLOTS, || None);
                        return true;
                    }
                    Err(err) => tracing::warn!(target: "skarn::gpu", ?err, "cannot create the timestamp pool"),
                }
            }
            None => tracing::warn!(target: "skarn::gpu", "this queue cannot write timestamps"),
        }
        self.unsupported = true;
        false
    }

    /// Destroys the pool. The device must be idle.
    ///
    /// # Safety
    ///
    /// No submitted command buffer may still use the pool.
    pub(crate) unsafe fn destroy(&mut self, device: &ash::Device) {
        if self.pool != vk::QueryPool::null() {
            device.destroy_query_pool(self.pool, None);
            self.pool = vk::QueryPool::null();
        }
    }

    /// Reads the figures of the frame in `slot` if it is waiting for them and the GPU has
    /// finished it (`completed` is the timeline's value).
    fn read_slot(&mut self, device: &ash::Device, slot: usize, completed: u64) {
        let Some(Some(pending)) = self.pending.get(slot) else {
            return;
        };
        if pending.value > completed {
            return;
        }
        let pending = self.pending[slot].take().expect("checked above");
        let mut ticks = [0u64; QUERIES_PER_SLOT as usize];
        let count = pending.written as usize;
        // SAFETY: the timestamps were written by a submit the timeline has passed, so every
        // result is available and the call does not wait.
        let read = unsafe {
            device.get_query_pool_results(
                self.pool,
                pending.first_query,
                &mut ticks[..count],
                vk::QueryResultFlags::TYPE_64,
            )
        };
        if read.is_err() || count < 2 {
            return;
        }
        let ns = |from: u64, to: u64| (to.wrapping_sub(from) & self.mask) as f64 * f64::from(self.period);
        let mut sample = GpuSample {
            total_ns: ns(ticks[0], ticks[count - 1]) as u64,
            ..GpuSample::default()
        };
        for (index, kind) in pending.kinds.iter().enumerate().take(count - 1) {
            let span = ns(ticks[index], ticks[index + 1]) as u64;
            match kind {
                Some(pass) => sample.pass_ns[*pass as usize] += span,
                None => sample.setup_ns += span,
            }
        }
        if self.samples.len() >= MAX_SAMPLES {
            self.samples.drain(..MAX_SAMPLES / 2);
        }
        self.samples.push(sample);
    }
}

/// Nanoseconds per timestamp tick and the valid bits' mask, when the queue can time.
pub(super) fn timestamp_support(device: &Device) -> Option<(f32, u64)> {
    // SAFETY: the instance and the physical device are alive as long as `device` is.
    let bits = unsafe {
        device
            .instance
            .get_physical_device_queue_family_properties(device.physical)
            .get(device.queue_family as usize)
            .map_or(0, |family| family.timestamp_valid_bits)
    };
    if bits == 0 || device.limits.timestamp_period <= 0.0 || device.limits.timestamp_compute_and_graphics == 0 {
        return None;
    }
    let mask = if bits >= 64 { u64::MAX } else { (1u64 << bits) - 1 };
    Some((device.limits.timestamp_period, mask))
}

impl FrameTimestamps {
    /// Notes a draw of `pass` about to be recorded: a timestamp when the kind changes (and the
    /// passes are timed).
    pub(super) fn mark(&mut self, renderer: &VulkanRenderer, cb: vk::CommandBuffer, pass: Pass) {
        if !self.passes || self.current == Some(pass) || self.written + 1 >= QUERIES_PER_SLOT {
            return;
        }
        self.write(renderer, cb);
        self.kinds.push(self.current);
        self.current = Some(pass);
    }

    fn write(&mut self, renderer: &VulkanRenderer, cb: vk::CommandBuffer) {
        // SAFETY: `cb` is recording, the pool is ours and the query was reset by `begin_frame`.
        unsafe {
            renderer.device.device.cmd_write_timestamp2(
                cb,
                vk::PipelineStageFlags2::ALL_COMMANDS,
                renderer.gpu_timer.pool,
                self.first_query + self.written,
            );
        }
        self.written += 1;
    }

    /// Writes the frame's last timestamp.
    pub(super) fn end(&mut self, renderer: &VulkanRenderer, cb: vk::CommandBuffer) {
        if self.passes {
            self.kinds.push(self.current);
        }
        self.write(renderer, cb);
    }
}

impl VulkanRenderer {
    /// Starts the timestamps of a frame recording into `slot`: resets its queries and writes the
    /// first one at the head of the acquire command buffer. `None` while timing is off.
    pub(super) fn begin_frame_timing(&mut self, slot: usize, cb_acquire: vk::CommandBuffer) -> Option<FrameTimestamps> {
        if self.gpu_timer.mode == GpuTiming::Off || !self.gpu_timer.ready(&self.device) {
            return None;
        }
        // The figures of the slot's previous frame must be read before its queries are reset.
        if let Ok(completed) = self.completed_value() {
            self.gpu_timer.read_slot(&self.device.device, slot, completed);
        }
        let first_query = slot as u32 * QUERIES_PER_SLOT;
        // SAFETY: `cb_acquire` is recording and the slot's queries are not in use (its previous
        // frame has completed and was read above).
        unsafe {
            self.device
                .device
                .cmd_reset_query_pool(cb_acquire, self.gpu_timer.pool, first_query, QUERIES_PER_SLOT);
        }
        let mut timestamps = FrameTimestamps {
            first_query,
            written: 0,
            current: None,
            kinds: Vec::new(),
            passes: self.gpu_timer.mode == GpuTiming::Passes,
        };
        timestamps.write(self, cb_acquire);
        Some(timestamps)
    }

    /// Hands the timestamps of a submitted frame to the timer, to be read once `value` has
    /// completed.
    pub(super) fn frame_timing_submitted(&mut self, slot: usize, timestamps: FrameTimestamps, value: u64) {
        if let Some(entry) = self.gpu_timer.pending.get_mut(slot) {
            *entry = Some(Pending {
                value,
                first_query: timestamps.first_query,
                written: timestamps.written,
                kinds: timestamps.kinds,
            });
        }
    }

    /// Reads the figures of every finished frame and writes the `skarn::gpu` summary when a
    /// second of it is complete. Cheap while timing is off.
    pub(crate) fn poll_gpu_timing(&mut self) {
        if self.gpu_timer.mode == GpuTiming::Off || self.gpu_timer.pool == vk::QueryPool::null() {
            return;
        }
        let Ok(completed) = self.completed_value() else {
            return;
        };
        for slot in 0..self.gpu_timer.pending.len() {
            self.gpu_timer.read_slot(&self.device.device, slot, completed);
        }
        if !crate::effects::stats::timing_enabled() {
            // Nobody else reads the chains' figures (this keeps them for the summary).
            let _ = self.take_chain_timings();
        }
        if self.gpu_timer.log {
            self.log_gpu_summary(Instant::now());
        }
    }

    fn log_gpu_summary(&mut self, now: Instant) {
        let timer = &mut self.gpu_timer;
        let start = *timer.window_start.get_or_insert(now);
        if now.saturating_duration_since(start) < Duration::from_secs(1) {
            return;
        }
        timer.window_start = Some(now);
        if timer.samples.is_empty() && timer.chains.is_empty() {
            return;
        }
        let samples = std::mem::take(&mut timer.samples);
        let chains = std::mem::take(&mut timer.chains);
        tracing::debug!(target: "skarn::gpu", "{}", summary_line(&samples, &chains));
    }

    /// The timing mode in force.
    pub fn gpu_timing(&self) -> GpuTiming {
        self.gpu_timer.mode()
    }

    /// Turns the GPU timing of frames and blur chains on, off, or into the per-pass mode.
    pub fn set_gpu_timing(&mut self, mode: GpuTiming) {
        self.gpu_timer.set_mode(mode);
        self.chain_timer
            .set_enabled(mode != GpuTiming::Off || crate::effects::stats::timing_enabled());
    }

    /// The frames the GPU finished since the last call (never waits), oldest first.
    pub fn take_gpu_samples(&mut self) -> Vec<GpuSample> {
        self.poll_gpu_timing();
        std::mem::take(&mut self.gpu_timer.samples)
    }

    /// The GPU time of the blur chains collected by the polling since the last call, in
    /// nanoseconds (empty while another reader takes them: `SKARN_EFFECTS_TIMING`).
    pub fn take_gpu_chains(&mut self) -> Vec<u64> {
        std::mem::take(&mut self.gpu_timer.chains)
    }
}

/// The value at quantile `q` (0 to 1) of an ascending list.
pub fn quantile(sorted: &[u64], q: f64) -> u64 {
    if sorted.is_empty() {
        return 0;
    }
    let index = ((sorted.len() - 1) as f64 * q).round() as usize;
    sorted[index.min(sorted.len() - 1)]
}

/// The `skarn::gpu` line for a second of frames and chains.
pub(crate) fn summary_line(samples: &[GpuSample], chains: &[u64]) -> String {
    let ms = |ns: u64| ns as f64 / 1e6;
    let describe = |label: &str, mut values: Vec<u64>| {
        values.sort_unstable();
        format!(
            "{label} {} p50 {:.3} p95 {:.3} p99 {:.3} max {:.3} ms",
            values.len(),
            ms(quantile(&values, 0.5)),
            ms(quantile(&values, 0.95)),
            ms(quantile(&values, 0.99)),
            ms(values.last().copied().unwrap_or(0)),
        )
    };
    let mut line = describe("frames", samples.iter().map(|s| s.total_ns).collect());
    if !chains.is_empty() {
        line.push_str("; ");
        line.push_str(&describe("chains", chains.to_vec()));
    }
    if samples
        .iter()
        .any(|s| s.setup_ns > 0 || s.pass_ns.iter().any(|ns| *ns > 0))
        && !samples.is_empty()
    {
        let mean = |f: &dyn Fn(&GpuSample) -> u64| ms(samples.iter().map(f).sum::<u64>() / samples.len() as u64);
        line.push_str(&format!(
            "; mean ms setup {:.3} clear {:.3} solid {:.3} texture {:.3} shadow {:.3} backdrop {:.3}",
            mean(&|s| s.setup_ns),
            mean(&|s| s.pass_ns[Pass::Clear as usize]),
            mean(&|s| s.pass_ns[Pass::Solid as usize]),
            mean(&|s| s.pass_ns[Pass::Texture as usize]),
            mean(&|s| s.pass_ns[Pass::Shadow as usize]),
            mean(&|s| s.pass_ns[Pass::Backdrop as usize]),
        ));
    }
    line
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quantiles_of_a_sorted_list() {
        let values: Vec<u64> = (1..=100).collect();
        assert_eq!(quantile(&values, 0.0), 1);
        assert_eq!(quantile(&values, 0.5), 51);
        assert_eq!(quantile(&values, 0.99), 99);
        assert_eq!(quantile(&values, 1.0), 100);
        assert_eq!(quantile(&[], 0.5), 0);
    }

    #[test]
    fn the_summary_names_frames_and_chains() {
        let samples = [GpuSample {
            total_ns: 150_000,
            ..GpuSample::default()
        }; 3];
        let line = summary_line(&samples, &[300_000]);
        assert!(line.starts_with("frames 3 p50 0.150"), "{line}");
        assert!(line.contains("chains 1 p50 0.300"), "{line}");
        assert!(!line.contains("setup"), "{line}");
    }
}
