//! The panel's idle timers (03 §6.11.3, 04 §1.4, contract A3): `[idle] lock_after` locks the
//! session with the lock screen, `screen_off_after` switches every output off, each counted from
//! the later of the last physical input and the moment the value was last applied (so saving the
//! config never locks at once). Only with the panel on (04 D5); an idle daemon of the user's on
//! ext-idle-notify goes on working beside them.
//!
//! **One timer, never re-armed per input event.** It is armed for the earliest deadline counted
//! from the last input it knew of; when it fires it reads [`Skarn::last_activity_ms`] afresh, so
//! input in between only moves the deadline, at no cost per event. What to do is decided by one
//! pure function ([`idle_step`]). Each of the two actions happens once per stretch without input:
//! an output lit again without input (an IPC `set-output-power`), or a session unlocked by a
//! locker without a key, stays so until the next stretch. While nothing is left to do, or idle is
//! inhibited, the timer comes back after the shorter timeout to look again.

use std::time::Duration;

use smithay::reexports::calloop::{
    timer::{TimeoutAction, Timer},
    RegistrationToken,
};
use tracing::{debug, info, warn};

use super::config::PanelConfigDiff;
use crate::{
    lock::{LockReason, LockStart},
    power::{IdleConfig, OutputPower, PowerCause},
    state::Skarn,
};

/// The shortest interval the timer looks again at.
const MIN_POLL: Duration = Duration::from_secs(1);

/// What the idle stretch has had done to it already.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct IdleDone {
    pub lock: bool,
    pub screen_off: bool,
}

/// What [`idle_step`] decides from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct IdleFacts {
    /// Now, on the compositor's monotonic clock.
    pub now: Duration,
    /// When the stretch without input began: the later of the last input and the moment the
    /// timeouts were applied.
    pub since: Duration,
    /// Idle is inhibited (a visible inhibitor or an IPC holder; never while locked, S1's rule).
    pub inhibited: bool,
    /// The session is locked (by anyone).
    pub locked: bool,
    /// Some output is on.
    pub any_lit: bool,
    pub done: IdleDone,
}

/// What to do now, and when to look again.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct IdleStep {
    pub lock: bool,
    pub screen_off: bool,
    /// When the timer fires next; `None`: both timeouts are off.
    pub next: Option<Duration>,
}

/// The idle decision (03 §6.11.3): lock when the session is not locked, idle is not inhibited
/// and `lock_after` passed; switch the outputs off when some is lit, idle is not inhibited and
/// `screen_off_after` passed; each once per stretch. The next look is the earliest deadline still
/// ahead, else after the shorter timeout (at least [`MIN_POLL`]).
pub fn idle_step(facts: IdleFacts, lock_after: Option<Duration>, screen_off_after: Option<Duration>) -> IdleStep {
    let idle = facts.now.saturating_sub(facts.since);
    let passed = |after: Option<Duration>| after.is_some_and(|after| idle >= after);
    let lock = passed(lock_after) && !facts.locked && !facts.inhibited && !facts.done.lock;
    let screen_off = passed(screen_off_after) && facts.any_lit && !facts.inhibited && !facts.done.screen_off;
    let ahead = |after: Option<Duration>, done: bool| {
        after
            .filter(|_| !done)
            .map(|after| facts.since + after)
            .filter(|at| *at > facts.now)
    };
    let deadline = [
        ahead(lock_after, facts.done.lock || lock),
        ahead(screen_off_after, facts.done.screen_off || screen_off),
    ]
    .into_iter()
    .flatten()
    .min();
    let poll = [lock_after, screen_off_after]
        .into_iter()
        .flatten()
        .min()
        .map(|after| facts.now + after.max(MIN_POLL));
    IdleStep {
        lock,
        screen_off,
        next: deadline.or(poll),
    }
}

/// The timer and what it knows (see the module documentation), in [`super::Panel::idle`].
#[derive(Debug, Default)]
pub struct PanelIdle {
    /// The armed timer and the instant it fires at.
    timer: Option<(RegistrationToken, Duration)>,
    /// When the timeouts were last applied (the panel switched on, `[idle]` reloaded).
    applied: Duration,
    /// The stretch [`PanelIdle::done`] is about.
    stretch: Duration,
    done: IdleDone,
}

impl PanelIdle {
    /// When the timer fires next, if it is armed.
    pub fn armed(&self) -> Option<Duration> {
        self.timer.map(|(_, at)| at)
    }
}

impl Skarn {
    /// The body of `on_panel_config_changed` for the idle timers: switched on with the panel, off
    /// without it, counted afresh when `[idle]` changed (04 §1.6).
    pub(crate) fn panel_idle_config_changed(&mut self, diff: &PanelConfigDiff) {
        if diff.enabled.is_some() || diff.idle {
            self.panel.idle.applied = self.clock.now().into();
            self.panel.idle.done = IdleDone::default();
            self.panel_idle_check();
        }
    }

    /// Looks at the idle stretch now: acts on what is due and arms the timer for the next look.
    pub(crate) fn panel_idle_check(&mut self) {
        let idle: IdleConfig = self.config.idle;
        let (lock_after, screen_off_after) = (idle.lock_timeout(), idle.screen_off_timeout());
        if !self.panel.enabled || (lock_after.is_none() && screen_off_after.is_none()) {
            self.panel_idle_disarm();
            return;
        }
        let now: Duration = self.clock.now().into();
        let last = self.last_activity_ms().map(Duration::from_millis).unwrap_or_default();
        let since = last.max(self.panel.idle.applied);
        if since != self.panel.idle.stretch {
            self.panel.idle.stretch = since;
            self.panel.idle.done = IdleDone::default();
        }
        let facts = IdleFacts {
            now,
            since,
            inhibited: self.idle_inhibited(),
            locked: self.is_locked(),
            any_lit: self
                .space
                .outputs()
                .any(|output| self.output_power(output) == OutputPower::On),
            done: self.panel.idle.done,
        };
        let step = idle_step(facts, lock_after, screen_off_after);
        if step.lock {
            self.panel.idle.done.lock = true;
            match self.lock_internal(LockReason::Idle) {
                LockStart::Locked => info!(idle = ?now.saturating_sub(since), "idle: locked"),
                LockStart::Already => {}
                LockStart::Refused => debug!("idle: the lock was refused"),
            }
        }
        if step.screen_off {
            self.panel.idle.done.screen_off = true;
            info!(idle = ?now.saturating_sub(since), "idle: the outputs go off");
            self.set_all_outputs_power(OutputPower::Off, PowerCause::Idle);
        }
        match step.next {
            Some(at) => self.panel_idle_arm(at, now),
            None => self.panel_idle_disarm(),
        }
    }

    /// Arms the timer for `at` (a timer armed for that instant already stays).
    fn panel_idle_arm(&mut self, at: Duration, now: Duration) {
        if self.panel.idle.armed() == Some(at) {
            return;
        }
        self.panel_idle_disarm();
        let timer = Timer::from_duration(at.saturating_sub(now));
        match self.handle.insert_source(timer, |_, _, state: &mut Skarn| {
            state.panel.idle.timer = None;
            state.panel.stats.timer_wakeups += 1;
            state.panel_idle_check();
            TimeoutAction::Drop
        }) {
            Ok(token) => self.panel.idle.timer = Some((token, at)),
            Err(err) => warn!("the idle timers cannot run: {}", err.error),
        }
    }

    fn panel_idle_disarm(&mut self) {
        if let Some((token, _)) = self.panel.idle.timer.take() {
            self.handle.remove(token);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MIN: Duration = Duration::from_secs(60);

    fn secs(s: u64) -> Duration {
        Duration::from_secs(s)
    }

    /// Idle for `idle` seconds, since second 1000.
    fn facts(idle: u64) -> IdleFacts {
        IdleFacts {
            now: secs(1000 + idle),
            since: secs(1000),
            inhibited: false,
            locked: false,
            any_lit: true,
            done: IdleDone::default(),
        }
    }

    /// 03 §6.11.3's table: `lock_after` 5 min, `screen_off_after` 10 min unless a row says.
    #[test]
    fn idle_step_table() {
        let (lock, off) = (Some(5 * MIN), Some(10 * MIN));
        let step = |facts: IdleFacts| idle_step(facts, lock, off);

        // Short of both: nothing, the lock's deadline next.
        let short = step(facts(60));
        assert_eq!((short.lock, short.screen_off), (false, false));
        assert_eq!(short.next, Some(secs(1000 + 300)));
        // The lock's time: lock, then the screen's deadline.
        let locks = step(facts(300));
        assert_eq!((locks.lock, locks.screen_off), (true, false));
        assert_eq!(locks.next, Some(secs(1000 + 600)));
        // Locked already (a locker, or the lock done): no second lock.
        let locked = step(IdleFacts {
            locked: true,
            ..facts(400)
        });
        assert!(!locked.lock);
        let done = step(IdleFacts {
            done: IdleDone {
                lock: true,
                screen_off: false,
            },
            ..facts(400)
        });
        assert!(!done.lock);
        assert_eq!(done.next, Some(secs(1000 + 600)));
        // The screens' time: off, once, whether locked or not.
        let off_now = step(IdleFacts {
            locked: true,
            done: IdleDone {
                lock: true,
                screen_off: false,
            },
            ..facts(600)
        });
        assert_eq!((off_now.lock, off_now.screen_off), (false, true));
        // Nothing left: the timer comes back after the shorter timeout.
        let all_done = step(IdleFacts {
            done: IdleDone {
                lock: true,
                screen_off: true,
            },
            ..facts(700)
        });
        assert_eq!((all_done.lock, all_done.screen_off), (false, false));
        assert_eq!(all_done.next, Some(secs(1700 + 300)));
        // Every output dark already: nothing to switch off.
        let dark = step(IdleFacts {
            any_lit: false,
            locked: true,
            ..facts(700)
        });
        assert!(!dark.screen_off);

        // Inhibited (a video): neither, however long.
        let inhibited = step(IdleFacts {
            inhibited: true,
            ..facts(3600)
        });
        assert_eq!((inhibited.lock, inhibited.screen_off), (false, false));
        assert_eq!(inhibited.next, Some(secs(4600 + 300)));

        // Zero disables each.
        let no_lock = idle_step(facts(900), None, off);
        assert_eq!((no_lock.lock, no_lock.screen_off), (false, true));
        let no_off = idle_step(facts(900), lock, None);
        assert_eq!((no_off.lock, no_off.screen_off), (true, false));
        let neither = idle_step(facts(900), None, None);
        assert_eq!(neither, IdleStep::default());

        // The screens before the lock: off at 2 min, the lock at 5.
        let early_off = idle_step(facts(120), lock, Some(2 * MIN));
        assert_eq!((early_off.lock, early_off.screen_off), (false, true));
        assert_eq!(early_off.next, Some(secs(1000 + 300)));

        // Input in between moves the deadlines: a stretch that began later is short of both.
        let moved = step(IdleFacts {
            since: secs(1250),
            ..facts(300)
        });
        assert_eq!((moved.lock, moved.screen_off), (false, false));
        assert_eq!(moved.next, Some(secs(1250 + 300)));
    }
}
