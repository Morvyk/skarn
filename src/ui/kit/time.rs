//! Time in the panel (02 §10, contract A13, A15): tweens and their easing, the per-widget
//! animation state, the open transitions of popups and toasts, progress that asks for a frame only
//! when a physical pixel changes, and the wall clock.
//!
//! # Animation
//!
//! Everything that animates is a pure function of the monotonic time a frame is laid out at
//! (`cx.now`, the `Duration` of Skarn's monotonic clock), so a layout is still a function of its
//! inputs and nothing animates on a timer of its own: a surface with a running [`Tween`] is laid
//! out again every frame, and a slowly moving value names the next instant its drawing changes
//! ([`Quantised::next_change`]) instead of asking for every refresh.
//!
//! # The wall clock
//!
//! [`WallClock`] wakes the compositor only when what the panel shows can change (A15): at the next
//! minute boundary, at the next second only while something visible shows seconds
//! ([`WallClock::set_resolution`]), and at any earlier instant a visible surface names
//! ([`WallClock::want_at`], an age label turning from `1m` to `2m`). An idle desktop therefore
//! has no wake-up between minutes.
//!
//! Without an override its timer is a `timerfd` on `CLOCK_REALTIME`, armed for an absolute wall
//! instant with `TFD_TIMER_CANCEL_ON_SET`: an instant that passed while the machine slept fires at
//! resume, and a clock step (an NTP step, `date -s`) makes the read fail with `ECANCELED`, which
//! ticks at once. Every tick reads the realtime clock again and re-arms from it, so neither drift
//! nor a step is ever carried over, and the lock screen shows the right time at wake. While a
//! `set-wall-clock` override is active the override's time runs on the monotonic clock, and so
//! does its timer (a calloop [`Timer`]).
//!
//! The local offset from UTC is not computed here: `chrono`'s `Local` stats `/etc/localtime`,
//! which is disk I/O the compositor's thread must not do (00 §1.1). The raster thread reads the
//! offsets of the current and the next minute ([`WallClock::sync_offsets`]); offsets change only
//! on minute boundaries in every time zone, so a cached minute is exact.

// The host (KIT.7) and the components (CMP.*) are the consumers.
#![allow(dead_code)]

use std::{cell::Cell, collections::BTreeMap, fmt, io, os::fd::OwnedFd, rc::Rc, time::Duration};

use chrono::{DateTime, NaiveDateTime};
use rustix::{
    io::Errno,
    time::{
        clock_gettime, timerfd_create, timerfd_settime, ClockId, Itimerspec, TimerfdClockId, TimerfdFlags,
        TimerfdTimerFlags, Timespec,
    },
};
use smithay::reexports::calloop::{
    generic::Generic,
    timer::{TimeoutAction, Timer},
    Interest, LoopHandle, Mode, PostAction, RegistrationToken,
};
use tracing::warn;

use super::WidgetId;
/// How often a clock has to change; its home is the panel's config, where `clock_format` says
/// which it needs (L1).
pub use crate::panel::config::Resolution;

/*
 * Easing and tweens
 */

/// How a tween's progress maps onto its value.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Ease {
    #[default]
    Linear,
    /// Fast, then settling: what moves in answer to the user.
    OutCubic,
    /// Slow at both ends.
    InOutCubic,
}

impl Ease {
    /// The eased fraction of linear progress `t` (clamped to `0..=1`; NaN is the start).
    pub fn apply(self, t: f32) -> f32 {
        let t = if t > 0.0 { t.min(1.0) } else { 0.0 };
        match self {
            Ease::Linear => t,
            Ease::OutCubic => 1.0 - (1.0 - t).powi(3),
            Ease::InOutCubic if t < 0.5 => 4.0 * t * t * t,
            Ease::InOutCubic => 1.0 - (2.0 - 2.0 * t).powi(3) / 2.0,
        }
    }
}

/// A value moving from `from` to `to` between `start` and `start + duration` (monotonic time).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Tween {
    pub from: f32,
    pub to: f32,
    pub start: Duration,
    pub duration: Duration,
    pub ease: Ease,
}

impl Tween {
    /// A tween that is already at `value` and stays there.
    pub fn settled(value: f32, now: Duration) -> Tween {
        Tween {
            from: value,
            to: value,
            start: now,
            duration: Duration::ZERO,
            ease: Ease::Linear,
        }
    }

    /// When it arrives.
    pub fn end(&self) -> Duration {
        self.start.saturating_add(self.duration)
    }

    /// The linear progress at `now`, `0..=1` (1 for a tween of no duration).
    pub fn progress(&self, now: Duration) -> f32 {
        if now >= self.end() {
            return 1.0;
        }
        let elapsed = now.saturating_sub(self.start);
        (elapsed.as_secs_f64() / self.duration.as_secs_f64()) as f32
    }

    /// The value at `now`: `from` before the start, `to` from the end on.
    pub fn value(&self, now: Duration) -> f32 {
        if self.done(now) {
            return self.to;
        }
        self.from + (self.to - self.from) * self.ease.apply(self.progress(now))
    }

    /// Whether it arrived by `now`.
    pub fn done(&self, now: Duration) -> bool {
        now >= self.end()
    }

    /// Heads for `to` from the value at `now`, over the tween's duration, so what is drawn never
    /// jumps. The same target again changes nothing (the tween is not restarted).
    pub fn retarget(&mut self, to: f32, now: Duration) {
        if to == self.to {
            return;
        }
        self.from = self.value(now);
        self.to = to;
        self.start = now;
    }

    /// The first instant after `now` at which the value drawn at `px_per_unit` physical pixels
    /// per unit is a different pixel, `None` when it no longer changes (02 §10.3).
    pub fn next_change(&self, px_per_unit: f32, now: Duration) -> Option<Duration> {
        Quantised { px_per_unit }.next_change(|t| self.value(t), now, self.end())
    }
}

/// How long a widget's tween takes and how it eases (02 §10.1).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Motion {
    pub duration: Duration,
    pub ease: Ease,
}

impl Motion {
    /// A button's colour.
    pub const BUTTON: Motion = Motion::ms(120, Ease::OutCubic);
    /// A task indicator's width.
    pub const INDICATOR: Motion = Motion::ms(150, Ease::OutCubic);
    /// A slider's knob.
    pub const KNOB: Motion = Motion::ms(100, Ease::OutCubic);
    /// A dial's value.
    pub const DIAL: Motion = Motion::ms(300, Ease::OutCubic);

    pub const fn ms(ms: u64, ease: Ease) -> Motion {
        Motion {
            duration: Duration::from_millis(ms),
            ease,
        }
    }
}

/// Which tween of a widget: the widget and its part (like a [`super::PrimKey`]).
pub type AnimKey = (WidgetId, u8);

/// The tweens of a surface's widgets, by widget and part (02 §10.1). A layout reads each animated
/// value through [`AnimState::value`], which starts or retargets the tween when the target
/// changes; it compares by value, so a state whose tweens moved is a different state.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct AnimState {
    tweens: BTreeMap<AnimKey, Tween>,
}

impl AnimState {
    /// The value of `key`'s tween at `now`, heading for `target` with `motion`. A key seen for the
    /// first time starts at its target (a widget appearing does not animate); a new target is
    /// approached from the value drawn now.
    pub fn value(&mut self, key: AnimKey, target: f32, motion: Motion, now: Duration) -> f32 {
        let tween = self.tweens.entry(key).or_insert_with(|| Tween::settled(target, now));
        if tween.to != target {
            tween.duration = motion.duration;
            tween.ease = motion.ease;
            tween.retarget(target, now);
        }
        tween.value(now)
    }

    /// Whether a tween still runs at `now`: the surface is laid out again next frame.
    pub fn running(&self, now: Duration) -> bool {
        self.tweens.values().any(|tween| !tween.done(now))
    }

    /// Forgets the tweens of widgets `keep` refuses (those no longer laid out).
    pub fn retain(&mut self, mut keep: impl FnMut(AnimKey) -> bool) {
        self.tweens.retain(|&key, _| keep(key));
    }

    /// The tween of `key`, if it has one.
    pub fn get(&self, key: AnimKey) -> Option<&Tween> {
        self.tweens.get(&key)
    }
}

/// How a surface opens (02 §10.1): it fades in over `fade_ms` while moving from `slide` (logical
/// pixels) to where it belongs. Closing is immediate. The host applies it as the paint's opacity
/// and offset, so it needs no layout.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Transition {
    pub fade_ms: u16,
    pub slide: (i32, i32),
    pub ease: Ease,
}

/// A [`Transition`] at one instant.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TransitionStep {
    pub opacity: f32,
    /// Logical pixels; the host rounds it to whole physical pixels (L7).
    pub offset: (f32, f32),
}

impl Transition {
    /// How far a popup slides as it opens, logical pixels.
    pub const POPUP_SLIDE: i32 = 6;

    /// A popup fades in over 110 ms and rises 6 px (one above its button; the panel turns the
    /// slide for a bar along another edge).
    pub const POPUP: Transition = Transition {
        fade_ms: 110,
        slide: (0, Transition::POPUP_SLIDE),
        ease: Ease::OutCubic,
    };

    /// A toast slides in from the right by `from_right` logical pixels (negative: from the left)
    /// and fades in over 150 ms.
    pub const fn toast(from_right: i32) -> Transition {
        Transition {
            fade_ms: 150,
            slide: (from_right, 0),
            ease: Ease::OutCubic,
        }
    }

    pub fn duration(&self) -> Duration {
        Duration::from_millis(u64::from(self.fade_ms))
    }

    /// Where the transition is `since` the surface opened.
    pub fn at(&self, since: Duration) -> TransitionStep {
        let tween = Tween {
            from: 0.0,
            to: 1.0,
            start: Duration::ZERO,
            duration: self.duration(),
            ease: self.ease,
        };
        let shown = tween.value(since);
        let left = 1.0 - shown;
        TransitionStep {
            opacity: shown,
            offset: (self.slide.0 as f32 * left, self.slide.1 as f32 * left),
        }
    }

    /// Whether it finished `since` the surface opened.
    pub fn done(&self, since: Duration) -> bool {
        since >= self.duration()
    }
}

/*
 * Quantised progress
 */

/// A value drawn at `px_per_unit` physical pixels per unit, which needs a frame only when the
/// pixel it covers changes (02 §10.3): a toast's 2 px line over 570 px for 4 s asks for 570
/// frames, not 240 a second.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Quantised {
    pub px_per_unit: f32,
}

impl Quantised {
    /// The pixel `value` ends on (whole pixels drawn).
    pub fn pixel(&self, value: f32) -> i64 {
        (f64::from(value) * f64::from(self.px_per_unit)).floor() as i64
    }

    /// The first instant after `now`, up to `until`, at which `value` covers a different pixel
    /// than at `now`, to the nanosecond; `None` when it covers the same one at `until`. `value`
    /// must be monotonic over the interval (a tween, a linear progress).
    pub fn next_change(&self, value: impl Fn(Duration) -> f32, now: Duration, until: Duration) -> Option<Duration> {
        if until <= now {
            return None;
        }
        let pixel = self.pixel(value(now));
        if self.pixel(value(until)) == pixel {
            return None;
        }
        // `lo` covers the pixel of `now`, `hi` another one.
        let (mut lo, mut hi) = (now.as_nanos(), until.as_nanos());
        while hi - lo > 1 {
            let mid = lo + (hi - lo) / 2;
            if self.pixel(value(nanos(mid))) == pixel {
                lo = mid;
            } else {
                hi = mid;
            }
        }
        Some(nanos(hi))
    }
}

fn nanos(ns: u128) -> Duration {
    Duration::new((ns / 1_000_000_000) as u64, (ns % 1_000_000_000) as u32)
}

/*
 * The wall clock
 */

/// The wall time at a monotonic instant.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WallTime {
    /// The monotonic time it was read for.
    pub mono: Duration,
    pub unix_ms: i64,
    /// The local offset from UTC at `unix_ms`, seconds east.
    pub utc_offset_s: i32,
    /// No local offset is known yet (the first few milliseconds after start): `utc_offset_s` is
    /// UTC's, and a clock shows nothing rather than a wrong time (02 §10.4).
    pub provisional: bool,
}

impl WallTime {
    /// Whole Unix seconds (rounded down, also before 1970).
    pub fn unix_s(&self) -> i64 {
        self.unix_ms.div_euclid(1000)
    }

    /// The local date and time (the Unix epoch for a time `chrono` cannot hold, which the test
    /// verb's bounds keep out).
    pub fn local(&self) -> NaiveDateTime {
        let local_ms = self.unix_ms.saturating_add(i64::from(self.utc_offset_s) * 1000);
        DateTime::from_timestamp_millis(local_ms)
            .unwrap_or(DateTime::UNIX_EPOCH)
            .naive_utc()
    }
}

/// A `set-wall-clock` override (A13, A15): the wall clock runs from `base` on the monotonic
/// clock (or stands still when `frozen`) in a fixed zone `utc_offset_s` east of UTC.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WallClockOverride {
    pub base: OverrideBase,
    pub utc_offset_s: i32,
    pub frozen: bool,
}

/// Where an override's time starts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OverrideBase {
    /// At this Unix time.
    Absolute { unix_ms: i64 },
    /// At the system's time plus `ms`.
    Offset { ms: i64 },
}

/// The largest Unix time (and offset) an override takes, milliseconds: 9999-12-31T23:59:59.999Z,
/// far inside what `chrono` holds, so no arithmetic on it overflows.
pub const MAX_OVERRIDE_MS: i64 = 253_402_300_799_999;

/// The largest UTC offset an override takes, seconds (under a day, as `chrono` requires).
pub const MAX_UTC_OFFSET_S: i32 = 86_399;

impl WallClockOverride {
    /// Checks the bounds of the verb's fields.
    pub fn check(&self) -> Result<(), String> {
        let (name, ms) = match self.base {
            OverrideBase::Absolute { unix_ms } => ("unix_ms", unix_ms),
            OverrideBase::Offset { ms } => ("offset_ms", ms),
        };
        if !(-MAX_OVERRIDE_MS..=MAX_OVERRIDE_MS).contains(&ms) {
            return Err(format!("{name} {ms} is out of range (±{MAX_OVERRIDE_MS})"));
        }
        if !(-MAX_UTC_OFFSET_S..=MAX_UTC_OFFSET_S).contains(&self.utc_offset_s) {
            return Err(format!(
                "utc_offset_s {} is out of range (±{MAX_UTC_OFFSET_S})",
                self.utc_offset_s
            ));
        }
        Ok(())
    }
}

/// When the wall clock's timer fires next.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Deadline {
    /// At a wall instant: the `timerfd` on `CLOCK_REALTIME`.
    Realtime { unix_ms: i64 },
    /// At a monotonic instant: under an override.
    Monotonic { mono: Duration },
}

/// Why the timer fired.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fired {
    /// Its instant came (or passed while the machine slept).
    Due,
    /// The realtime clock was set (`ECANCELED`): whatever shows the time is stale.
    Stepped,
}

/// A tick of the wall clock, for the host (`Skarn::panel_wall_tick`, KIT.7).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Tick {
    pub now: WallTime,
    /// The realtime clock was set since the last tick: everything showing the time is redrawn.
    pub stepped: bool,
}

/// The two clocks the wall clock reads: the system's, or a test's.
pub trait Clocks {
    /// `CLOCK_REALTIME`, milliseconds since the Unix epoch.
    fn realtime_ms(&self) -> i64;
    /// `CLOCK_MONOTONIC`, the clock of Skarn's `clock` and of calloop's timers.
    fn monotonic(&self) -> Duration;
}

/// The system's clocks.
#[derive(Clone, Copy, Debug, Default)]
pub struct SystemClocks;

impl Clocks for SystemClocks {
    fn realtime_ms(&self) -> i64 {
        let now = clock_gettime(ClockId::Realtime);
        now.tv_sec.saturating_mul(1000).saturating_add(now.tv_nsec / 1_000_000)
    }

    fn monotonic(&self) -> Duration {
        let now = clock_gettime(ClockId::Monotonic);
        Duration::new(now.tv_sec.max(0) as u64, now.tv_nsec as u32)
    }
}

/// What arms the wall clock's timer: the event loop's ([`WallClock::attach`]), or a test's.
pub trait WallTimer {
    /// Arms the timer for `deadline` (replacing what was armed), or disarms it.
    fn arm(&mut self, deadline: Option<Deadline>);
}

/// Where the local offsets come from: the raster thread, through `Decorations` (02 §10.4).
pub trait LocalOffsets {
    /// Asks for the offsets at these Unix seconds; the answer may come later (a request while one
    /// is in flight is dropped, L9: ask again once it answered).
    fn request(&mut self, at: &[i64]);
    /// The offset during the minute of `unix_s`, if it was read.
    fn offset(&self, unix_s: i64) -> Option<i32>;
}

impl LocalOffsets for crate::decor::Decorations {
    fn request(&mut self, at: &[i64]) {
        self.request_local_offsets(at);
    }

    fn offset(&self, unix_s: i64) -> Option<i32> {
        self.local_offset(unix_s)
    }
}

/// The minutes of local offsets the wall clock keeps.
const OFFSETS_KEPT: usize = 4;

/// An override as it was set.
#[derive(Clone, Copy, Debug)]
struct Active {
    set: WallClockOverride,
    /// The override's Unix time at `mono_at_set`.
    unix_at_set: i64,
    mono_at_set: Duration,
}

/// The panel's wall clock (A15): what time it is, and a timer that fires when what the panel
/// shows can change. See the module's documentation.
///
/// It arms nothing until it is attached to the event loop ([`WallClock::attach`], when the panel
/// starts) and disarms when detached, so with the panel off no timer exists.
pub struct WallClock {
    clocks: Box<dyn Clocks>,
    timer: Option<Box<dyn WallTimer>>,
    resolution: Resolution,
    want_at: Option<i64>,
    active: Option<Active>,
    /// Local offsets from UTC by the minute they hold for (its first Unix second).
    offsets: BTreeMap<i64, i32>,
    /// What the timer is armed for (`None` also while detached).
    armed: Option<Deadline>,
}

impl fmt::Debug for WallClock {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WallClock")
            .field("attached", &self.timer.is_some())
            .field("resolution", &self.resolution)
            .field("want_at", &self.want_at)
            .field("override", &self.active.map(|active| active.set))
            .field("armed", &self.armed)
            .finish_non_exhaustive()
    }
}

impl Default for WallClock {
    fn default() -> WallClock {
        WallClock::with_clocks(Box::new(SystemClocks))
    }
}

impl WallClock {
    /// A detached clock on the system's clocks.
    pub fn new() -> WallClock {
        WallClock::default()
    }

    /// A detached clock reading `clocks`.
    pub fn with_clocks(clocks: Box<dyn Clocks>) -> WallClock {
        WallClock {
            clocks,
            timer: None,
            resolution: Resolution::Minute,
            want_at: None,
            active: None,
            offsets: BTreeMap::new(),
            armed: None,
        }
    }

    /// The wall time at monotonic `mono` (normally now: without an override the realtime clock
    /// is read as it is).
    pub fn now(&self, mono: Duration) -> WallTime {
        if let Some(active) = self.active {
            let unix_ms = if active.set.frozen {
                active.unix_at_set
            } else {
                active.unix_at_set.saturating_add(signed_ms(mono, active.mono_at_set))
            };
            return WallTime {
                mono,
                unix_ms,
                utc_offset_s: active.set.utc_offset_s,
                provisional: false,
            };
        }
        let unix_ms = self.clocks.realtime_ms();
        let (utc_offset_s, provisional) = match self.offset_at(unix_ms.div_euclid(1000)) {
            Some(offset) => (offset, false),
            None => (0, true),
        };
        WallTime {
            mono,
            unix_ms,
            utc_offset_s,
            provisional,
        }
    }

    /// The finest thing a visible surface shows (the host's, after each paint): the timer fires
    /// every second with [`Resolution::Second`], every minute with [`Resolution::Minute`].
    /// Re-arms when it changes.
    pub fn set_resolution(&mut self, resolution: Resolution) {
        if resolution != self.resolution {
            self.resolution = resolution;
            self.rearm(false);
        }
    }

    /// One more instant (Unix ms) a visible surface changes at, earlier than the resolution's
    /// next boundary (the host's, after each paint: the earliest over the visible surfaces).
    /// One already reached fires at once. It is forgotten once reached. Re-arms when it changes.
    pub fn want_at(&mut self, unix_ms: Option<i64>) {
        if unix_ms != self.want_at {
            self.want_at = unix_ms;
            self.rearm(false);
        }
    }

    /// Runs the clock from an override from `mono` on, or on the system's clock again (`None`),
    /// and re-arms at once. Monotonic timers elsewhere are untouched.
    pub fn set_override(&mut self, set: Option<WallClockOverride>, mono: Duration) {
        self.active = set.map(|set| Active {
            set,
            unix_at_set: match set.base {
                OverrideBase::Absolute { unix_ms } => unix_ms,
                OverrideBase::Offset { ms } => self.clocks.realtime_ms().saturating_add(ms),
            },
            mono_at_set: mono,
        });
        self.rearm(true);
    }

    /// The override in force.
    pub fn override_set(&self) -> Option<WallClockOverride> {
        self.active.map(|active| active.set)
    }

    /// The resolution last set.
    pub fn resolution(&self) -> Resolution {
        self.resolution
    }

    /// What the timer is armed for (`None` while detached, or frozen).
    pub fn armed(&self) -> Option<Deadline> {
        self.armed
    }

    /// Whether the clock has a timer.
    pub fn is_attached(&self) -> bool {
        self.timer.is_some()
    }

    /// The timer fired: reads the time again, forgets a `want_at` instant it reached, and
    /// re-arms (also for the same deadline: after `ECANCELED` the `timerfd` must be set again).
    pub fn tick(&mut self, fired: Fired) -> Tick {
        let now = self.now(self.clocks.monotonic());
        if self.want_at.is_some_and(|at| at <= now.unix_ms) {
            self.want_at = None;
        }
        self.rearm(true);
        Tick {
            now,
            stepped: fired == Fired::Stepped,
        }
    }

    /// Gives the clock `timer` and arms it.
    pub fn attach_timer(&mut self, timer: Box<dyn WallTimer>) {
        self.timer = Some(timer);
        self.armed = None;
        self.rearm(true);
    }

    /// Arms a timer on `handle`'s event loop: each tick runs [`WallClock::tick`] on the clock
    /// `reach` finds in the loop's data, then `on_tick` (`Skarn::panel_wall_tick`).
    pub fn attach<D: 'static>(
        &mut self,
        handle: &LoopHandle<'static, D>,
        reach: fn(&mut D) -> &mut WallClock,
        on_tick: fn(&mut D, Tick),
    ) -> io::Result<()> {
        let timer = LoopTimer::new(handle, reach, on_tick)?;
        self.attach_timer(Box::new(timer));
        Ok(())
    }

    /// Drops the timer (the panel was turned off).
    pub fn detach(&mut self) {
        self.timer = None;
        self.armed = None;
    }

    /// Copies the local offsets of the current and the next minute from `source`, asking it for
    /// those it does not have yet. The host calls it after each tick and each answer of the
    /// raster thread; with the next minute read ahead, a minute's offset is known when it starts.
    /// Returns whether an offset the clock uses changed (whatever shows the time is redrawn).
    pub fn sync_offsets(&mut self, source: &mut dyn LocalOffsets) -> bool {
        if self.active.is_some() {
            return false;
        }
        let now_s = self.clocks.realtime_ms().div_euclid(1000);
        let minute = now_s - now_s.rem_euclid(60);
        let before = self.offset_at(now_s);
        let mut missing = Vec::new();
        for at in [minute, minute + 60] {
            match source.offset(at) {
                Some(offset) => {
                    self.offsets.insert(at, offset);
                }
                None => missing.push(at),
            }
        }
        if !missing.is_empty() {
            source.request(&missing);
            // Without the raster thread the answer is there at once.
            for at in missing {
                if let Some(offset) = source.offset(at) {
                    self.offsets.insert(at, offset);
                }
            }
        }
        while self.offsets.len() > OFFSETS_KEPT {
            self.offsets.pop_first();
        }
        self.offset_at(now_s) != before
    }

    /// The offset of the minute of `unix_s`: the one read for it, else the nearest one read (a
    /// zone change the raster thread has not answered yet is right a few milliseconds later),
    /// `None` before the first answer.
    fn offset_at(&self, unix_s: i64) -> Option<i32> {
        let minute = unix_s - unix_s.rem_euclid(60);
        self.offsets
            .range(..=minute)
            .next_back()
            .or_else(|| self.offsets.range(minute..).next())
            .map(|(_, &offset)| offset)
    }

    /// When the timer fires next: the resolution's next boundary, or the wanted instant when that
    /// is earlier; never while an override stands still.
    fn next_deadline(&self) -> Option<Deadline> {
        let mono = self.clocks.monotonic();
        let now = self.now(mono).unix_ms;
        if self.active.is_some_and(|active| active.set.frozen) {
            return None;
        }
        let step = match self.resolution {
            Resolution::Minute => 60_000,
            Resolution::Second => 1_000,
        };
        let boundary = now.div_euclid(step).saturating_add(1).saturating_mul(step);
        let at = match self.want_at {
            Some(want) if want < boundary => want.max(now),
            _ => boundary,
        };
        Some(match self.active {
            None => Deadline::Realtime { unix_ms: at },
            // From the instant the override was set, not from `now` (whole milliseconds), so the
            // deadline is exact to the nanosecond.
            Some(active) => Deadline::Monotonic {
                mono: match u64::try_from(at - active.unix_at_set) {
                    Ok(ms) => active.mono_at_set.saturating_add(Duration::from_millis(ms)),
                    Err(_) => mono,
                },
            },
        })
    }

    /// Arms the timer for the next deadline, if it has one and the deadline moved (or `force`).
    fn rearm(&mut self, force: bool) {
        if self.timer.is_none() {
            return;
        }
        let deadline = self.next_deadline();
        if force || deadline != self.armed {
            self.armed = deadline;
            if let Some(timer) = self.timer.as_mut() {
                timer.arm(deadline);
            }
        }
    }
}

/// `a − b` in whole milliseconds (rounded down), negative when `a` is earlier.
fn signed_ms(a: Duration, b: Duration) -> i64 {
    let ns = a.as_nanos() as i128 - b.as_nanos() as i128;
    ns.div_euclid(1_000_000) as i64
}

/// What a read of the `timerfd` means: a tick, or nothing (a spurious wake-up).
pub fn fired(read: rustix::io::Result<usize>) -> Option<Fired> {
    match read {
        Ok(_) => Some(Fired::Due),
        Err(Errno::CANCELED) => Some(Fired::Stepped),
        Err(Errno::AGAIN | Errno::INTR) => None,
        Err(err) => {
            // Ticking re-arms the timer, which clears whatever state made the read fail.
            warn!("reading the wall clock's timer failed ({err}); ticking");
            Some(Fired::Due)
        }
    }
}

/// The wall clock's timer on an event loop: a `CLOCK_REALTIME` `timerfd` for wall instants and a
/// calloop [`Timer`] for monotonic ones.
struct LoopTimer<D: 'static> {
    handle: LoopHandle<'static, D>,
    fd: Rc<OwnedFd>,
    fd_token: RegistrationToken,
    /// The monotonic timer's source while one is armed (its callback clears it: it drops itself).
    mono_token: Rc<Cell<Option<RegistrationToken>>>,
    reach: fn(&mut D) -> &mut WallClock,
    on_tick: fn(&mut D, Tick),
}

impl<D: 'static> LoopTimer<D> {
    fn new(
        handle: &LoopHandle<'static, D>,
        reach: fn(&mut D) -> &mut WallClock,
        on_tick: fn(&mut D, Tick),
    ) -> io::Result<LoopTimer<D>> {
        let fd = Rc::new(timerfd_create(
            TimerfdClockId::Realtime,
            TimerfdFlags::NONBLOCK | TimerfdFlags::CLOEXEC,
        )?);
        let reader = fd.clone();
        let fd_token = handle
            .insert_source(
                Generic::new(fd.clone(), Interest::READ, Mode::Level),
                move |_, _, data| {
                    let mut expirations = [0u8; 8];
                    if let Some(why) = fired(rustix::io::read(&*reader, &mut expirations)) {
                        let tick = reach(data).tick(why);
                        on_tick(data, tick);
                    }
                    Ok(PostAction::Continue)
                },
            )
            .map_err(|err| io::Error::other(err.to_string()))?;
        Ok(LoopTimer {
            handle: handle.clone(),
            fd,
            fd_token,
            mono_token: Rc::new(Cell::new(None)),
            reach,
            on_tick,
        })
    }

    fn set_fd(&self, unix_ms: Option<i64>) {
        let it_value = match unix_ms {
            // A zero `it_value` would disarm: the epoch's first millisecond is as good as passed.
            Some(ms) => Timespec {
                tv_sec: ms.div_euclid(1000).max(0),
                tv_nsec: if ms > 0 { ms.rem_euclid(1000) * 1_000_000 } else { 1 },
            },
            None => Timespec { tv_sec: 0, tv_nsec: 0 },
        };
        let spec = Itimerspec {
            it_interval: Timespec { tv_sec: 0, tv_nsec: 0 },
            it_value,
        };
        let flags = TimerfdTimerFlags::ABSTIME | TimerfdTimerFlags::CANCEL_ON_SET;
        if let Err(err) = timerfd_settime(&*self.fd, flags, &spec) {
            warn!("cannot arm the wall clock's timer: {err}");
        }
    }

    fn cancel_mono(&self) {
        if let Some(token) = self.mono_token.take() {
            self.handle.remove(token);
        }
    }
}

impl<D: 'static> WallTimer for LoopTimer<D> {
    fn arm(&mut self, deadline: Option<Deadline>) {
        self.cancel_mono();
        match deadline {
            Some(Deadline::Realtime { unix_ms }) => self.set_fd(Some(unix_ms)),
            Some(Deadline::Monotonic { mono }) => {
                self.set_fd(None);
                let delay = mono.saturating_sub(SystemClocks.monotonic());
                let (reach, on_tick, cell) = (self.reach, self.on_tick, self.mono_token.clone());
                let inserted = self
                    .handle
                    .insert_source(Timer::from_duration(delay), move |_, _, data| {
                        cell.set(None);
                        let tick = reach(data).tick(Fired::Due);
                        on_tick(data, tick);
                        TimeoutAction::Drop
                    });
                match inserted {
                    Ok(token) => self.mono_token.set(Some(token)),
                    Err(err) => warn!("cannot arm the wall clock's timer: {err}"),
                }
            }
            None => self.set_fd(None),
        }
    }
}

impl<D: 'static> Drop for LoopTimer<D> {
    fn drop(&mut self) {
        self.cancel_mono();
        self.handle.remove(self.fd_token);
    }
}

/// Fake clocks, timers and offsets, for the tests of the clock and of its host.
#[cfg(test)]
pub(crate) mod fake {
    use std::{cell::RefCell, collections::HashMap};

    use super::*;

    /// Clocks a test sets.
    #[derive(Clone, Default)]
    pub struct FakeClocks {
        pub realtime_ms: Rc<Cell<i64>>,
        pub monotonic: Rc<Cell<Duration>>,
    }

    impl FakeClocks {
        pub fn at(realtime_ms: i64, monotonic: Duration) -> FakeClocks {
            let clocks = FakeClocks::default();
            clocks.realtime_ms.set(realtime_ms);
            clocks.monotonic.set(monotonic);
            clocks
        }

        /// Both clocks run on by `by`.
        pub fn advance(&self, by: Duration) {
            self.realtime_ms.set(self.realtime_ms.get() + by.as_millis() as i64);
            self.monotonic.set(self.monotonic.get() + by);
        }
    }

    impl Clocks for FakeClocks {
        fn realtime_ms(&self) -> i64 {
            self.realtime_ms.get()
        }

        fn monotonic(&self) -> Duration {
            self.monotonic.get()
        }
    }

    /// A timer that records every arming.
    #[derive(Clone, Default)]
    pub struct FakeTimer {
        pub armed: Rc<RefCell<Vec<Option<Deadline>>>>,
    }

    impl WallTimer for FakeTimer {
        fn arm(&mut self, deadline: Option<Deadline>) {
            self.armed.borrow_mut().push(deadline);
        }
    }

    /// Offsets a test lists; `answer_later` holds requests until [`FakeOffsets::answer`], and a
    /// request while one is held is dropped, as the raster thread's are (L9).
    #[derive(Default)]
    pub struct FakeOffsets {
        /// The offset from each Unix second on.
        pub zone: Vec<(i64, i32)>,
        pub answer_later: bool,
        pub held: Option<Vec<i64>>,
        pub known: HashMap<i64, i32>,
        pub requests: Vec<Vec<i64>>,
    }

    impl FakeOffsets {
        fn zone_at(&self, unix_s: i64) -> i32 {
            self.zone
                .iter()
                .rev()
                .find(|&&(from, _)| from <= unix_s)
                .map_or(0, |&(_, offset)| offset)
        }

        /// The held request is answered.
        pub fn answer(&mut self) {
            for at in self.held.take().unwrap_or_default() {
                let offset = self.zone_at(at);
                self.known.insert(at - at.rem_euclid(60), offset);
            }
        }
    }

    impl LocalOffsets for FakeOffsets {
        fn request(&mut self, at: &[i64]) {
            self.requests.push(at.to_vec());
            if self.held.is_some() {
                return;
            }
            self.held = Some(at.to_vec());
            if !self.answer_later {
                self.answer();
            }
        }

        fn offset(&self, unix_s: i64) -> Option<i32> {
            self.known.get(&(unix_s - unix_s.rem_euclid(60))).copied()
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use chrono::{NaiveDate, Timelike};
    use smithay::reexports::calloop::EventLoop;

    use super::{
        fake::{FakeClocks, FakeOffsets, FakeTimer},
        *,
    };

    fn ms(ms: u64) -> Duration {
        Duration::from_millis(ms)
    }

    /// 2026-09-27T14:05:10.250Z.
    const AT: i64 = 1_790_517_910_250;

    fn utc(y: i32, mo: u32, d: u32, h: u32, mi: u32, s: u32) -> i64 {
        NaiveDate::from_ymd_opt(y, mo, d)
            .and_then(|date| date.and_hms_opt(h, mi, s))
            .expect("a valid date")
            .and_utc()
            .timestamp_millis()
    }

    /// A clock on fake clocks at `realtime_ms`, attached to a fake timer.
    fn clock_at(realtime_ms: i64) -> (WallClock, FakeClocks, FakeTimer) {
        let clocks = FakeClocks::at(realtime_ms, Duration::from_secs(1000));
        let timer = FakeTimer::default();
        let mut clock = WallClock::with_clocks(Box::new(clocks.clone()));
        clock.attach_timer(Box::new(timer.clone()));
        (clock, clocks, timer)
    }

    fn realtime(unix_ms: i64) -> Option<Deadline> {
        Some(Deadline::Realtime { unix_ms })
    }

    #[test]
    fn the_test_instant_is_what_it_says() {
        assert_eq!(utc(2026, 9, 27, 14, 5, 10) + 250, AT);
    }

    #[test]
    fn eases_run_from_zero_to_one() {
        for ease in [Ease::Linear, Ease::OutCubic, Ease::InOutCubic] {
            assert_eq!(ease.apply(0.0), 0.0, "{ease:?}");
            assert_eq!(ease.apply(1.0), 1.0, "{ease:?}");
            assert_eq!(ease.apply(-3.0), 0.0, "{ease:?} clamps");
            assert_eq!(ease.apply(7.0), 1.0, "{ease:?} clamps");
            assert_eq!(ease.apply(f32::NAN), 0.0, "{ease:?}: NaN is the start");
            let mut last = 0.0;
            for step in 1..=100 {
                let value = ease.apply(step as f32 / 100.0);
                assert!(value >= last, "{ease:?} is monotonic");
                last = value;
            }
        }
        assert_eq!(Ease::Linear.apply(0.25), 0.25);
        assert!((Ease::InOutCubic.apply(0.5) - 0.5).abs() < 1e-6);
        assert!((Ease::OutCubic.apply(0.5) - 0.875).abs() < 1e-6);
        assert!(Ease::OutCubic.apply(0.2) > 0.2, "out-cubic starts fast");
        assert!(Ease::InOutCubic.apply(0.2) < 0.2, "in-out-cubic starts slow");
    }

    #[test]
    fn a_tween_moves_between_its_ends() {
        let tween = Tween {
            from: 10.0,
            to: 20.0,
            start: ms(1000),
            duration: ms(200),
            ease: Ease::Linear,
        };
        assert_eq!(tween.value(ms(500)), 10.0, "before the start");
        assert_eq!(tween.value(ms(1000)), 10.0);
        assert!((tween.value(ms(1050)) - 12.5).abs() < 1e-4);
        assert!((tween.value(ms(1100)) - 15.0).abs() < 1e-4);
        assert!(!tween.done(ms(1199)));
        assert!(tween.done(ms(1200)));
        assert_eq!(tween.value(ms(1200)), 20.0);
        assert_eq!(tween.value(ms(9000)), 20.0);
        let still = Tween::settled(3.0, ms(5));
        assert!(still.done(ms(5)));
        assert_eq!(still.value(ms(0)), 3.0);
        assert_eq!(still.value(ms(5)), 3.0);
    }

    #[test]
    fn retargeting_starts_from_the_value_drawn() {
        let mut tween = Tween {
            from: 0.0,
            to: 100.0,
            start: ms(0),
            duration: ms(100),
            ease: Ease::OutCubic,
        };
        let drawn = tween.value(ms(40));
        tween.retarget(0.0, ms(40));
        assert_eq!(tween.value(ms(40)), drawn, "no jump");
        assert_eq!((tween.from, tween.to, tween.start), (drawn, 0.0, ms(40)));
        assert!(tween.value(ms(60)) < drawn, "heading back");
        assert_eq!(tween.value(ms(140)), 0.0);
        let before = tween;
        tween.retarget(0.0, ms(70));
        assert_eq!(tween, before, "the same target does not restart it");
    }

    #[test]
    fn widgets_animate_only_when_their_target_changes() {
        let mut anim = AnimState::default();
        let key = (7, 0);
        assert_eq!(
            anim.value(key, 1.0, Motion::BUTTON, ms(0)),
            1.0,
            "appearing does not animate"
        );
        assert!(!anim.running(ms(0)));
        assert_eq!(anim.value(key, 1.0, Motion::BUTTON, ms(50)), 1.0);
        let copy = anim.clone();
        assert_eq!(copy, anim, "compared by value");

        let halfway = anim.value(key, 0.0, Motion::BUTTON, ms(100));
        assert_eq!(halfway, 1.0, "the new target is approached from the value drawn");
        assert!(anim.running(ms(100)));
        assert_ne!(copy, anim);
        let moving = anim.value(key, 0.0, Motion::BUTTON, ms(160));
        assert!(moving > 0.0 && moving < 1.0, "{moving}");
        assert!(anim.running(ms(219)));
        assert!(!anim.running(ms(220)), "120 ms");
        assert_eq!(anim.value(key, 0.0, Motion::BUTTON, ms(220)), 0.0);

        anim.value((8, 1), 5.0, Motion::DIAL, ms(0));
        anim.retain(|(widget, _)| widget == 8);
        assert!(anim.get(key).is_none());
        assert!(anim.get((8, 1)).is_some());
    }

    #[test]
    fn a_popup_fades_in_and_rises() {
        let popup = Transition::POPUP;
        assert_eq!(popup.duration(), ms(110));
        assert_eq!(
            popup.at(ms(0)),
            TransitionStep {
                opacity: 0.0,
                offset: (0.0, 6.0)
            }
        );
        let middle = popup.at(ms(55));
        assert!(middle.opacity > 0.5 && middle.opacity < 1.0, "out-cubic: {middle:?}");
        assert!(middle.offset.1 > 0.0 && middle.offset.1 < 3.0);
        assert!(!popup.done(ms(109)));
        assert!(popup.done(ms(110)));
        assert_eq!(
            popup.at(ms(500)),
            TransitionStep {
                opacity: 1.0,
                offset: (0.0, 0.0)
            }
        );
        let toast = Transition::toast(400);
        assert_eq!(toast.duration(), ms(150));
        assert_eq!(toast.at(ms(0)).offset, (400.0, 0.0), "from the right");
    }

    /// 02 §17.1: a 570 px line over 4 s asks for 570 frames.
    #[test]
    fn a_570_px_line_over_4_s_changes_570_times() {
        let start = Duration::from_secs(10);
        let line = Tween {
            from: 1.0,
            to: 0.0,
            start,
            duration: Duration::from_secs(4),
            ease: Ease::Linear,
        };
        let px = Quantised { px_per_unit: 570.0 };
        let mut now = start;
        let mut changes = 0;
        let mut last = px.pixel(line.value(now));
        while let Some(next) = line.next_change(570.0, now) {
            assert!(next > now);
            let pixel = px.pixel(line.value(next));
            assert_eq!(pixel, last - 1, "one pixel at a time");
            assert_eq!(
                px.pixel(line.value(next - Duration::from_nanos(1))),
                last,
                "not a nanosecond early"
            );
            last = pixel;
            now = next;
            changes += 1;
        }
        assert_eq!(changes, 570);
        assert_eq!(last, 0);
        assert!(now <= start + Duration::from_secs(4));
        // The line starts on a pixel's edge, so it leaves it at once; then about 7 ms apart, not
        // every refresh.
        let first = line.next_change(570.0, start).unwrap();
        let gap = line.next_change(570.0, first).unwrap() - first;
        assert!(gap > ms(6) && gap < ms(8), "{gap:?}");
    }

    #[test]
    fn a_value_that_stays_on_its_pixel_asks_for_nothing() {
        let px = Quantised { px_per_unit: 100.0 };
        assert_eq!(px.next_change(|_| 0.5, ms(0), ms(1000)), None);
        assert_eq!(
            px.next_change(|t| t.as_secs_f32(), ms(10), ms(10)),
            None,
            "no time left"
        );
        let tiny = Tween {
            from: 0.500,
            to: 0.505,
            start: ms(0),
            duration: ms(1000),
            ease: Ease::Linear,
        };
        assert_eq!(tiny.next_change(100.0, ms(0)), None, "half a pixel");
        let rising = px.next_change(|t| t.as_secs_f32(), ms(0), ms(1000)).unwrap();
        // At 10 ms, give or take `f32`'s precision.
        assert!(
            rising > ms(9) && rising < ms(10) + Duration::from_micros(1),
            "{rising:?}"
        );
    }

    #[test]
    fn wall_times_read_as_local_dates() {
        let time = WallTime {
            mono: ms(0),
            unix_ms: AT,
            utc_offset_s: 2 * 3600,
            provisional: false,
        };
        let local = time.local();
        assert_eq!((local.hour(), local.minute(), local.second()), (16, 5, 10));
        assert_eq!(local.and_utc().timestamp_subsec_millis(), 250);
        assert_eq!(time.unix_s(), AT / 1000);
        let before_1970 = WallTime { unix_ms: -1, ..time };
        assert_eq!(before_1970.unix_s(), -1);
    }

    #[test]
    fn a_detached_clock_arms_nothing() {
        let clocks = FakeClocks::at(AT, ms(0));
        let mut clock = WallClock::with_clocks(Box::new(clocks));
        clock.set_resolution(Resolution::Second);
        clock.want_at(Some(AT + 5));
        assert!(!clock.is_attached());
        assert_eq!(clock.armed(), None);
        let timer = FakeTimer::default();
        clock.attach_timer(Box::new(timer.clone()));
        assert_eq!(*timer.armed.borrow(), vec![realtime(AT + 5)], "armed when attached");
        clock.detach();
        assert_eq!(clock.armed(), None);
    }

    /// A15: the next minute with nothing showing seconds, the next second with `Second`, and a
    /// `want_at` instant earlier than either.
    #[test]
    fn the_timer_fires_only_when_something_shown_changes() {
        let (mut clock, _clocks, timer) = clock_at(AT);
        let minute = utc(2026, 9, 27, 14, 6, 0);
        assert_eq!(clock.armed(), realtime(minute), "the next minute");

        clock.set_resolution(Resolution::Second);
        assert_eq!(clock.armed(), realtime(AT - 250 + 1000), "the next second");
        clock.set_resolution(Resolution::Minute);
        assert_eq!(clock.armed(), realtime(minute));

        clock.want_at(Some(AT + 20_000));
        assert_eq!(clock.armed(), realtime(AT + 20_000), "an instant before the minute");
        clock.set_resolution(Resolution::Second);
        assert_eq!(clock.armed(), realtime(AT + 750), "the second comes first");
        clock.set_resolution(Resolution::Minute);
        clock.want_at(Some(minute + 5_000));
        assert_eq!(clock.armed(), realtime(minute), "one after the minute waits");
        clock.want_at(Some(AT - 10));
        assert_eq!(clock.armed(), realtime(AT), "one already reached fires at once");
        clock.want_at(None);
        assert_eq!(clock.armed(), realtime(minute));

        let arms = timer.armed.borrow().len();
        clock.set_resolution(Resolution::Minute);
        clock.want_at(None);
        assert_eq!(timer.armed.borrow().len(), arms, "nothing changed, nothing re-armed");
    }

    /// 02 §17.1: each tick re-reads the clock, so a late wake-up does not shift the next one.
    #[test]
    fn ticks_stay_on_the_boundary_after_drift() {
        let (mut clock, clocks, _timer) = clock_at(utc(2026, 9, 27, 14, 5, 0));
        clock.set_resolution(Resolution::Second);
        clocks.realtime_ms.set(utc(2026, 9, 27, 14, 5, 1) + 13);
        let tick = clock.tick(Fired::Due);
        assert!(!tick.stepped);
        assert_eq!(tick.now.unix_ms, utc(2026, 9, 27, 14, 5, 1) + 13);
        assert_eq!(clock.armed(), realtime(utc(2026, 9, 27, 14, 5, 2)));
        clocks.realtime_ms.set(utc(2026, 9, 27, 14, 5, 2) + 999);
        clock.tick(Fired::Due);
        assert_eq!(clock.armed(), realtime(utc(2026, 9, 27, 14, 5, 3)));
        clock.set_resolution(Resolution::Minute);
        clocks.realtime_ms.set(utc(2026, 9, 27, 14, 6, 0) + 40);
        clock.tick(Fired::Due);
        assert_eq!(clock.armed(), realtime(utc(2026, 9, 27, 14, 7, 0)));
    }

    #[test]
    fn a_reached_instant_is_forgotten_at_the_tick() {
        let (mut clock, clocks, _timer) = clock_at(AT);
        clock.want_at(Some(AT + 3_000));
        clocks.advance(ms(3_001));
        clock.tick(Fired::Due);
        assert_eq!(clock.armed(), realtime(utc(2026, 9, 27, 14, 6, 0)));
        assert_eq!(clock.want_at, None);
        clock.want_at(Some(AT + 9_000));
        clocks.advance(ms(1_000));
        clock.tick(Fired::Due);
        assert_eq!(clock.armed(), realtime(AT + 9_000), "a later one is kept");
    }

    /// A15: a clock step (`ECANCELED`) ticks at once and re-arms from the new time.
    #[test]
    fn a_clock_step_ticks_at_once_and_rearms() {
        assert_eq!(fired(Ok(8)), Some(Fired::Due));
        assert_eq!(fired(Err(Errno::CANCELED)), Some(Fired::Stepped));
        assert_eq!(fired(Err(Errno::AGAIN)), None, "a spurious wake-up");
        assert_eq!(fired(Err(Errno::INTR)), None);
        assert_eq!(fired(Err(Errno::BADF)), Some(Fired::Due), "re-arming clears it");

        let (mut clock, clocks, timer) = clock_at(AT);
        let before = timer.armed.borrow().len();
        // `date -s` an hour back, between minutes.
        clocks.realtime_ms.set(AT - 3_600_000);
        let why = fired(Err(Errno::CANCELED)).unwrap();
        let tick = clock.tick(why);
        assert!(tick.stepped);
        assert_eq!(tick.now.unix_ms, AT - 3_600_000, "the time after the step");
        let armed = timer.armed.borrow();
        assert_eq!(armed.len(), before + 1, "re-armed");
        assert_eq!(armed.last(), Some(&realtime(utc(2026, 9, 27, 13, 6, 0))));
        drop(armed);

        // Stepped a little forward: armed again for the same deadline, since the timerfd must be
        // set again after `ECANCELED`.
        let (mut clock, clocks, timer) = clock_at(utc(2026, 9, 27, 14, 5, 59) + 500);
        clocks.realtime_ms.set(utc(2026, 9, 27, 14, 5, 59) + 600);
        let before = timer.armed.borrow().len();
        clock.tick(Fired::Stepped);
        assert_eq!(timer.armed.borrow().len(), before + 1);
        assert_eq!(clock.armed(), realtime(utc(2026, 9, 27, 14, 6, 0)));
    }

    /// A13, A15: an override runs on the monotonic clock and its timer is monotonic; `None`
    /// returns to the realtime timer.
    #[test]
    fn an_override_runs_on_the_monotonic_clock() {
        let (mut clock, clocks, _timer) = clock_at(AT);
        let mono = clocks.monotonic.get();
        let set = WallClockOverride {
            base: OverrideBase::Absolute {
                unix_ms: utc(2030, 1, 1, 8, 59, 30),
            },
            utc_offset_s: 3600,
            frozen: false,
        };
        clock.set_override(Some(set), mono);
        assert_eq!(clock.override_set(), Some(set));
        let now = clock.now(mono);
        assert_eq!(now.unix_ms, utc(2030, 1, 1, 8, 59, 30));
        assert_eq!((now.utc_offset_s, now.provisional), (3600, false));
        assert_eq!(now.local().hour(), 9);
        assert_eq!(
            clock.armed(),
            Some(Deadline::Monotonic {
                mono: mono + ms(30_000)
            }),
            "the next minute, on the monotonic clock"
        );

        // The realtime clock is not what it follows.
        clocks.realtime_ms.set(0);
        clocks.monotonic.set(mono + ms(1_500));
        assert_eq!(clock.now(mono + ms(1_500)).unix_ms, utc(2030, 1, 1, 8, 59, 31) + 500);
        clock.set_resolution(Resolution::Second);
        assert_eq!(clock.armed(), Some(Deadline::Monotonic { mono: mono + ms(2_000) }));
        assert_eq!(
            clock.now(mono - ms(250)).unix_ms,
            utc(2030, 1, 1, 8, 59, 29) + 750,
            "earlier"
        );

        clocks.realtime_ms.set(AT);
        clock.set_override(None, clocks.monotonic.get());
        assert_eq!(clock.override_set(), None);
        assert_eq!(clock.armed(), realtime(AT - 250 + 1000), "back on the timerfd");
    }

    #[test]
    fn an_offset_override_starts_from_the_system_time() {
        let (mut clock, clocks, _timer) = clock_at(AT);
        let mono = clocks.monotonic.get();
        let set = WallClockOverride {
            base: OverrideBase::Offset { ms: 65_000 },
            utc_offset_s: 0,
            frozen: false,
        };
        clock.set_override(Some(set), mono);
        assert_eq!(clock.now(mono).unix_ms, AT + 65_000);
        clocks.advance(ms(10_000));
        assert_eq!(clock.now(mono + ms(10_000)).unix_ms, AT + 75_000);
    }

    #[test]
    fn a_frozen_override_stands_still_and_arms_nothing() {
        let (mut clock, clocks, timer) = clock_at(AT);
        let mono = clocks.monotonic.get();
        let set = WallClockOverride {
            base: OverrideBase::Absolute { unix_ms: 1_000_000 },
            utc_offset_s: -5 * 3600,
            frozen: true,
        };
        clock.set_override(Some(set), mono);
        assert_eq!(clock.armed(), None);
        assert_eq!(timer.armed.borrow().last(), Some(&None), "disarmed");
        assert_eq!(clock.now(mono + Duration::from_secs(3600)).unix_ms, 1_000_000);
        clock.want_at(Some(1_000_500));
        assert_eq!(clock.armed(), None, "its time never comes");
    }

    #[test]
    fn overrides_are_bounded() {
        let set = |base, utc_offset_s| WallClockOverride {
            base,
            utc_offset_s,
            frozen: false,
        };
        assert!(set(OverrideBase::Absolute { unix_ms: AT }, 0).check().is_ok());
        assert!(set(
            OverrideBase::Absolute {
                unix_ms: -MAX_OVERRIDE_MS
            },
            0
        )
        .check()
        .is_ok());
        assert!(set(OverrideBase::Absolute { unix_ms: i64::MAX }, 0).check().is_err());
        assert!(set(
            OverrideBase::Offset {
                ms: MAX_OVERRIDE_MS + 1
            },
            0
        )
        .check()
        .is_err());
        assert!(set(OverrideBase::Offset { ms: 0 }, 86_400).check().is_err());
        assert!(set(OverrideBase::Offset { ms: 0 }, -86_399).check().is_ok());
        let far = WallTime {
            mono: ms(0),
            unix_ms: MAX_OVERRIDE_MS,
            utc_offset_s: MAX_UTC_OFFSET_S,
            provisional: false,
        };
        assert_eq!(far.local().date(), NaiveDate::from_ymd_opt(10_000, 1, 1).unwrap());
    }

    /// 02 §17.1: provisional (UTC) before the first offset; a DST change at 02:00 local is shown
    /// from its minute on, read a minute ahead.
    #[test]
    fn local_offsets_come_a_minute_ahead() {
        // Central Europe leaves summer time at 03:00 CEST = 01:00 UTC on 2026-10-25.
        let change = utc(2026, 10, 25, 1, 0, 0) / 1000;
        let mut zone = FakeOffsets {
            zone: vec![(0, 7200), (change, 3600)],
            answer_later: true,
            ..FakeOffsets::default()
        };
        let (mut clock, clocks, _timer) = clock_at(change * 1000 - 90_000);
        let now = clock.now(clocks.monotonic.get());
        assert!(now.provisional, "no offset yet");
        assert_eq!(now.utc_offset_s, 0, "UTC meanwhile");

        assert!(!clock.sync_offsets(&mut zone), "asked, not answered");
        assert_eq!(zone.requests, vec![vec![change - 120, change - 60]]);
        assert!(!clock.sync_offsets(&mut zone), "dropped while in flight");
        zone.answer();
        assert!(clock.sync_offsets(&mut zone), "the answer changes what is shown");
        let now = clock.now(clocks.monotonic.get());
        assert_eq!((now.utc_offset_s, now.provisional), (7200, false));
        assert_eq!(now.local().hour(), 2, "02:58:30 CEST");

        // The minute tick before the change reads the change's minute ahead.
        clocks.realtime_ms.set(change * 1000 - 60_000);
        clock.tick(Fired::Due);
        clock.sync_offsets(&mut zone);
        zone.answer();
        clock.sync_offsets(&mut zone);
        assert_eq!(clock.now(clocks.monotonic.get()).utc_offset_s, 7200);
        // At the change no answer is awaited: the offset is already there.
        clocks.realtime_ms.set(change * 1000);
        let now = clock.now(clocks.monotonic.get());
        assert_eq!(now.utc_offset_s, 3600, "02:00 CET, exact at the boundary");
        assert_eq!((now.local().hour(), now.local().minute()), (2, 0));
        clocks.realtime_ms.set(change * 1000 - 1);
        assert_eq!(
            clock.now(clocks.monotonic.get()).utc_offset_s,
            7200,
            "02:59:59.999 CEST"
        );
    }

    #[test]
    fn a_minute_not_read_uses_the_nearest_one_read() {
        let mut zone = FakeOffsets {
            zone: vec![(0, 19_800)],
            ..FakeOffsets::default()
        };
        let (mut clock, clocks, _timer) = clock_at(AT);
        assert!(clock.sync_offsets(&mut zone));
        assert!(!clock.sync_offsets(&mut zone), "nothing new");
        // Woken three hours later: shown with the last offset until the new minute is read.
        clocks.advance(Duration::from_secs(3 * 3600));
        let now = clock.now(clocks.monotonic.get());
        assert_eq!((now.utc_offset_s, now.provisional), (19_800, false));
        for _ in 0..10 {
            clocks.advance(ms(60_000));
            clock.sync_offsets(&mut zone);
        }
        assert!(clock.offsets.len() <= OFFSETS_KEPT, "a few minutes kept");
    }

    #[test]
    fn an_override_needs_no_offsets() {
        let mut zone = FakeOffsets::default();
        let (mut clock, clocks, _timer) = clock_at(AT);
        let set = WallClockOverride {
            base: OverrideBase::Offset { ms: 0 },
            utc_offset_s: 0,
            frozen: false,
        };
        clock.set_override(Some(set), clocks.monotonic.get());
        assert!(!clock.sync_offsets(&mut zone));
        assert!(zone.requests.is_empty());
        assert!(!clock.now(clocks.monotonic.get()).provisional);
    }

    #[test]
    fn the_system_clocks_are_the_kernels() {
        let system = SystemClocks;
        let std_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as i64;
        assert!((system.realtime_ms() - std_ms).abs() < 1000);
        let a = system.monotonic();
        let b = system.monotonic();
        assert!(b >= a);
    }

    struct Data {
        clock: WallClock,
        ticks: Vec<Tick>,
    }

    fn run_until_tick(event_loop: &mut EventLoop<'static, Data>, data: &mut Data, within: Duration) {
        let give_up = Instant::now() + within;
        while data.ticks.is_empty() && Instant::now() < give_up {
            event_loop.dispatch(Some(ms(50)), data).unwrap();
        }
    }

    /// Waits out the end of a minute of the real clock, when one is less than `margin` away:
    /// the clock ticks at every minute by itself, which a test of other ticks would count.
    fn clear_of_the_minute(margin: Duration) {
        let into = SystemClocks.realtime_ms().rem_euclid(60_000) as u64;
        let left = Duration::from_millis(60_000 - into);
        if left < margin {
            std::thread::sleep(left + ms(20));
        }
    }

    /// The real timers on a real event loop: the `timerfd` fires at its wall instant, a
    /// monotonic timer under an override, and `None` goes back to the `timerfd`.
    #[test]
    fn the_loop_timers_fire() {
        let mut event_loop: EventLoop<'static, Data> = EventLoop::try_new().unwrap();
        let mut data = Data {
            clock: WallClock::new(),
            ticks: Vec::new(),
        };
        data.clock
            .attach(
                &event_loop.handle(),
                |data| &mut data.clock,
                |data, tick| data.ticks.push(tick),
            )
            .unwrap();
        assert!(matches!(data.clock.armed(), Some(Deadline::Realtime { .. })));

        // Not across the end of a real minute, whose own tick would come first.
        clear_of_the_minute(Duration::from_secs(2));
        let want = SystemClocks.realtime_ms() + 30;
        data.clock.want_at(Some(want));
        run_until_tick(&mut event_loop, &mut data, Duration::from_secs(5));
        let tick = data.ticks.pop().expect("the timerfd fired");
        assert!(tick.now.unix_ms >= want, "not early");
        assert!(!tick.stepped);
        assert!(matches!(data.clock.armed(), Some(Deadline::Realtime { unix_ms }) if unix_ms % 60_000 == 0));

        // 40 ms before a minute, on the monotonic clock.
        let mono = SystemClocks.monotonic();
        let set = WallClockOverride {
            base: OverrideBase::Absolute {
                unix_ms: utc(2026, 9, 27, 14, 5, 59) + 960,
            },
            utc_offset_s: 0,
            frozen: false,
        };
        data.clock.set_override(Some(set), mono);
        assert_eq!(data.clock.armed(), Some(Deadline::Monotonic { mono: mono + ms(40) }));
        run_until_tick(&mut event_loop, &mut data, Duration::from_secs(5));
        let tick = data.ticks.pop().expect("the monotonic timer fired");
        assert!(tick.now.unix_ms >= utc(2026, 9, 27, 14, 6, 0), "{}", tick.now.unix_ms);
        assert!(
            matches!(data.clock.armed(), Some(Deadline::Monotonic { mono: next }) if next > mono + ms(59_000)),
            "re-armed for the next minute: {:?}",
            data.clock.armed()
        );

        clear_of_the_minute(Duration::from_secs(2));
        data.clock.set_override(None, SystemClocks.monotonic());
        assert!(matches!(data.clock.armed(), Some(Deadline::Realtime { .. })));
        data.clock.want_at(Some(SystemClocks.realtime_ms() + 20));
        run_until_tick(&mut event_loop, &mut data, Duration::from_secs(5));
        assert_eq!(
            data.ticks.len(),
            1,
            "the timerfd again, and the monotonic timer is gone"
        );
        event_loop.dispatch(Some(ms(80)), &mut data).unwrap();
        assert_eq!(data.ticks.len(), 1, "no stray tick");

        data.clock.detach();
        assert!(!data.clock.is_attached());
        event_loop.dispatch(Some(ms(10)), &mut data).unwrap();
    }
}
