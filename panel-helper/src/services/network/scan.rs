//! When the popup's Wi-Fi scans run (05 §2.7): pure scheduling on a clock the caller passes in.
//!
//! A scan is asked for when the popup opens and then every `interval` while it stays open
//! (`[panel.network] scan_seconds`, 0 = only on open and on the rescan button). NetworkManager
//! refuses a scan sooner than 10 s after the last one, so the scheduler never asks a device
//! before that: it counts from the later of the device's own `LastScan` and its last request and
//! waits out the rest. A request that failed is tried again after 2 s. A device that is
//! associating is left alone, and nothing is asked while the popup is closed, the session is
//! locked or the radio is off.

use std::collections::HashMap;
use std::time::Duration;

use tokio::time::Instant;

/// NetworkManager's own limit between two scans of one device.
pub const MIN_GAP: Duration = Duration::from_secs(10);

/// How long after a failed request the next one is tried.
pub const RETRY: Duration = Duration::from_secs(2);

/// How long a scan may stay "in flight" before the indicator gives up waiting for `LastScan`.
pub const SCANNING_PATIENCE: Duration = Duration::from_secs(20);

/// A Wi-Fi device as the scheduler sees it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScanDevice {
    pub path: String,
    /// Not unavailable, and not between `Preparing` and `IpCheck`.
    pub eligible: bool,
    /// How long ago the device's `LastScan` was (`None`: never).
    pub last_scan_age: Option<Duration>,
}

/// What to do now.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Plan {
    /// Devices to send `RequestScan` to now.
    pub request: Vec<String>,
    /// When to look again (`None`: nothing is pending).
    pub wake: Option<Instant>,
}

#[derive(Debug)]
pub struct Scanner {
    /// `None`: scan only on open and on request.
    interval: Option<Duration>,
    open: bool,
    /// The next round is due at this time.
    due: Option<Instant>,
    last_request: HashMap<String, Instant>,
}

impl Scanner {
    pub fn new(scan_seconds: u32) -> Scanner {
        Scanner {
            interval: (scan_seconds > 0).then(|| Duration::from_secs(u64::from(scan_seconds)).max(MIN_GAP)),
            open: false,
            due: None,
            last_request: HashMap::new(),
        }
    }

    /// The popup opened: scan as soon as the limit allows.
    pub fn open(&mut self, now: Instant) {
        if !self.open {
            self.open = true;
            self.due = Some(now);
        }
    }

    /// The popup closed (or the session locked, or the radio went off): nothing is pending.
    pub fn close(&mut self) {
        self.open = false;
        self.due = None;
    }

    /// When the next round is due, while the popup is open.
    pub fn wake(&self) -> Option<Instant> {
        self.due.filter(|_| self.open)
    }

    pub fn is_open(&self) -> bool {
        self.open
    }

    /// The rescan button: a round now, whatever the cadence (the limit still holds).
    pub fn manual(&mut self, now: Instant) {
        if self.open {
            self.due = Some(now);
        }
    }

    /// A request of ours failed: try again soon.
    pub fn failed(&mut self, now: Instant, device: &str) {
        self.last_request.remove(device);
        if self.open {
            self.due = Some(now + RETRY);
        }
    }

    /// Whether the limit lets `device` be asked at `now`, and if not, when it will.
    fn allowed_at(&self, device: &ScanDevice, now: Instant) -> Instant {
        let after_scan = device.last_scan_age.map(|age| now + MIN_GAP.saturating_sub(age));
        let after_request = self.last_request.get(&device.path).map(|at| *at + MIN_GAP);
        [after_scan, after_request]
            .into_iter()
            .flatten()
            .max()
            .unwrap_or(now)
            .max(now)
    }

    /// The scans to send at `now` and when to look again.
    pub fn poll(&mut self, now: Instant, devices: &[ScanDevice]) -> Plan {
        let mut plan = Plan::default();
        let Some(due) = self.due.filter(|_| self.open) else {
            return plan;
        };
        if now < due {
            plan.wake = Some(due);
            return plan;
        }
        let eligible: Vec<&ScanDevice> = devices.iter().filter(|device| device.eligible).collect();
        if eligible.is_empty() {
            // Nothing to scan (all associating, or no radio): look again in a round's time.
            self.due = self.interval.map(|interval| now + interval);
            plan.wake = self.due;
            return plan;
        }
        let mut waiting: Option<Instant> = None;
        for device in eligible {
            let allowed = self.allowed_at(device, now);
            if allowed <= now {
                self.last_request.insert(device.path.clone(), now);
                plan.request.push(device.path.clone());
            } else {
                waiting = Some(waiting.map_or(allowed, |other| other.min(allowed)));
            }
        }
        self.due = match waiting {
            // Some device must wait out the limit; the others were asked already and are not
            // asked again by this round (their own limit holds them back).
            Some(allowed) => Some(allowed + Duration::from_millis(1)),
            None => self.interval.map(|interval| now + interval),
        };
        plan.wake = self.due;
        plan
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn device(path: &str, age: Option<u64>) -> ScanDevice {
        ScanDevice {
            path: path.to_owned(),
            eligible: true,
            last_scan_age: age.map(Duration::from_secs),
        }
    }

    fn secs(origin: Instant, s: u64) -> Instant {
        origin + Duration::from_secs(s)
    }

    #[test]
    fn nothing_is_asked_while_the_popup_is_closed() {
        let origin = Instant::now();
        let mut scanner = Scanner::new(10);
        assert_eq!(scanner.poll(origin, &[device("w", None)]), Plan::default());
    }

    #[test]
    fn opening_scans_at_once_and_then_every_interval() {
        let origin = Instant::now();
        let mut scanner = Scanner::new(10);
        let devices = [device("w", None)];
        scanner.open(origin);
        let plan = scanner.poll(origin, &devices);
        assert_eq!(plan.request, ["w"]);
        assert_eq!(plan.wake, Some(secs(origin, 10)));
        // Too early: nothing, and the wake time stays.
        let plan = scanner.poll(secs(origin, 5), &devices);
        assert!(plan.request.is_empty());
        assert_eq!(plan.wake, Some(secs(origin, 10)));
        let plan = scanner.poll(secs(origin, 10), &devices);
        assert_eq!(plan.request, ["w"]);
        assert_eq!(plan.wake, Some(secs(origin, 20)));
    }

    #[test]
    fn the_limit_counts_from_the_later_of_last_scan_and_the_last_request() {
        let origin = Instant::now();
        let mut scanner = Scanner::new(10);
        scanner.open(origin);
        // The device scanned 4 s ago on its own: the request waits 6 s (+1 ms).
        let plan = scanner.poll(origin, &[device("w", Some(4))]);
        assert!(plan.request.is_empty());
        assert_eq!(plan.wake, Some(secs(origin, 6) + Duration::from_millis(1)));
        let plan = scanner.poll(plan.wake.unwrap(), &[device("w", Some(10))]);
        assert_eq!(plan.request, ["w"]);
    }

    #[test]
    fn a_reopened_popup_does_not_scan_inside_the_limit() {
        let origin = Instant::now();
        let mut scanner = Scanner::new(10);
        let devices = [device("w", None)];
        scanner.open(origin);
        assert_eq!(scanner.poll(origin, &devices).request, ["w"]);
        scanner.close();
        scanner.open(secs(origin, 3));
        let plan = scanner.poll(secs(origin, 3), &devices);
        assert!(plan.request.is_empty(), "NetworkManager would refuse it");
        assert_eq!(plan.wake, Some(secs(origin, 10) + Duration::from_millis(1)));
    }

    #[test]
    fn a_failed_request_is_retried_after_two_seconds() {
        let origin = Instant::now();
        let mut scanner = Scanner::new(30);
        let devices = [device("w", None)];
        scanner.open(origin);
        assert_eq!(scanner.poll(origin, &devices).request, ["w"]);
        scanner.failed(origin, "w");
        assert!(scanner.poll(secs(origin, 1), &devices).request.is_empty());
        assert_eq!(scanner.poll(secs(origin, 2), &devices).request, ["w"]);
    }

    #[test]
    fn a_device_that_is_associating_is_left_alone() {
        let origin = Instant::now();
        let mut scanner = Scanner::new(10);
        scanner.open(origin);
        let busy = ScanDevice {
            eligible: false,
            ..device("w", None)
        };
        let plan = scanner.poll(origin, std::slice::from_ref(&busy));
        assert!(plan.request.is_empty());
        assert_eq!(plan.wake, Some(secs(origin, 10)), "looks again a round later");
        assert_eq!(scanner.poll(secs(origin, 10), &[device("w", None)]).request, ["w"]);
    }

    #[test]
    fn zero_seconds_scans_on_open_and_on_the_button_only() {
        let origin = Instant::now();
        let mut scanner = Scanner::new(0);
        let devices = [device("w", None)];
        scanner.open(origin);
        let plan = scanner.poll(origin, &devices);
        assert_eq!(plan.request, ["w"]);
        assert_eq!(plan.wake, None);
        assert!(scanner.poll(secs(origin, 600), &devices).request.is_empty());
        scanner.manual(secs(origin, 601));
        assert_eq!(scanner.poll(secs(origin, 601), &devices).request, ["w"]);
    }

    #[test]
    fn closing_stops_everything() {
        let origin = Instant::now();
        let mut scanner = Scanner::new(10);
        let devices = [device("w", None)];
        scanner.open(origin);
        scanner.poll(origin, &devices);
        scanner.close();
        assert_eq!(scanner.poll(secs(origin, 10), &devices), Plan::default());
        assert!(!scanner.is_open());
    }

    #[test]
    fn two_devices_are_limited_separately() {
        let origin = Instant::now();
        let mut scanner = Scanner::new(10);
        scanner.open(origin);
        let plan = scanner.poll(origin, &[device("a", None), device("b", Some(3))]);
        assert_eq!(plan.request, ["a"]);
        assert_eq!(plan.wake, Some(secs(origin, 7) + Duration::from_millis(1)));
        let plan = scanner.poll(plan.wake.unwrap(), &[device("a", None), device("b", Some(10))]);
        assert_eq!(plan.request, ["b"], "a was asked 7 s ago: its own limit holds");
    }

    #[test]
    fn a_short_interval_is_raised_to_the_limit() {
        let mut scanner = Scanner::new(3);
        let origin = Instant::now();
        scanner.open(origin);
        let plan = scanner.poll(origin, &[device("w", None)]);
        assert_eq!(plan.wake, Some(secs(origin, 10)));
    }
}
