//! How often a capture asks for frames, and how often a stream renegotiates.
//!
//! ext-image-copy-capture holds a capture until the source changes, so an idle source costs
//! nothing however eagerly frames are asked for. A changing one would be copied at the display
//! rate, though, which a consumer that asked for 30 frames a second only throws away. The
//! [`Pacer`] spaces the requests: the next one goes out `1 / max_fps` after the previous one
//! went out, or as soon as its frame is ready if that took longer.
//!
//! A [`Throttle`] spaces something that may be asked for in bursts, a stream renegotiating while
//! a window is resized: at once when the last time was long enough ago, otherwise once the gap
//! has passed, and then only once for everything asked for meanwhile.
//!
//! Both take the time as an argument, so that tests run on made-up instants.

use std::time::{Duration, Instant};

/// The highest rate the portal captures at, whatever the display's refresh.
pub const MAX_FPS: u32 = 240;

/// The rate a display refreshing at `refresh_mhz` bounds a capture to: its refresh rounded to
/// whole frames a second, at most [`MAX_FPS`], and [`MAX_FPS`] when the refresh is unknown.
pub fn refresh_fps(refresh_mhz: i32) -> u32 {
    match u32::try_from(refresh_mhz) {
        // Rounded to the nearest: 59.94 Hz is 60, and so is 60.2 Hz.
        Ok(millihertz) if millihertz > 0 => ((millihertz + 500) / 1000).clamp(1, MAX_FPS),
        _ => MAX_FPS,
    }
}

/// Spaces the frame requests of one capture.
#[derive(Clone, Debug)]
pub struct Pacer {
    interval: Duration,
    /// When the next request may go out; `None` before the first frame.
    next_allowed: Option<Instant>,
}

impl Pacer {
    /// A pacer for at most `max_fps` frames a second (at least 1).
    pub fn new(max_fps: u32) -> Self {
        Pacer {
            interval: interval(max_fps),
            next_allowed: None,
        }
    }

    /// Changes the rate, e.g. to what a consumer negotiated. It applies from the next frame on.
    pub fn set_max_fps(&mut self, max_fps: u32) {
        self.interval = interval(max_fps);
    }

    /// The shortest time between two requests.
    pub fn interval(&self) -> Duration {
        self.interval
    }

    /// A frame requested at `requested_at` is ready: the next request waits for the interval
    /// counted from then.
    pub fn delivered(&mut self, requested_at: Instant) {
        self.next_allowed = Some(requested_at + self.interval);
    }

    /// When the next request may go out, if that is later than `now`.
    pub fn wait_until(&self, now: Instant) -> Option<Instant> {
        self.next_allowed.filter(|at| *at > now)
    }

    /// When the next request may go out, once a frame was delivered.
    pub fn next_allowed(&self) -> Option<Instant> {
        self.next_allowed
    }
}

/// The time between two frames at `max_fps` frames a second (at least 1).
pub fn interval(max_fps: u32) -> Duration {
    Duration::from_secs(1) / max_fps.max(1)
}

/// Spaces something asked for in bursts to one run per `gap` at most.
#[derive(Clone, Debug)]
pub struct Throttle {
    gap: Duration,
    /// When it last ran.
    last: Option<Instant>,
    /// When the run asked for is due; `None` when nothing is asked for.
    due: Option<Instant>,
}

impl Throttle {
    /// How far apart a stream renegotiates at most while its source keeps changing size: a
    /// window being resized updates four times a second instead of freezing, and PipeWire and
    /// the consumer are not flooded.
    pub const RENEGOTIATION: Duration = Duration::from_millis(250);

    pub fn new(gap: Duration) -> Self {
        Throttle {
            gap,
            last: None,
            due: None,
        }
    }

    /// A run is asked for at `now`. Returns when it is due: `now` when the last run was at
    /// least the gap ago, else the end of the gap. Asking again before it ran changes nothing.
    pub fn request(&mut self, now: Instant) -> Instant {
        *self.due.get_or_insert(match self.last {
            Some(last) if now < last + self.gap => last + self.gap,
            _ => now,
        })
    }

    /// When the run asked for is due, if one is.
    pub fn due(&self) -> Option<Instant> {
        self.due
    }

    /// Whether the run asked for is due at `now`. If it is, it counts as run at `now`: the
    /// caller runs it, with the newest state rather than the state of when it was asked for.
    pub fn fire(&mut self, now: Instant) -> bool {
        match self.due {
            Some(due) if due <= now => {
                self.due = None;
                self.last = Some(now);
                true
            }
            _ => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: Duration = Duration::from_millis(1);

    #[test]
    fn refresh_rates_round_and_are_capped() {
        assert_eq!(refresh_fps(60_000), 60);
        assert_eq!(refresh_fps(59_940), 60);
        assert_eq!(refresh_fps(60_200), 60);
        assert_eq!(refresh_fps(143_998), 144);
        assert_eq!(refresh_fps(360_000), MAX_FPS);
        assert_eq!(refresh_fps(400), 1, "a very slow panel still captures");
        assert_eq!(refresh_fps(0), MAX_FPS, "unknown");
        assert_eq!(refresh_fps(-1), MAX_FPS);
    }

    #[test]
    fn requests_are_spaced_by_the_interval_from_the_last_request() {
        let t0 = Instant::now();
        let mut pacer = Pacer::new(50);
        assert_eq!(pacer.interval(), 20 * MS);
        assert_eq!(pacer.wait_until(t0), None, "the first frame goes at once");
        assert_eq!(pacer.next_allowed(), None);

        // Requested at t0, ready 5 ms later: the next request waits until t0 + 20 ms.
        pacer.delivered(t0);
        assert_eq!(pacer.next_allowed(), Some(t0 + 20 * MS));
        assert_eq!(pacer.wait_until(t0 + 5 * MS), Some(t0 + 20 * MS));
        assert_eq!(pacer.wait_until(t0 + 19 * MS), Some(t0 + 20 * MS));
        assert_eq!(pacer.wait_until(t0 + 20 * MS), None);

        // A frame that took longer than the interval (an idle source) allows the next request
        // as soon as it is ready.
        pacer.delivered(t0 + 20 * MS);
        assert_eq!(pacer.wait_until(t0 + 500 * MS), None);

        // A new rate applies from the next frame on.
        pacer.set_max_fps(10);
        assert_eq!(pacer.wait_until(t0 + 30 * MS), Some(t0 + 40 * MS));
        pacer.delivered(t0 + 500 * MS);
        assert_eq!(pacer.wait_until(t0 + 550 * MS), Some(t0 + 600 * MS));
        pacer.set_max_fps(0);
        assert_eq!(pacer.interval(), Duration::from_secs(1), "at least one a second");
    }

    #[test]
    fn a_throttle_runs_at_once_then_once_per_gap() {
        let t0 = Instant::now();
        let mut throttle = Throttle::new(Throttle::RENEGOTIATION);
        assert!(!throttle.fire(t0), "nothing asked for");

        // The first request is due at once.
        assert_eq!(throttle.request(t0), t0);
        assert!(throttle.fire(t0));
        assert_eq!(throttle.due(), None);

        // A burst within the gap: due at the end of the gap, and only once.
        assert_eq!(throttle.request(t0 + 10 * MS), t0 + 250 * MS);
        assert_eq!(throttle.request(t0 + 100 * MS), t0 + 250 * MS);
        assert_eq!(throttle.request(t0 + 200 * MS), t0 + 250 * MS);
        assert!(!throttle.fire(t0 + 249 * MS));
        assert!(throttle.fire(t0 + 251 * MS));
        assert!(!throttle.fire(t0 + 300 * MS), "ran once for the whole burst");

        // Counted from when it ran, not from when it was due.
        assert_eq!(throttle.request(t0 + 400 * MS), t0 + 501 * MS);
        assert!(throttle.fire(t0 + 501 * MS));

        // Long after the last run, at once again.
        assert_eq!(throttle.request(t0 + 2000 * MS), t0 + 2000 * MS);
    }
}
