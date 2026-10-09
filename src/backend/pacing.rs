//! Frame pacing: when the render that follows a page flip starts, why the pointer image was
//! refused the cursor plane, and the once-a-second `skarn::frames` summary an output writes
//! while it draws.
//!
//! # The render after a flip
//!
//! A frame is queued as soon as it is rendered and the display shows it at the next vblank, so a
//! render must be *done* before that vblank to be shown at it. The render after a flip used to
//! start at a fixed 0.6 of a frame, which leaves 1.7 ms at 240 Hz: a render that costs more
//! (building the element list, the damage, the frame callbacks and the atomic commit of a 4K
//! output) is committed after the vblank and shown at the one after, and since the next render
//! only starts after that flip, the output settles at every second or fourth vblank: 120 or 60
//! frames a second, which is a pointer that moves at 60 Hz on a 240 Hz display. [`Cost`] keeps
//! what a render of the output recently took (from the timer to the committed frame) and
//! [`repaint_delay`] starts it that much (and a margin) before the next vblank, never later than
//! the 0.6 it always had and never before the vblank that has just passed.
//!
//! # The summary
//!
//! `RUST_LOG=skarn::frames=debug` writes one line per output per second while it draws (nothing
//! while it is idle): the display's refresh rate, how many frames the display showed (`flips`),
//! how many renders ran and how they ended, how many of the frames only moved the pointer on the
//! cursor plane (`cursor_plane_only`), the pointer motion events that arrived, the time between
//! flips, what a render cost, the flips that came a frame late, the vblanks the throttle held
//! back, when the pointer was drawn but kept off the cursor plane, why ([`cursor_refusal`]), and
//! when a fullscreen window was composited instead of scanned out, why ([`scanout_refusal`]).

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use super::damage::{Primary, Wake};
use crate::render::RenderTimes;

/// The latest the render after a flip starts, as a fraction of a frame after the flip: time for
/// the clients that answer the frame callbacks to commit before the render looks.
pub const LATEST_START: f64 = 0.6;

/// The time the render is started ahead of what it is expected to cost, for the commit that
/// follows it and the timer's own lateness.
pub const MARGIN: Duration = Duration::from_micros(500);

/// How many times the estimated cost is kept free before the vblank.
const HEADROOM: f64 = 1.5;

/// How long a window of the summary is.
pub const SUMMARY_INTERVAL: Duration = Duration::from_secs(1);

static POINTER_MOTION: AtomicU64 = AtomicU64::new(0);

/// Counts a pointer motion event (for the summary: how many arrive in a second).
pub fn count_pointer_motion() {
    POINTER_MOTION.fetch_add(1, Ordering::Relaxed);
}

/// What a render of one output recently took, from the moment its timer fired to the frame
/// being committed: a rise is taken at once, a fall slowly, so one cheap frame in a run of
/// expensive ones does not make the next render late.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Cost {
    estimate: Duration,
}

impl Cost {
    /// Takes a render that took `sample` into account.
    pub fn record(&mut self, sample: Duration) {
        self.estimate = if sample >= self.estimate {
            sample
        } else {
            (self.estimate * 7 + sample) / 8
        };
    }

    /// What the next render is expected to take.
    pub fn estimate(&self) -> Duration {
        self.estimate
    }
}

/// How long after a flip (`since_vblank` ago) the next render starts, for a display that shows a
/// frame every `frame` and a render that is expected to take `cost`: late enough that what the
/// clients commit in answer to the flip makes it ([`LATEST_START`] of a frame after the flip
/// at the most), early enough that the frame is committed before the next vblank, and never in
/// the past (zero: now).
pub fn repaint_delay(frame: Duration, cost: Duration, since_vblank: Duration) -> Duration {
    let latest = frame.mul_f64(LATEST_START);
    let lead = cost.mul_f64(HEADROOM) + MARGIN;
    let start = latest.min(frame.saturating_sub(lead));
    start.saturating_sub(since_vblank.min(frame))
}

/// Why the pointer image was drawn into the primary plane instead of going on the cursor plane;
/// what the frame can tell of it (the DRM compositor's own refusals are logged by Smithay at
/// `info`, `failed to test cursor plane`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CursorRefusal {
    /// Direct scanout is off (`SKARN_DISABLE_DIRECT_SCANOUT`, the display brightness scene).
    PlanesOff,
    /// The image is not drawn at its pixel size at the output's scale, which the plane's copy needs.
    SizeNotExact,
    /// The image is bigger than the cursor plane the device reports.
    BiggerThanPlane,
    /// A client's cursor surface that could not be converted to the output's encoding is drawn
    /// as a surface, which the plane does not take.
    ClientSurface,
    /// Part of the image is outside the output, where a driver may refuse a plane.
    PartlyOffOutput,
    /// Nothing above: the DRM compositor or the driver refused the plane (a failed test commit,
    /// the copy of the image).
    PlaneRefused,
}

impl CursorRefusal {
    /// The word the summary writes.
    pub fn name(self) -> &'static str {
        match self {
            CursorRefusal::PlanesOff => "planes-off",
            CursorRefusal::SizeNotExact => "size-not-exact",
            CursorRefusal::BiggerThanPlane => "bigger-than-plane",
            CursorRefusal::ClientSurface => "client-surface-not-converted",
            CursorRefusal::PartlyOffOutput => "partly-off-output",
            CursorRefusal::PlaneRefused => "plane-refused",
        }
    }
}

/// Why a fullscreen window was composited into the primary plane instead of being scanned out;
/// what the element list can tell of it (the DRM compositor's own refusals are logged by Smithay,
/// `skarn::damage=trace` shows what changed).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScanoutRefusal {
    /// Direct scanout is off (`SKARN_DISABLE_DIRECT_SCANOUT`, the display brightness scene).
    PlanesOff,
    /// Something is in front of the window (an overlay, a panel surface, a popup).
    Covered,
    /// The window's pixels are not in the output's encoding (SDR on an HDR output, scRGB): the
    /// shader converts them.
    Colour,
    /// The window is clipped to rounded corners or drawn translucent.
    CornerOrOpacity,
    /// The DRM compositor found the buffer's format (with its modifier) not among the primary
    /// plane's: nothing was tested.
    FormatUnsupported,
    /// The format is the plane's, and the kernel's test commit with the buffer on the plane failed
    /// (the driver refuses this combination: the buffer with the swapchain's format on the
    /// connector, a size, a modifier, a colour setting).
    TestFailed,
    /// Nothing above and nothing known of why: the buffer could not be a framebuffer, or the frame
    /// is not the window alone.
    PlaneRefused,
}

impl ScanoutRefusal {
    /// The word the summary writes.
    pub fn name(self) -> &'static str {
        match self {
            ScanoutRefusal::PlanesOff => "planes-off",
            ScanoutRefusal::Covered => "covered",
            ScanoutRefusal::Colour => "colour-conversion",
            ScanoutRefusal::CornerOrOpacity => "corner-or-opacity",
            ScanoutRefusal::FormatUnsupported => "plane-format-unsupported",
            ScanoutRefusal::TestFailed => "plane-test-failed",
            ScanoutRefusal::PlaneRefused => "plane-refused",
        }
    }
}

/// What the DRM compositor said of the topmost surface when it did not take the primary plane
/// (`RenderingReason` of its presentation state).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PlaneVerdict {
    /// No reason given: it did not get as far as a test.
    Unknown,
    /// The format and modifier are not the plane's.
    Format,
    /// The test commit failed.
    Test,
}

/// What is known of the topmost client surface of a fullscreen output's list.
#[derive(Clone, Copy, Debug)]
pub struct ScanoutCheck {
    /// The frame was allowed to use planes.
    pub planes_allowed: bool,
    /// Elements in front of the surface that are not the pointer.
    pub above: usize,
    /// The surface's pixels are in the output's encoding.
    pub passthrough: bool,
    /// The surface is clipped to rounded corners.
    pub corner: bool,
    pub alpha: f32,
    /// What the DRM compositor said of the surface.
    pub verdict: PlaneVerdict,
}

/// The first reason found why a fullscreen window is not scanned out, in the order of how often it
/// is the one.
pub fn scanout_refusal(check: &ScanoutCheck) -> ScanoutRefusal {
    if !check.planes_allowed {
        ScanoutRefusal::PlanesOff
    } else if check.above > 0 {
        ScanoutRefusal::Covered
    } else if !check.passthrough {
        ScanoutRefusal::Colour
    } else if check.corner || check.alpha < 1.0 {
        ScanoutRefusal::CornerOrOpacity
    } else {
        match check.verdict {
            PlaneVerdict::Format => ScanoutRefusal::FormatUnsupported,
            PlaneVerdict::Test => ScanoutRefusal::TestFailed,
            PlaneVerdict::Unknown => ScanoutRefusal::PlaneRefused,
        }
    }
}

/// What is known of the pointer image of a frame whose pointer did not go on the cursor plane.
#[derive(Clone, Copy, Debug)]
pub struct CursorCheck {
    /// The frame was allowed to use the cursor plane (not [`CursorRefusal::PlanesOff`]).
    pub planes_allowed: bool,
    /// The image is the compositor's named one (else a client's surface).
    pub named: bool,
    /// A client's `wl_shm` cursor was converted to the output's encoding.
    pub converted: bool,
    /// Whether the named image is drawn at its pixel size ([`super::render_elements::fits_cursor_plane`]).
    pub exact_size: bool,
    /// The image's size in pixels and the largest buffer of the cursor plane.
    pub size: (u32, u32),
    pub plane_max: Option<(u32, u32)>,
    /// The image's rectangle (x, y, width, height, physical pixels) and the output's size.
    pub rect: (i32, i32, i32, i32),
    pub output: (i32, i32),
}

/// The first reason found why the pointer cannot go on the cursor plane, checked in the order of
/// how often it is the one.
pub fn cursor_refusal(check: &CursorCheck) -> CursorRefusal {
    if !check.planes_allowed {
        return CursorRefusal::PlanesOff;
    }
    if check.named && !check.exact_size {
        return CursorRefusal::SizeNotExact;
    }
    if !check.named && !check.converted {
        return CursorRefusal::ClientSurface;
    }
    if check
        .plane_max
        .is_some_and(|(w, h)| check.size.0 > w || check.size.1 > h)
    {
        return CursorRefusal::BiggerThanPlane;
    }
    let (x, y, w, h) = check.rect;
    if x < 0 || y < 0 || x + w > check.output.0 || y + h > check.output.1 {
        return CursorRefusal::PartlyOffOutput;
    }
    CursorRefusal::PlaneRefused
}

/// What one render did, for the summary.
#[derive(Clone, Copy, Debug)]
pub struct RenderNote {
    pub wake: Wake,
    /// A frame was queued.
    pub rendered: bool,
    pub primary: Primary,
    /// The pointer went on the cursor plane in the frame.
    pub cursor_plane: bool,
    /// The pointer was drawn, and why it was not on the cursor plane when it was not.
    pub pointer: bool,
    pub refusal: Option<CursorRefusal>,
    /// Why a fullscreen window was composited, when it was.
    pub scanout: Option<ScanoutRefusal>,
    /// From the render's timer to the committed frame.
    pub cost: Duration,
    /// Where it went.
    pub stages: Stages,
}

/// A render that took longer than this is written to the log with its stages as it happens
/// (`skarn::frames`), at most [`SLOW_RENDER_EVERY`] apart: the summary averages the stall away.
pub const SLOW_RENDER: Duration = Duration::from_millis(3);
pub const SLOW_RENDER_EVERY: Duration = Duration::from_millis(250);

/// The parts of the `elements` stage, in the order they run.
#[derive(Clone, Copy, Debug, Default)]
pub struct ElementParts {
    /// The refresh rate mode (a VRR switch tests a commit) and the pointer's elements.
    pub pointer: Duration,
    /// The panel's scene: its start of frame (the image uploads left over).
    pub panel: Duration,
    /// Skarn's overlays and the panel's secure and popup bands.
    pub overlays: Duration,
    /// The windows, their decorations, the panel's bar and the backdrops' tracking.
    pub windows: Duration,
    /// The padding and the panel's end of frame (the uploads asked for ahead).
    pub rest: Duration,
}

impl Stages {
    /// The stages as a log line, in ms.
    pub fn describe(&self) -> String {
        let ms = |duration: Duration| duration.as_secs_f64() * 1000.0;
        let r = &self.renderer;
        format!(
            "before {:.2} elements {:.2} (pointer {:.2} panel {:.2} overlays {:.2} windows {:.2} rest {:.2}) blur {:.2} \
             compose {:.2} (renderer {:.2}: housekeeping {:.2} slot-wait {:.2} submit {:.2} export {:.2} sync-wait {:.2} \
             import {:.2}) queue {:.2} after {:.2}",
            ms(self.before),
            ms(self.elements),
            ms(self.parts.pointer),
            ms(self.parts.panel),
            ms(self.parts.overlays),
            ms(self.parts.windows),
            ms(self.parts.rest),
            ms(self.blur),
            ms(self.compose),
            ms(r.frame),
            ms(r.housekeeping),
            ms(r.slot_wait),
            ms(r.submit),
            ms(r.export),
            ms(r.sync_wait),
            ms(r.import),
            ms(self.queue),
            ms(self.after),
        )
    }
}

/// The stages of a render, in the order they run, for the summary.
#[derive(Clone, Copy, Debug, Default)]
pub struct Stages {
    /// From the render's timer to the start of the render: the commit-timing barriers, the
    /// pointer's image.
    pub before: Duration,
    /// The pointer, the element lists and the panel's scene.
    pub elements: Duration,
    /// Where `elements` went (the slow-render line only).
    pub parts: ElementParts,
    /// The blur jobs (CPU side, their GPU work is recorded and submitted here too).
    pub blur: Duration,
    /// `DrmCompositor::render_frame`: plane assignment with its test commits, and the renderer.
    pub compose: Duration,
    /// `DrmCompositor::queue_frame`: the atomic commit.
    pub queue: Duration,
    /// Everything after the frame is queued: damage accounting, feedback.
    pub after: Duration,
    /// What the renderer's stages inside `compose` (and the blur) took.
    pub renderer: RenderTimes,
}

/// The counters of one output's current window of the summary.
#[derive(Debug, Default)]
pub struct FrameRates {
    started: Option<Instant>,
    last_flip: Option<Instant>,
    motion_at_start: u64,
    flips: u64,
    interval_total: Duration,
    interval_max: Duration,
    late_flips: u64,
    throttled: u64,
    renders: u64,
    frames: u64,
    empty: u64,
    deferred: u64,
    cursor_plane_frames: u64,
    cursor_plane_only: u64,
    primary_frames: u64,
    pointer_frames: u64,
    cost_total: Duration,
    cost_max: Duration,
    refusals: [u64; 6],
    scanout_refusals: [u64; 7],
    stages: Stages,
    stages_max: Stages,
    after_flip: u64,
    /// When a repaint was first asked for since the last render started (`None`: none waits).
    requested: Option<Instant>,
    wait_max: Duration,
    /// When the frame in flight was queued, and the longest a frame took to be shown.
    queued: Option<Instant>,
    flight_max: Duration,
}

impl FrameRates {
    /// Something asked for a repaint (a commit, the pointer): the first one since the last render
    /// starts the clock of the wait for it.
    pub fn requested(&mut self, now: Instant) {
        self.requested.get_or_insert(now);
    }

    /// A frame was queued for the display.
    pub fn queued(&mut self, now: Instant) {
        self.queued = Some(now);
    }

    /// A render ran.
    pub fn render(&mut self, now: Instant, note: &RenderNote) {
        self.open(now);
        self.renders += 1;
        if let Some(requested) = self.requested.take() {
            // The wait ends where the render began, not where it ended.
            self.wait_max = self.wait_max.max(now.saturating_duration_since(requested).saturating_sub(note.cost));
        }
        if note.wake == Wake::AfterFlip {
            self.after_flip += 1;
        }
        if !note.rendered {
            self.empty += 1;
            return;
        }
        self.frames += 1;
        self.cost_total += note.cost;
        self.cost_max = self.cost_max.max(note.cost);
        self.add_stages(&note.stages);
        if note.cursor_plane {
            self.cursor_plane_frames += 1;
            if note.primary != Primary::Painted {
                self.cursor_plane_only += 1;
            }
        }
        if note.primary == Primary::Painted {
            self.primary_frames += 1;
        }
        if let Some(reason) = note.scanout {
            self.scanout_refusals[reason as usize] += 1;
        }
        if note.pointer {
            self.pointer_frames += 1;
            if let (false, Some(reason)) = (note.cursor_plane, note.refusal) {
                self.refusals[reason as usize] += 1;
            }
        }
    }

    fn add_stages(&mut self, stages: &Stages) {
        let (total, max) = (&mut self.stages, &mut self.stages_max);
        total.before += stages.before;
        total.elements += stages.elements;
        total.blur += stages.blur;
        total.compose += stages.compose;
        total.queue += stages.queue;
        total.after += stages.after;
        total.renderer.add(&stages.renderer);
        max.before = max.before.max(stages.before);
        max.elements = max.elements.max(stages.elements);
        max.blur = max.blur.max(stages.blur);
        max.compose = max.compose.max(stages.compose);
        max.queue = max.queue.max(stages.queue);
        max.after = max.after.max(stages.after);
        let (m, s) = (&mut max.renderer, &stages.renderer);
        m.slot_wait = m.slot_wait.max(s.slot_wait);
        m.submit = m.submit.max(s.submit);
        m.export = m.export.max(s.export);
        m.sync_wait = m.sync_wait.max(s.sync_wait);
        m.import = m.import.max(s.import);
        m.frame = m.frame.max(s.frame);
    }

    /// The stages part of the summary: the average of each stage per queued frame, and the
    /// longest the ones that wait took.
    fn stages_line(&self) -> String {
        let frames = self.frames.max(1) as f64;
        let ms = |duration: Duration| duration.as_secs_f64() * 1000.0;
        let avg = |duration: Duration| ms(duration) / frames;
        let (s, m) = (&self.stages, &self.stages_max);
        let r = &s.renderer;
        let renderer_frames = r.frames.max(1) as f64;
        format!(
            "stages avg ms: before {:.2} elements {:.2} blur {:.2} compose {:.2} (renderer {:.2}: housekeeping {:.2} submit {:.2} \
             export {:.2} slot-wait {:.2} sync-wait {:.2} import {:.2}; {} slot waits on a busy GPU) queue {:.2} after {:.2}; \
             max ms: before {:.2} elements {:.2} compose {:.2} queue {:.2} submit {:.2} export {:.2} slot-wait {:.2} sync-wait {:.2} import {:.2}",
            avg(s.before),
            avg(s.elements),
            avg(s.blur),
            avg(s.compose),
            ms(r.frame) / renderer_frames,
            ms(r.housekeeping) / renderer_frames,
            ms(r.submit) / renderer_frames,
            ms(r.export) / renderer_frames,
            ms(r.slot_wait) / renderer_frames,
            ms(r.sync_wait) / renderer_frames,
            ms(r.import) / renderer_frames,
            r.blocked,
            avg(s.queue),
            avg(s.after),
            ms(m.before),
            ms(m.elements),
            ms(m.compose),
            ms(m.queue),
            ms(m.renderer.submit),
            ms(m.renderer.export),
            ms(m.renderer.slot_wait),
            ms(m.renderer.sync_wait),
            ms(m.renderer.import),
        )
    }

    /// A render found a flip in flight and left the frame to the one after it.
    pub fn deferred(&mut self, now: Instant) {
        self.open(now);
        self.deferred += 1;
    }

    /// A page flip completed `frame` after the one before it was expected. `throttled`: the
    /// vblank came too early and was held back.
    pub fn flip(&mut self, now: Instant, frame: Duration, throttled: bool) {
        self.open(now);
        if throttled {
            self.throttled += 1;
            return;
        }
        self.flips += 1;
        if let Some(queued) = self.queued.take() {
            self.flight_max = self.flight_max.max(now.saturating_duration_since(queued));
        }
        if let Some(last) = self.last_flip {
            let interval = now.saturating_duration_since(last);
            self.interval_total += interval;
            self.interval_max = self.interval_max.max(interval);
            if interval > frame.mul_f64(1.5) {
                self.late_flips += 1;
            }
        }
        self.last_flip = Some(now);
    }

    fn open(&mut self, now: Instant) {
        if self.started.is_none() {
            self.started = Some(now);
            self.motion_at_start = POINTER_MOTION.load(Ordering::Relaxed);
        }
    }

    /// The line for the window that began at `started`, when [`SUMMARY_INTERVAL`] has passed;
    /// the window starts over.
    pub fn take_summary(&mut self, now: Instant, output: &str, refresh_mhz: i32) -> Option<String> {
        let started = self.started?;
        let window = now.saturating_duration_since(started);
        if window < SUMMARY_INTERVAL {
            return None;
        }
        let seconds = window.as_secs_f64();
        let per_second = |count: u64| count as f64 / seconds;
        let ms = |duration: Duration| duration.as_secs_f64() * 1000.0;
        let motion = POINTER_MOTION.load(Ordering::Relaxed).saturating_sub(self.motion_at_start);
        let intervals = self.flips.saturating_sub(1).max(1);
        let reasons: Vec<String> = [
            CursorRefusal::PlanesOff,
            CursorRefusal::SizeNotExact,
            CursorRefusal::BiggerThanPlane,
            CursorRefusal::ClientSurface,
            CursorRefusal::PartlyOffOutput,
            CursorRefusal::PlaneRefused,
        ]
        .into_iter()
        .filter(|reason| self.refusals[*reason as usize] > 0)
        .map(|reason| format!("{}={}", reason.name(), self.refusals[reason as usize]))
        .collect();
        let composited: Vec<String> = [
            ScanoutRefusal::PlanesOff,
            ScanoutRefusal::Covered,
            ScanoutRefusal::Colour,
            ScanoutRefusal::CornerOrOpacity,
            ScanoutRefusal::FormatUnsupported,
            ScanoutRefusal::TestFailed,
            ScanoutRefusal::PlaneRefused,
        ]
        .into_iter()
        .filter(|reason| self.scanout_refusals[*reason as usize] > 0)
        .map(|reason| format!("{}={}", reason.name(), self.scanout_refusals[reason as usize]))
        .collect();
        let line = format!(
            "{output}: {:.0} flips/s of {:.1} Hz, {:.0} renders/s ({} empty, {} after-flip, {} deferred), \
             {:.0} cursor-plane frames/s ({:.0} cursor-plane-only), {:.0} primary frames/s, {} pointer frames, \
             {:.0} motion events/s, flip interval avg {:.2} max {:.2} ms, {} late, {} throttled vblanks, \
             render cost avg {:.2} max {:.2} ms, longest wait for a repaint {:.2} ms, longest flight {:.2} ms, \
             pointer off the plane: {}, fullscreen window composited: {}; {}",
            per_second(self.flips),
            f64::from(refresh_mhz) / 1000.0,
            per_second(self.renders),
            self.empty,
            self.after_flip,
            self.deferred,
            per_second(self.cursor_plane_frames),
            per_second(self.cursor_plane_only),
            per_second(self.primary_frames),
            self.pointer_frames,
            per_second(motion),
            ms(self.interval_total) / intervals as f64,
            ms(self.interval_max),
            self.late_flips,
            self.throttled,
            ms(self.cost_total) / self.frames.max(1) as f64,
            ms(self.cost_max),
            ms(self.wait_max),
            ms(self.flight_max),
            if reasons.is_empty() { "none".to_owned() } else { reasons.join(" ") },
            if composited.is_empty() { "none".to_owned() } else { composited.join(" ") },
            self.stages_line(),
        );
        // The next window starts with the next event; the flip that closes this one is the
        // first interval of the next.
        let (last_flip, requested, queued) = (self.last_flip, self.requested, self.queued);
        *self = FrameRates::default();
        self.last_flip = last_flip;
        self.requested = requested;
        self.queued = queued;
        Some(line)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const F240: Duration = Duration::from_micros(4167);
    const F60: Duration = Duration::from_micros(16_667);

    #[test]
    fn a_cheap_render_starts_as_late_as_it_always_did() {
        // 0.6 of a frame: at 60 Hz 10 ms, with the flip just seen.
        let delay = repaint_delay(F60, Duration::from_micros(800), Duration::ZERO);
        assert_eq!(delay, F60.mul_f64(0.6));
        assert_eq!(repaint_delay(F240, Duration::from_micros(100), Duration::ZERO), F240.mul_f64(0.6));
    }

    #[test]
    fn a_render_that_costs_a_third_of_a_frame_starts_before_the_old_time() {
        // 1.4 ms at 240 Hz: 0.6 of a frame is 2.5 ms and leaves 1.67 ms, which a render that costs
        // 1.4 ms and its commit do not fit in; it starts at 4.17 - 1.5 * 1.4 - 0.5 = 1.57 ms.
        let delay = repaint_delay(F240, Duration::from_micros(1400), Duration::ZERO);
        assert!(delay < F240.mul_f64(0.6), "{delay:?}");
        assert!(delay + Duration::from_micros(1400) + MARGIN < F240, "{delay:?}");
    }

    #[test]
    fn a_render_that_costs_a_frame_starts_at_once() {
        assert_eq!(repaint_delay(F240, F240, Duration::ZERO), Duration::ZERO);
        assert_eq!(repaint_delay(F240, F240 * 3, Duration::ZERO), Duration::ZERO);
    }

    #[test]
    fn the_time_since_the_flip_counts() {
        // The flip event was handled 1 ms after the vblank: the timer is 1 ms shorter.
        let cost = Duration::from_micros(400);
        let at_once = repaint_delay(F240, cost, Duration::ZERO);
        let later = repaint_delay(F240, cost, Duration::from_millis(1));
        assert_eq!(at_once - later, Duration::from_millis(1));
        // Past the start: now. A flip event handled a whole frame late too.
        assert_eq!(repaint_delay(F240, cost, F240), Duration::ZERO);
        assert_eq!(repaint_delay(F240, cost, F240 * 5), Duration::ZERO);
    }

    #[test]
    fn the_cost_rises_at_once_and_falls_slowly() {
        let mut cost = Cost::default();
        cost.record(Duration::from_millis(2));
        assert_eq!(cost.estimate(), Duration::from_millis(2));
        cost.record(Duration::from_millis(1));
        assert!(cost.estimate() > Duration::from_micros(1800), "{:?}", cost.estimate());
        for _ in 0..60 {
            cost.record(Duration::from_millis(1));
        }
        assert!(cost.estimate() < Duration::from_micros(1010), "{:?}", cost.estimate());
        cost.record(Duration::from_millis(4));
        assert_eq!(cost.estimate(), Duration::from_millis(4));
    }

    /// The frame loop at 240 Hz as a model: each render starts `delay` after the vblank that
    /// showed the previous frame and is shown at the first vblank after it is committed.
    fn frames_per_second(frame: Duration, cost: Duration, adaptive: bool) -> f64 {
        let mut estimate = Cost::default();
        let mut vblank = Duration::ZERO;
        let mut shown = 0u32;
        while vblank < Duration::from_secs(1) {
            let delay = if adaptive {
                repaint_delay(frame, estimate.estimate(), Duration::ZERO)
            } else {
                frame.mul_f64(LATEST_START)
            };
            let committed = vblank + delay + cost;
            // The first vblank at or after the commit.
            let mut next = vblank + frame;
            while next < committed {
                next += frame;
            }
            estimate.record(cost);
            vblank = next;
            shown += 1;
        }
        f64::from(shown)
    }

    #[test]
    fn a_render_that_costs_more_than_the_fixed_lead_halves_the_frame_rate_and_the_estimate_keeps_it() {
        // 2.4 ms at 240 Hz (a 4K output's element list, damage, callbacks and commit).
        let cost = Duration::from_micros(2400);
        let fixed = frames_per_second(F240, cost, false);
        let adaptive = frames_per_second(F240, cost, true);
        assert!(fixed < 130.0, "the fixed 0.6 shows {fixed} frames a second");
        assert!(adaptive > 230.0, "the estimate shows {adaptive} frames a second");
        // A cheap render is shown every vblank either way.
        assert!(frames_per_second(F240, Duration::from_micros(500), false) > 230.0);
        assert!(frames_per_second(F240, Duration::from_micros(500), true) > 230.0);
        // And the estimate never costs a 60 Hz output its rate.
        assert!(frames_per_second(F60, Duration::from_millis(3), true) > 58.0);
    }

    fn check() -> CursorCheck {
        CursorCheck {
            planes_allowed: true,
            named: true,
            converted: false,
            exact_size: true,
            size: (36, 36),
            plane_max: Some((64, 64)),
            rect: (100, 100, 36, 36),
            output: (3840, 2160),
        }
    }

    #[test]
    fn a_fullscreen_window_that_is_not_scanned_out_says_why() {
        let check = ScanoutCheck {
            planes_allowed: true,
            above: 0,
            passthrough: true,
            corner: false,
            alpha: 1.0,
            verdict: PlaneVerdict::Unknown,
        };
        assert_eq!(scanout_refusal(&check), ScanoutRefusal::PlaneRefused);
        // What the DRM compositor said tells the two apart: no test was made, or the test failed.
        assert_eq!(
            scanout_refusal(&ScanoutCheck { verdict: PlaneVerdict::Format, ..check }),
            ScanoutRefusal::FormatUnsupported
        );
        assert_eq!(
            scanout_refusal(&ScanoutCheck { verdict: PlaneVerdict::Test, ..check }),
            ScanoutRefusal::TestFailed
        );
        // But not before the reasons Skarn knows: a colour conversion is no plane's fault.
        assert_eq!(
            scanout_refusal(&ScanoutCheck { verdict: PlaneVerdict::Test, passthrough: false, ..check }),
            ScanoutRefusal::Colour
        );
        assert_eq!(scanout_refusal(&ScanoutCheck { above: 2, ..check }), ScanoutRefusal::Covered);
        assert_eq!(scanout_refusal(&ScanoutCheck { passthrough: false, ..check }), ScanoutRefusal::Colour);
        assert_eq!(scanout_refusal(&ScanoutCheck { corner: true, ..check }), ScanoutRefusal::CornerOrOpacity);
        assert_eq!(scanout_refusal(&ScanoutCheck { alpha: 0.9, ..check }), ScanoutRefusal::CornerOrOpacity);
        // Planes off wins over everything else.
        assert_eq!(
            scanout_refusal(&ScanoutCheck { planes_allowed: false, above: 1, passthrough: false, ..check }),
            ScanoutRefusal::PlanesOff
        );
    }

    #[test]
    fn the_refusal_names_the_first_reason() {
        assert_eq!(cursor_refusal(&check()), CursorRefusal::PlaneRefused);
        assert_eq!(
            cursor_refusal(&CursorCheck { planes_allowed: false, ..check() }),
            CursorRefusal::PlanesOff
        );
        assert_eq!(
            cursor_refusal(&CursorCheck { exact_size: false, ..check() }),
            CursorRefusal::SizeNotExact
        );
        assert_eq!(
            cursor_refusal(&CursorCheck { size: (96, 96), ..check() }),
            CursorRefusal::BiggerThanPlane
        );
        assert_eq!(
            cursor_refusal(&CursorCheck { named: false, converted: false, ..check() }),
            CursorRefusal::ClientSurface
        );
        assert_eq!(
            cursor_refusal(&CursorCheck { named: false, converted: true, ..check() }),
            CursorRefusal::PlaneRefused
        );
        for rect in [(-4, 100, 36, 36), (100, -1, 36, 36), (3820, 100, 36, 36), (100, 2150, 36, 36)] {
            assert_eq!(
                cursor_refusal(&CursorCheck { rect, ..check() }),
                CursorRefusal::PartlyOffOutput,
                "{rect:?}"
            );
        }
        // An unknown plane size never refuses by size.
        assert_eq!(
            cursor_refusal(&CursorCheck { plane_max: None, size: (512, 512), ..check() }),
            CursorRefusal::PlaneRefused
        );
    }

    fn rendered(cursor_plane: bool, primary: Primary) -> RenderNote {
        RenderNote {
            wake: Wake::AfterFlip,
            rendered: true,
            primary,
            cursor_plane,
            pointer: true,
            refusal: (!cursor_plane).then_some(CursorRefusal::SizeNotExact),
            scanout: None,
            cost: Duration::from_micros(1500),
            stages: Stages::default(),
        }
    }

    #[test]
    fn the_summary_says_where_a_render_spent_its_time() {
        let start = Instant::now();
        let mut rates = FrameRates::default();
        let stages = Stages {
            before: Duration::from_micros(100),
            elements: Duration::from_micros(300),
            compose: Duration::from_micros(7000),
            queue: Duration::from_micros(2000),
            renderer: RenderTimes {
                frames: 1,
                blocked: 1,
                submit: Duration::from_micros(40),
                slot_wait: Duration::from_micros(6000),
                frame: Duration::from_micros(6500),
                ..RenderTimes::default()
            },
            ..Stages::default()
        };
        let note = RenderNote { stages, ..rendered(true, Primary::Untouched) };
        rates.render(start, &note);
        rates.render(start + Duration::from_millis(10), &note);
        let line = rates
            .take_summary(start + Duration::from_secs(2), "DP-1", 240_016)
            .expect("a second passed");
        assert!(
            line.contains("stages avg ms: before 0.10 elements 0.30 blur 0.00 compose 7.00 (renderer 6.50:"),
            "{line}"
        );
        assert!(line.contains("slot-wait 6.00"), "{line}");
        assert!(line.contains("2 slot waits on a busy GPU) queue 2.00"), "{line}");
        assert!(line.contains("max ms: before 0.10 elements 0.30 compose 7.00 queue 2.00 submit 0.04"), "{line}");
    }

    #[test]
    fn the_summary_counts_a_second_of_frames() {
        let start = Instant::now();
        let mut rates = FrameRates::default();
        for n in 0..240u32 {
            let now = start + F240 * n;
            rates.flip(now, F240, false);
            rates.render(now, &rendered(true, Primary::Untouched));
        }
        rates.render(start + Duration::from_millis(500), &rendered(false, Primary::Painted));
        rates.render(start + Duration::from_millis(600), &RenderNote { rendered: false, ..rendered(true, Primary::Untouched) });
        assert!(rates.take_summary(start + Duration::from_millis(900), "DP-1", 240_016).is_none(), "not a second yet");
        let line = rates
            .take_summary(start + Duration::from_millis(1000), "DP-1", 240_016)
            .expect("a second passed");
        assert!(line.starts_with("DP-1: 240 flips/s of 240.0 Hz"), "{line}");
        assert!(line.contains("242 renders/s (1 empty, 242 after-flip, 0 deferred)"), "{line}");
        assert!(line.contains("240 cursor-plane frames/s (240 cursor-plane-only)"), "{line}");
        assert!(line.contains("flip interval avg 4.17 max 4.17 ms"), "{line}");
        assert!(line.contains("0 late"), "{line}");
        assert!(line.contains("render cost avg 1.50 max 1.50 ms"), "{line}");
        assert!(
            line.contains("pointer off the plane: size-not-exact=1, fullscreen window composited: none; stages avg ms:"),
            "{line}"
        );
        assert!(line.contains("longest wait for a repaint 0.00 ms, longest flight 0.00 ms"), "{line}");
        // The next window starts empty.
        assert!(rates.take_summary(start + Duration::from_secs(3), "DP-1", 240_016).is_none());
    }

    #[test]
    fn the_wait_for_a_repaint_and_the_flight_of_a_frame_are_the_longest_seen() {
        let start = Instant::now();
        let mut rates = FrameRates::default();
        // Asked for at 0, the render ended at 4 ms after 1.5 ms of work: a wait of 2.5 ms.
        rates.requested(start);
        rates.requested(start + Duration::from_millis(2));
        rates.render(start + Duration::from_millis(4), &rendered(true, Primary::Untouched));
        rates.queued(start + Duration::from_millis(4));
        rates.flip(start + Duration::from_millis(9), F240, false);
        let line = rates
            .take_summary(start + Duration::from_secs(2), "DP-1", 240_016)
            .expect("a second passed");
        assert!(line.contains("longest wait for a repaint 2.50 ms, longest flight 5.00 ms"), "{line}");
    }

    #[test]
    fn late_flips_and_throttled_vblanks_are_counted() {
        let start = Instant::now();
        let mut rates = FrameRates::default();
        rates.flip(start, F240, false);
        rates.flip(start + F240 * 2, F240, false);
        rates.flip(start + F240 * 2 + Duration::from_millis(1), F240, true);
        rates.deferred(start + F240 * 2);
        let line = rates
            .take_summary(start + Duration::from_secs(1), "DP-1", 240_016)
            .expect("a second passed");
        assert!(line.contains("1 late"), "{line}");
        assert!(line.contains("1 throttled vblanks"), "{line}");
        assert!(line.contains("1 deferred"), "{line}");
    }
}
