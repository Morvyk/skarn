//! The animation engine: easing curves and retargetable tweens over a monotonic clock.
//!
//! Nothing here counts frames or assumes a frame rate. A [`Tween`] is a function of the time it
//! is asked about: the renderer samples it at the *target time of the frame* it is building
//! (the same clock the pacing uses), so an animation advances by the same amount whether frames
//! come every 4 ms (240 Hz), every 16.7 ms, or irregularly (VRR, a frame that took too long): a
//! late frame shows where the animation should be by then and never makes it run longer.

use std::time::Duration;

use serde::{Deserialize, Serialize};

/// How progress through an animation's time maps to progress through its values.
#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum Curve {
    /// Constant speed.
    Linear,
    /// Fast start, gentle stop (cubic): the usual default for things that appear or move into place.
    #[default]
    EaseOut,
    /// Slow start, fast end (cubic): for things that leave.
    EaseIn,
    /// Slow start and end (cubic).
    EaseInOut,
    /// A damped spring that overshoots slightly and settles.
    Spring,
}

impl Curve {
    /// The eased progress for linear progress `t`. `t` is clamped to 0 ..= 1; the result is 0 at 0
    /// and exactly 1 at 1 (a spring may go past 1 in between).
    pub fn apply(self, t: f64) -> f64 {
        if t.is_nan() || t <= 0.0 {
            return 0.0;
        }
        if t >= 1.0 {
            return 1.0;
        }
        match self {
            Curve::Linear => t,
            Curve::EaseOut => 1.0 - (1.0 - t).powi(3),
            Curve::EaseIn => t * t * t,
            Curve::EaseInOut => {
                if t < 0.5 {
                    4.0 * t * t * t
                } else {
                    1.0 - (-2.0 * t + 2.0).powi(3) / 2.0
                }
            }
            // Under-damped: e^(-7t) decays to 0.1 % over the animation, the cosine gives one
            // overshoot of a few percent.
            Curve::Spring => 1.0 - (-7.0 * t).exp() * (9.0 * t).cos(),
        }
    }
}

/// A value moving from one number to another between two instants of the monotonic clock.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Tween {
    from: f64,
    to: f64,
    start: Duration,
    duration: Duration,
    curve: Curve,
}

impl Tween {
    /// From `from` at `start` to `to` after `duration`.
    pub fn new(from: f64, to: f64, start: Duration, duration: Duration, curve: Curve) -> Tween {
        Tween {
            from,
            to,
            start,
            duration,
            curve,
        }
    }

    /// Linear progress at `now`: 0 before the start, 1 from the end on. A zero duration is over
    /// as soon as it starts.
    pub fn progress(&self, now: Duration) -> f64 {
        if self.duration.is_zero() {
            return if now >= self.start { 1.0 } else { 0.0 };
        }
        if now <= self.start {
            return 0.0;
        }
        let elapsed = now - self.start;
        (elapsed.as_secs_f64() / self.duration.as_secs_f64()).min(1.0)
    }

    /// The value at `now`.
    pub fn value(&self, now: Duration) -> f64 {
        self.from + (self.to - self.from) * self.curve.apply(self.progress(now))
    }

    /// Whether the value has reached its end by `now`.
    pub fn finished(&self, now: Duration) -> bool {
        now >= self.start + self.duration
    }

    /// When the tween ends.
    pub fn end(&self) -> Duration {
        self.start + self.duration
    }

    /// Where it is going.
    #[allow(dead_code)] // the engine's own API; the state machines reach for `retarget` in tests
    pub fn target(&self) -> f64 {
        self.to
    }

    /// Turns around, or goes somewhere else, from where the value is *now*: the new tween starts at
    /// the current value, so the value does not jump (an animation reversed halfway comes back
    /// from halfway). The time it takes is `duration` scaled by the part of the way left to
    /// cover (at least a fifth of it), so a reversal at 10 % is quick.
    #[allow(dead_code)] // FrameAnim turns around from its own frame; this is the general form
    pub fn retarget(&mut self, now: Duration, to: f64, duration: Duration, curve: Curve) {
        let current = self.value(now);
        let span = (self.to - self.from).abs();
        let duration = if span > 0.0 {
            let fraction = ((to - current).abs() / span).min(1.0);
            duration.mul_f64(fraction.max(0.2))
        } else {
            duration
        };
        *self = Tween::new(current, to, now, duration, curve);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    #[test]
    fn every_curve_starts_at_zero_and_ends_at_exactly_one() {
        for curve in [Curve::Linear, Curve::EaseOut, Curve::EaseIn, Curve::EaseInOut, Curve::Spring] {
            assert_eq!(curve.apply(0.0), 0.0, "{curve:?}");
            assert_eq!(curve.apply(1.0), 1.0, "{curve:?}");
            assert_eq!(curve.apply(-3.0), 0.0, "{curve:?}");
            assert_eq!(curve.apply(7.0), 1.0, "{curve:?}");
            assert_eq!(curve.apply(f64::NAN), 0.0, "{curve:?}");
        }
    }

    #[test]
    fn the_monotonic_curves_never_go_back_or_past_the_end() {
        for curve in [Curve::Linear, Curve::EaseOut, Curve::EaseIn, Curve::EaseInOut] {
            let mut last = 0.0;
            for step in 0..=1000 {
                let v = curve.apply(f64::from(step) / 1000.0);
                assert!(v >= last - 1e-12 && v <= 1.0 + 1e-12, "{curve:?} at {step}: {v}");
                last = v;
            }
        }
    }

    #[test]
    fn ease_out_is_ahead_of_linear_and_ease_in_behind() {
        assert!(Curve::EaseOut.apply(0.3) > 0.3);
        assert!(Curve::EaseIn.apply(0.3) < 0.3);
        assert!((Curve::EaseInOut.apply(0.5) - 0.5).abs() < 1e-12);
        assert!((Curve::EaseOut.apply(0.5) - 0.875).abs() < 1e-12);
    }

    #[test]
    fn the_spring_overshoots_a_little_and_settles() {
        let peak = (0..=1000)
            .map(|i| Curve::Spring.apply(f64::from(i) / 1000.0))
            .fold(0.0, f64::max);
        assert!(peak > 1.01 && peak < 1.15, "overshoot {peak}");
        assert!((Curve::Spring.apply(0.999) - 1.0).abs() < 0.01);
    }

    #[test]
    fn a_tween_is_a_function_of_time_not_of_frames() {
        let tween = Tween::new(0.0, 100.0, ms(1000), ms(200), Curve::Linear);
        assert_eq!(tween.value(ms(0)), 0.0);
        assert_eq!(tween.value(ms(1000)), 0.0);
        assert!((tween.value(ms(1050)) - 25.0).abs() < 1e-9);
        assert!((tween.value(ms(1100)) - 50.0).abs() < 1e-9);
        assert_eq!(tween.value(ms(1200)), 100.0);
        assert_eq!(tween.value(ms(60_000)), 100.0);
        assert!(!tween.finished(ms(1199)));
        assert!(tween.finished(ms(1200)));
        assert_eq!(tween.end(), ms(1200));
    }

    #[test]
    fn irregular_frame_times_sample_the_same_curve() {
        // Frames at 240 Hz, then a 60 ms stall, then 60 Hz: each sample is where the curve is at
        // that time, and the animation ends when it should.
        let tween = Tween::new(0.0, 1.0, ms(0), ms(200), Curve::EaseOut);
        let times = [0u64, 4, 8, 12, 16, 76, 93, 110, 127, 144, 161, 178, 195, 212];
        let mut last = -1.0;
        for t in times {
            let v = tween.value(ms(t));
            assert!(v >= last);
            assert!((v - Curve::EaseOut.apply(t as f64 / 200.0)).abs() < 1e-12);
            last = v;
        }
        assert_eq!(last, 1.0);
    }

    #[test]
    fn a_zero_duration_is_done_at_once() {
        let tween = Tween::new(3.0, 9.0, ms(10), Duration::ZERO, Curve::EaseOut);
        assert!(tween.finished(ms(10)));
        assert_eq!(tween.value(ms(10)), 9.0);
        assert_eq!(tween.value(ms(5)), 3.0);
    }

    #[test]
    fn retargeting_continues_from_the_current_value() {
        let mut tween = Tween::new(0.0, 1.0, ms(0), ms(200), Curve::Linear);
        let at = ms(100);
        let before = tween.value(at);
        tween.retarget(at, 0.0, ms(200), Curve::Linear);
        assert_eq!(tween.value(at), before, "no jump at the turn");
        assert!(tween.value(ms(150)) < before, "it goes back");
        assert_eq!(tween.value(ms(1000)), 0.0);
        assert_eq!(tween.target(), 0.0);
    }

    #[test]
    fn a_reversal_near_the_start_is_quick_and_one_near_the_end_takes_longer() {
        let quick = {
            let mut t = Tween::new(0.0, 1.0, ms(0), ms(200), Curve::Linear);
            t.retarget(ms(20), 0.0, ms(200), Curve::Linear);
            t.end() - ms(20)
        };
        let slow = {
            let mut t = Tween::new(0.0, 1.0, ms(0), ms(200), Curve::Linear);
            t.retarget(ms(180), 0.0, ms(200), Curve::Linear);
            t.end() - ms(180)
        };
        assert!(quick < slow);
        assert!(slow <= ms(200));
    }

    #[test]
    fn retargeting_a_finished_tween_starts_a_new_one() {
        let mut tween = Tween::new(0.0, 1.0, ms(0), ms(100), Curve::EaseOut);
        tween.retarget(ms(500), 0.25, ms(100), Curve::EaseOut);
        assert_eq!(tween.value(ms(500)), 1.0);
        assert_eq!(tween.value(ms(700)), 0.25);
    }
}
