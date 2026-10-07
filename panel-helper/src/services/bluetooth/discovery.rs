//! When the helper scans for devices (05 §2.7), as plain state on explicit instants: no bus, no
//! clock, so every rule is tested with a fake one.
//!
//! * Discovery runs **only while the Bluetooth popup is open** (`WatchSet::BLUETOOTH`), on the first
//!   powered adapter, and never while the session is locked or a pairing runs.
//! * It stops [`GRACE`] after the popup closes (a quick re-open keeps the session), at once when the
//!   adapter goes away, the session locks or a pairing starts, and when the cap
//!   (`scan_timeout_seconds`) ends it, after which "Scan again" starts it again.
//! * A session the helper did not start is none of its business: this type only knows its own.
//!
//! The service executes the [`Action`]s [`Discovery::step`] returns and reports back what happened
//! ([`Discovery::start_failed`]); BlueZ ties the session to the helper's bus connection, so a helper
//! that dies leaves nothing running whatever this does.

use std::collections::HashMap;
use std::time::Duration;

use tokio::time::Instant;

/// How long a closed popup keeps its scan, so that opening it again does not restart discovery.
pub const GRACE: Duration = Duration::from_millis(1500);

/// How long after its last sign of life an unpaired device stays in the list (05 §2.7); BlueZ
/// itself would keep it for about three minutes.
pub const FRESH: Duration = Duration::from_secs(45);

/// What the service must do to BlueZ.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Action {
    /// `Adapter1.StartDiscovery()` on the adapter at this path.
    Start(String),
    /// `Adapter1.StopDiscovery()`.
    Stop(String),
}

/// What decides whether a scan should run, read from the rest of the service.
#[derive(Clone, Debug, Default)]
pub struct Inputs {
    /// The Bluetooth popup is open.
    pub watching: bool,
    /// The session is locked.
    pub locked: bool,
    /// The first powered adapter's path: where a scan would run.
    pub adapter: Option<String>,
    /// A pairing is running (BlueZ prefers it without a scan).
    pub pairing: bool,
}

#[derive(Debug)]
struct Session {
    adapter: String,
    since: Instant,
}

/// The discovery state machine.
#[derive(Debug)]
pub struct Discovery {
    grace: Duration,
    cap: Option<Duration>,
    session: Option<Session>,
    /// When a closed popup's session ends.
    release_at: Option<Instant>,
    /// The cap ended the scan (or the user stopped it): nothing restarts it until "Scan again" or
    /// the popup closes.
    capped: bool,
    /// A start BlueZ refused: not tried again until something changes.
    failed: bool,
}

impl Discovery {
    /// `cap`: the most one popup scans (`None`: until it closes).
    pub fn new(grace: Duration, cap: Option<Duration>) -> Discovery {
        Discovery {
            grace,
            cap,
            session: None,
            release_at: None,
            capped: false,
            failed: false,
        }
    }

    /// Whether the helper holds a session (`BtStatus::discovering`).
    pub fn held(&self) -> bool {
        self.session.is_some()
    }

    /// Whether the cap, or a stop request, ended the scan (`BtStatus::scan_capped`).
    pub fn capped(&self) -> bool {
        self.capped
    }

    /// The adapter the session runs on.
    pub fn adapter(&self) -> Option<&str> {
        self.session.as_ref().map(|session| session.adapter.as_str())
    }

    /// A new cap (the configuration changed).
    pub fn set_cap(&mut self, cap: Option<Duration>) {
        self.cap = cap;
    }

    /// "Scan again": the next [`Discovery::step`] starts a scan if one is wanted.
    pub fn rescan(&mut self) {
        self.capped = false;
        self.failed = false;
    }

    /// The user stopped the scan: it ends now and does not restart until [`Discovery::rescan`] or
    /// the popup closing and opening again.
    pub fn pause(&mut self) -> Option<Action> {
        self.capped = true;
        self.release_at = None;
        self.session.take().map(|session| Action::Stop(session.adapter))
    }

    /// BlueZ refused the start (an adapter that is not ready): the session is not held, and the
    /// scan is not tried again until the popup is reopened, the adapter changes or `rescan`.
    pub fn start_failed(&mut self) {
        self.session = None;
        self.failed = true;
    }

    /// The session is gone without a call of ours (the adapter powered off, the daemon went away):
    /// forget it.
    pub fn lost(&mut self) {
        self.session = None;
        self.release_at = None;
    }

    /// Decides what to do at `now`: the calls to make, in order.
    pub fn step(&mut self, now: Instant, inputs: &Inputs) -> Vec<Action> {
        let mut actions = Vec::new();
        let wanted = inputs.watching && !inputs.locked && inputs.adapter.is_some() && !inputs.pairing;
        if !inputs.watching && self.session.is_none() {
            // A closed popup starts the next scan from scratch.
            self.capped = false;
            self.failed = false;
            self.release_at = None;
        }
        if let Some(session) = &self.session {
            let moved = inputs.adapter.as_deref() != Some(session.adapter.as_str());
            if wanted && !moved {
                self.release_at = None;
                if self.cap.is_some_and(|cap| now >= session.since + cap) {
                    actions.push(Action::Stop(session.adapter.clone()));
                    self.session = None;
                    self.capped = true;
                }
                return actions;
            }
            // Only a closed popup is given a grace period; a lock, a pairing or an adapter that
            // went away ends the scan at once.
            let closing = !inputs.watching && !moved && !inputs.locked && !inputs.pairing;
            if closing {
                let release_at = *self.release_at.get_or_insert(now + self.grace);
                if now < release_at {
                    return actions;
                }
            }
            actions.push(Action::Stop(session.adapter.clone()));
            self.session = None;
            self.release_at = None;
            if moved {
                self.failed = false;
            }
        }
        if wanted && !self.capped && !self.failed {
            let adapter = inputs.adapter.clone().expect("wanted means an adapter");
            actions.push(Action::Start(adapter.clone()));
            self.session = Some(Session { adapter, since: now });
            self.release_at = None;
        }
        actions
    }

    /// The next instant [`Discovery::step`] has something to do on its own: the end of the grace
    /// period or of the cap.
    pub fn deadline(&self) -> Option<Instant> {
        let session = self.session.as_ref()?;
        let cap = self.cap.map(|cap| session.since + cap);
        let grace = self.release_at;
        match (cap, grace) {
            (Some(cap), Some(grace)) => Some(cap.min(grace)),
            (cap, grace) => cap.or(grace),
        }
    }
}

/// When each device was last heard of (05 §2.7): an unpaired device is listed only while it is
/// fresh. A property change, an `InterfacesAdded` and, when a scan starts, a device that has an
/// RSSI all count.
#[derive(Debug, Default)]
pub struct Seen {
    at: HashMap<String, Instant>,
}

impl Seen {
    pub fn touch(&mut self, path: &str, now: Instant) {
        self.at.insert(path.to_owned(), now);
    }

    pub fn forget(&mut self, path: &str) {
        self.at.remove(path);
    }

    pub fn clear(&mut self) {
        self.at.clear();
    }

    /// Whether `path` was heard of within `window` of `now`.
    pub fn fresh(&self, path: &str, now: Instant, window: Duration) -> bool {
        self.at
            .get(path)
            .is_some_and(|at| now.saturating_duration_since(*at) < window)
    }

    /// When `path` stops being fresh, `None` if it never was seen.
    pub fn expires(&self, path: &str, window: Duration) -> Option<Instant> {
        self.at.get(path).map(|at| *at + window)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CAP: Duration = Duration::from_secs(600);

    fn inputs(watching: bool) -> Inputs {
        Inputs {
            watching,
            locked: false,
            adapter: Some("/org/bluez/hci0".into()),
            pairing: false,
        }
    }

    fn start() -> Action {
        Action::Start("/org/bluez/hci0".into())
    }

    fn stop() -> Action {
        Action::Stop("/org/bluez/hci0".into())
    }

    #[test]
    fn opening_the_popup_starts_one_scan_and_nothing_repeats_it() {
        let t0 = Instant::now();
        let mut discovery = Discovery::new(GRACE, Some(CAP));
        assert_eq!(discovery.step(t0, &inputs(false)), []);
        assert_eq!(discovery.step(t0, &inputs(true)), [start()]);
        assert!(discovery.held());
        assert_eq!(discovery.step(t0 + Duration::from_secs(5), &inputs(true)), []);
    }

    #[test]
    fn closing_stops_after_the_grace_period_and_not_before() {
        let t0 = Instant::now();
        let mut discovery = Discovery::new(GRACE, Some(CAP));
        discovery.step(t0, &inputs(true));
        let closed = t0 + Duration::from_secs(3);
        assert_eq!(discovery.step(closed, &inputs(false)), []);
        assert!(discovery.held());
        assert_eq!(discovery.deadline(), Some(closed + GRACE));
        assert_eq!(discovery.step(closed + Duration::from_millis(1499), &inputs(false)), []);
        assert_eq!(discovery.step(closed + GRACE, &inputs(false)), [stop()]);
        assert!(!discovery.held());
        assert_eq!(discovery.deadline(), None);
    }

    #[test]
    fn reopening_inside_the_grace_period_keeps_the_session() {
        let t0 = Instant::now();
        let mut discovery = Discovery::new(GRACE, Some(CAP));
        discovery.step(t0, &inputs(true));
        assert_eq!(discovery.step(t0 + Duration::from_secs(1), &inputs(false)), []);
        assert_eq!(
            discovery.step(t0 + Duration::from_millis(1500), &inputs(true)),
            [],
            "no second start"
        );
        // And the grace period does not stay armed: a later close waits its own full period.
        let later = t0 + Duration::from_secs(10);
        assert_eq!(discovery.step(later, &inputs(false)), []);
        assert_eq!(discovery.step(later + Duration::from_millis(1000), &inputs(false)), []);
        assert_eq!(discovery.step(later + GRACE, &inputs(false)), [stop()]);
    }

    #[test]
    fn the_cap_ends_the_scan_and_scan_again_restarts_it() {
        let t0 = Instant::now();
        let mut discovery = Discovery::new(GRACE, Some(CAP));
        discovery.step(t0, &inputs(true));
        assert_eq!(discovery.deadline(), Some(t0 + CAP));
        assert_eq!(discovery.step(t0 + CAP - Duration::from_secs(1), &inputs(true)), []);
        assert_eq!(discovery.step(t0 + CAP, &inputs(true)), [stop()]);
        assert!(discovery.capped() && !discovery.held());
        // Nothing restarts it by itself ...
        assert_eq!(discovery.step(t0 + CAP + Duration::from_secs(60), &inputs(true)), []);
        // ... but the button does, with a fresh cap.
        discovery.rescan();
        let again = t0 + CAP + Duration::from_secs(61);
        assert_eq!(discovery.step(again, &inputs(true)), [start()]);
        assert_eq!(discovery.deadline(), Some(again + CAP));
        assert!(!discovery.capped());
    }

    #[test]
    fn closing_the_popup_forgets_the_cap() {
        let t0 = Instant::now();
        let mut discovery = Discovery::new(GRACE, Some(CAP));
        discovery.step(t0, &inputs(true));
        discovery.step(t0 + CAP, &inputs(true));
        assert!(discovery.capped());
        discovery.step(t0 + CAP + Duration::from_secs(1), &inputs(false));
        assert!(!discovery.capped());
        assert_eq!(
            discovery.step(t0 + CAP + Duration::from_secs(2), &inputs(true)),
            [start()]
        );
    }

    #[test]
    fn without_a_cap_a_scan_runs_until_the_popup_closes() {
        let t0 = Instant::now();
        let mut discovery = Discovery::new(GRACE, None);
        discovery.step(t0, &inputs(true));
        assert_eq!(discovery.deadline(), None);
        assert_eq!(discovery.step(t0 + Duration::from_secs(100_000), &inputs(true)), []);
    }

    #[test]
    fn a_lock_a_pairing_and_a_vanished_adapter_stop_it_at_once() {
        let t0 = Instant::now();
        let mut discovery = Discovery::new(GRACE, Some(CAP));
        discovery.step(t0, &inputs(true));
        let locked = Inputs {
            locked: true,
            ..inputs(true)
        };
        assert_eq!(discovery.step(t0 + Duration::from_secs(1), &locked), [stop()]);
        // Unlocked again: it starts again.
        assert_eq!(discovery.step(t0 + Duration::from_secs(2), &inputs(true)), [start()]);
        let pairing = Inputs {
            pairing: true,
            ..inputs(true)
        };
        assert_eq!(discovery.step(t0 + Duration::from_secs(3), &pairing), [stop()]);
        assert_eq!(
            discovery.step(t0 + Duration::from_secs(4), &pairing),
            [],
            "not while pairing"
        );
        assert_eq!(discovery.step(t0 + Duration::from_secs(5), &inputs(true)), [start()]);
        let powered_off = Inputs {
            adapter: None,
            ..inputs(true)
        };
        assert_eq!(discovery.step(t0 + Duration::from_secs(6), &powered_off), [stop()]);
        assert!(!discovery.held());
    }

    #[test]
    fn a_new_first_adapter_moves_the_scan() {
        let t0 = Instant::now();
        let mut discovery = Discovery::new(GRACE, Some(CAP));
        discovery.step(t0, &inputs(true));
        let other = Inputs {
            adapter: Some("/org/bluez/hci1".into()),
            ..inputs(true)
        };
        assert_eq!(
            discovery.step(t0 + Duration::from_secs(1), &other),
            [stop(), Action::Start("/org/bluez/hci1".into())]
        );
        assert_eq!(discovery.adapter(), Some("/org/bluez/hci1"));
    }

    #[test]
    fn a_refused_start_is_not_hammered() {
        let t0 = Instant::now();
        let mut discovery = Discovery::new(GRACE, Some(CAP));
        assert_eq!(discovery.step(t0, &inputs(true)), [start()]);
        discovery.start_failed();
        assert!(!discovery.held());
        assert_eq!(discovery.step(t0 + Duration::from_secs(1), &inputs(true)), []);
        // Closing and opening the popup tries again.
        discovery.step(t0 + Duration::from_secs(2), &inputs(false));
        assert_eq!(discovery.step(t0 + Duration::from_secs(3), &inputs(true)), [start()]);
    }

    #[test]
    fn a_stop_request_ends_the_scan_until_scan_again() {
        let t0 = Instant::now();
        let mut discovery = Discovery::new(GRACE, Some(CAP));
        discovery.step(t0, &inputs(true));
        assert_eq!(discovery.pause(), Some(stop()));
        assert!(discovery.capped());
        assert_eq!(discovery.step(t0 + Duration::from_secs(1), &inputs(true)), []);
        discovery.rescan();
        assert_eq!(discovery.step(t0 + Duration::from_secs(2), &inputs(true)), [start()]);
    }

    #[test]
    fn a_session_that_ended_by_itself_is_forgotten_and_restarted() {
        let t0 = Instant::now();
        let mut discovery = Discovery::new(GRACE, Some(CAP));
        discovery.step(t0, &inputs(true));
        discovery.lost();
        assert_eq!(discovery.step(t0 + Duration::from_secs(1), &inputs(true)), [start()]);
    }

    #[test]
    fn devices_are_fresh_for_45_seconds() {
        let t0 = Instant::now();
        let mut seen = Seen::default();
        assert!(!seen.fresh("/d", t0, FRESH));
        seen.touch("/d", t0);
        assert!(seen.fresh("/d", t0 + Duration::from_secs(44), FRESH));
        assert!(!seen.fresh("/d", t0 + FRESH, FRESH));
        assert_eq!(seen.expires("/d", FRESH), Some(t0 + FRESH));
        // A sign of life renews it.
        seen.touch("/d", t0 + Duration::from_secs(40));
        assert!(seen.fresh("/d", t0 + Duration::from_secs(80), FRESH));
        seen.forget("/d");
        assert!(!seen.fresh("/d", t0, FRESH));
    }
}
