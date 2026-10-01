//! When an ended helper is started again ([`RestartPolicy`]).

use std::{
    collections::VecDeque,
    fmt,
    os::unix::process::ExitStatusExt,
    process::ExitStatus,
    time::{Duration, Instant},
};

/// How a helper process ended, or that it never started.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HelperExit {
    /// It exited with this code. Every helper uses 0 for a normal shutdown (the end of its link
    /// or connection, SIGTERM), 1 for a fatal error and 101 after a panic; the codes that say it
    /// cannot run in this session are its [`HelperSpec::fatal_codes`](super::HelperSpec).
    Code(i32),
    /// A signal killed it.
    Signal(i32),
    /// It could not be started: its socket, `exec` or its pidfd failed.
    NotStarted,
}

impl From<ExitStatus> for HelperExit {
    fn from(status: ExitStatus) -> Self {
        match (status.code(), status.signal()) {
            (Some(code), _) => HelperExit::Code(code),
            (None, Some(signal)) => HelperExit::Signal(signal),
            // Neither is only possible for a stopped or continued child, which `wait` never
            // reports; count it as a crash.
            (None, None) => HelperExit::Code(1),
        }
    }
}

impl fmt::Display for HelperExit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            HelperExit::Code(code) => write!(f, "exit code {code}"),
            HelperExit::Signal(signal) => write!(f, "signal {signal}"),
            HelperExit::NotStarted => f.write_str("not started"),
        }
    }
}

/// Why a supervisor gave up on a helper.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Failure {
    /// There is no binary in any of the places it is looked for.
    NotInstalled,
    /// It exited with one of its fatal codes: it cannot run in this session (no bus, a build
    /// that does not match Skarn's, a name another session owns), and restarting cannot help.
    FatalExit(i32),
    /// It ended [`RestartPolicy::MAX_RESTARTS`] times within [`RestartPolicy::WINDOW`] after
    /// being restarted.
    TooManyRestarts,
}

/// What the supervisor does after a helper ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Verdict {
    /// Start it again after this delay.
    Restart(Duration),
    /// Give up.
    Fail(Failure),
}

/// When an ended helper is started again.
///
/// Every end is restarted but the fatal exit codes the caller names, which say that the helper
/// cannot run in this session. That includes code 0: a helper only exits 0 when its link closed
/// or it was signalled, none of which is meant to happen while Skarn runs, and a bounded restart
/// recovers from all of them. A helper that cannot even be started counts as an end too.
/// Restarts wait `1 s · 2ⁿ` (at most 30 s), where `n` counts the restarts of the last 60 s, so a
/// helper that crashes once in a long while comes back at once and one that crashes in a loop
/// slows down; the sixth end within 60 s is given up on.
///
/// Time is passed in, so the policy runs on any clock.
#[derive(Debug, Default)]
pub struct RestartPolicy {
    /// When the restarts of the last [`Self::WINDOW`] were decided, oldest first.
    restarts: VecDeque<Instant>,
}

impl RestartPolicy {
    /// How long a restart counts against the helper.
    pub const WINDOW: Duration = Duration::from_secs(60);
    /// How many restarts [`Self::WINDOW`] holds before the supervisor gives up.
    pub const MAX_RESTARTS: usize = 5;
    /// The delay before a restart with no other in [`Self::WINDOW`].
    pub const FIRST_DELAY: Duration = Duration::from_secs(1);
    /// The longest delay.
    pub const MAX_DELAY: Duration = Duration::from_secs(30);

    /// Decides what follows `exit`, which happened at `now`; an exit code in `fatal` is given up
    /// on at once and does not count. A restart is counted from here on.
    pub fn after_exit(&mut self, exit: HelperExit, now: Instant, fatal: &[i32]) -> Verdict {
        if let HelperExit::Code(code) = exit {
            if fatal.contains(&code) {
                return Verdict::Fail(Failure::FatalExit(code));
            }
        }
        while self
            .restarts
            .front()
            .is_some_and(|restart| now.saturating_duration_since(*restart) >= Self::WINDOW)
        {
            self.restarts.pop_front();
        }
        if self.restarts.len() >= Self::MAX_RESTARTS {
            return Verdict::Fail(Failure::TooManyRestarts);
        }
        let delay = Self::delay(self.restarts.len());
        self.restarts.push_back(now);
        Verdict::Restart(delay)
    }

    /// The delay before a restart that follows `recent` others within [`Self::WINDOW`].
    pub fn delay(recent: usize) -> Duration {
        let factor = u32::try_from(recent)
            .ok()
            .and_then(|recent| 1u32.checked_shl(recent))
            .unwrap_or(u32::MAX);
        Self::FIRST_DELAY.saturating_mul(factor).min(Self::MAX_DELAY)
    }

    /// Forgets every restart (the helper was switched off and on again).
    pub fn reset(&mut self) {
        self.restarts.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn secs(secs: u64) -> Duration {
        Duration::from_secs(secs)
    }

    #[test]
    fn the_panel_helpers_code_2_fails_and_code_3_restarts() {
        // The panel's helpers have one fatal code (01 §3.2): 2, cannot run here. The portal's 3
        // (another session owns its name) is an ordinary end for them.
        let now = Instant::now();
        let mut policy = RestartPolicy::default();
        assert_eq!(
            policy.after_exit(HelperExit::Code(2), now, &[2]),
            Verdict::Fail(Failure::FatalExit(2))
        );
        assert_eq!(
            policy.after_exit(HelperExit::Code(3), now, &[2]),
            Verdict::Restart(secs(1))
        );
        // The fatal code left no trace, the restart did.
        assert_eq!(
            policy.after_exit(HelperExit::Code(1), now, &[2]),
            Verdict::Restart(secs(2))
        );
        // Signals are never fatal, whatever their number.
        assert_eq!(
            policy.after_exit(HelperExit::Signal(2), now, &[2]),
            Verdict::Restart(secs(4))
        );
        // Without fatal codes everything is restarted until the history is full.
        let mut policy = RestartPolicy::default();
        for n in 0..RestartPolicy::MAX_RESTARTS {
            assert!(matches!(
                policy.after_exit(HelperExit::Code(2), now + secs(n as u64), &[]),
                Verdict::Restart(_)
            ));
        }
        assert_eq!(
            policy.after_exit(HelperExit::Code(2), now + secs(10), &[]),
            Verdict::Fail(Failure::TooManyRestarts)
        );
    }
}
