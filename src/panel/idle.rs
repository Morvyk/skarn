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
//!
//! **What holds the timers off.** Besides the idle inhibitors, which hold both actions, two
//! things hold each of them off when `[idle]` says so ([`IdleHolds`], decided by [`lock_holds`]
//! and [`screen_off_holds`]): a fullscreen window that covers its output
//! (`lock_inhibit_fullscreen`, `screen_off_inhibit_fullscreen`; a fullscreen window another
//! window's focus left behind, or one minimized by `fullscreen_unfocus`, does not count) and an
//! MPRIS player whose `PlaybackStatus` is `Playing` (`lock_inhibit_mpris`,
//! `screen_off_inhibit_mpris`; the panel helper's player list is the source, so paused and
//! stopped players do not count, and a player that vanishes from the bus stops counting). The
//! four flags are independent: a film may keep the screens on and the session unlocked, music
//! only the session unlocked. When the last hold of an action ends its count starts again from
//! that moment (`lock_hold_ended`, `screen_hold_ended`), so the session never locks and the
//! screens never go dark at the instant a film or a song ends. Like the idle inhibitors, the
//! screens' holds count only while the session is not locked: behind the lock screen nobody is
//! watching the film. The lock action (Super+L, `skarn msg lock`) and `set-output-power` are not
//! the idle timer's and are never held. The holds are looked at once per main-loop turn
//! ([`Skarn::panel_idle_holds_refresh`]) and published as `SessionState.lock_held_by` and
//! `screen_off_held_by`.

use std::time::Duration;

use smithay::reexports::calloop::{
    timer::{TimeoutAction, Timer},
    RegistrationToken,
};
use tracing::{debug, info, warn};

use skarn_panel_proto::panel::Playback;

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
    /// When the lock's count began: `since`, or later when the lock's last hold ended after it.
    pub lock_since: Duration,
    /// A fullscreen window or a playing player holds the lock off.
    pub lock_held: bool,
    /// When the screens' count began: `since`, or later when their last hold ended after it.
    pub screen_off_since: Duration,
    /// A fullscreen window or a playing player holds the screens on.
    pub screen_off_held: bool,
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

/// The idle decision (03 §6.11.3): lock when the session is not locked, idle is not inhibited,
/// nothing holds the lock and `lock_after` passed; switch the outputs off when some is lit, idle
/// is not inhibited, nothing holds the screens on and `screen_off_after` passed; each once per
/// stretch. The next look is the earliest deadline still ahead, else after the shorter timeout
/// (at least [`MIN_POLL`]).
pub fn idle_step(facts: IdleFacts, lock_after: Option<Duration>, screen_off_after: Option<Duration>) -> IdleStep {
    let passed = |after: Option<Duration>, since: Duration| {
        after.is_some_and(|after| facts.now.saturating_sub(since) >= after)
    };
    let lock = passed(lock_after, facts.lock_since)
        && !facts.locked
        && !facts.inhibited
        && !facts.lock_held
        && !facts.done.lock;
    let screen_off = passed(screen_off_after, facts.screen_off_since)
        && facts.any_lit
        && !facts.inhibited
        && !facts.screen_off_held
        && !facts.done.screen_off;
    let ahead = |after: Option<Duration>, since: Duration, done: bool| {
        after
            .filter(|_| !done)
            .map(|after| since + after)
            .filter(|at| *at > facts.now)
    };
    let deadline = [
        ahead(lock_after, facts.lock_since, facts.done.lock || lock),
        ahead(
            screen_off_after,
            facts.screen_off_since,
            facts.done.screen_off || screen_off,
        ),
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

/// What holds one of the idle timers (the auto-lock, or the screens going off) off besides the
/// idle inhibitors.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct IdleHolds {
    /// A fullscreen window covers its output.
    pub fullscreen: bool,
    /// An MPRIS player is playing.
    pub mpris: bool,
}

impl IdleHolds {
    pub fn is_empty(&self) -> bool {
        !self.fullscreen && !self.mpris
    }

    /// The names `SessionState.lock_held_by` and `screen_off_held_by` list.
    pub fn names(&self) -> Vec<String> {
        let mut names = Vec::new();
        if self.fullscreen {
            names.push("fullscreen".to_owned());
        }
        if self.mpris {
            names.push("mpris".to_owned());
        }
        names
    }
}

/// What holds the lock off, from what is the case (`fullscreen`: a window covers an output;
/// `playing`: some player's status is `Playing`) and what `[idle]` asks for. Nothing holds it
/// when the lock timer is off.
pub fn lock_holds(idle: &IdleConfig, fullscreen: bool, playing: bool) -> IdleHolds {
    if idle.lock_timeout().is_none() {
        return IdleHolds::default();
    }
    IdleHolds {
        fullscreen: idle.lock_inhibit_fullscreen && fullscreen,
        mpris: idle.lock_inhibit_mpris && playing,
    }
}

/// What holds the screens on, from the same facts and `[idle]`'s `screen_off_inhibit_*` flags.
/// Nothing holds them while the session is `locked` (nobody watches a film behind the lock
/// screen; the idle inhibitors do not count then either) or when the screen-off timer is off.
pub fn screen_off_holds(idle: &IdleConfig, fullscreen: bool, playing: bool, locked: bool) -> IdleHolds {
    if locked || idle.screen_off_timeout().is_none() {
        return IdleHolds::default();
    }
    IdleHolds {
        fullscreen: idle.screen_off_inhibit_fullscreen && fullscreen,
        mpris: idle.screen_off_inhibit_mpris && playing,
    }
}

/// Both timers' holds at one look.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct HeldOff {
    pub lock: IdleHolds,
    pub screen_off: IdleHolds,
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
    /// What held the timers off at the last look.
    holds: HeldOff,
    /// When the lock's last hold ended: its count starts again from then.
    lock_hold_ended: Duration,
    /// When the screens' last hold ended: their count starts again from then.
    screen_hold_ended: Duration,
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
        let holds = self.panel_idle_holds_update();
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
            lock_since: since.max(self.panel.idle.lock_hold_ended),
            lock_held: !holds.lock.is_empty(),
            screen_off_since: since.max(self.panel.idle.screen_hold_ended),
            screen_off_held: !holds.screen_off.is_empty(),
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

    /// What holds the idle timers off now (nothing without the panel).
    pub(crate) fn panel_idle_holds(&self) -> HeldOff {
        if !self.panel.enabled {
            return HeldOff::default();
        }
        let idle: IdleConfig = self.config.idle;
        let (lock, screen_off) = (idle.lock_timeout().is_some(), idle.screen_off_timeout().is_some());
        // Each fact is looked up only when a flag that is in force asks for it.
        let fullscreen = ((lock && idle.lock_inhibit_fullscreen) || (screen_off && idle.screen_off_inhibit_fullscreen))
            && self.any_fullscreen_covering();
        let playing = ((lock && idle.lock_inhibit_mpris) || (screen_off && idle.screen_off_inhibit_mpris))
            && self
                .panel
                .core
                .model
                .players()
                .any(|player| player.status == Playback::Playing);
        HeldOff {
            lock: lock_holds(&idle, fullscreen, playing),
            screen_off: screen_off_holds(&idle, fullscreen, playing, self.is_locked()),
        }
    }

    /// Looks at the holds: records them, restarts a timer's count when its last hold ended, and
    /// tells the IPC of a change.
    fn panel_idle_holds_update(&mut self) -> HeldOff {
        let holds = self.panel_idle_holds();
        let before = std::mem::replace(&mut self.panel.idle.holds, holds);
        if before != holds {
            let now: Duration = self.clock.now().into();
            if holds.lock.is_empty() && !before.lock.is_empty() {
                self.panel.idle.lock_hold_ended = now;
            }
            if holds.screen_off.is_empty() && !before.screen_off.is_empty() {
                self.panel.idle.screen_hold_ended = now;
            }
            debug!(?holds, "idle: the holds changed");
            self.ipc_idle_holds_changed();
        }
        holds
    }

    /// Once per main-loop turn: looks at the holds, and at the idle stretch when they changed.
    pub(crate) fn panel_idle_holds_refresh(&mut self) {
        if self.panel_idle_holds() != self.panel.idle.holds {
            self.panel_idle_check();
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
            lock_since: secs(1000),
            lock_held: false,
            screen_off_since: secs(1000),
            screen_off_held: false,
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
            lock_since: secs(1250),
            screen_off_since: secs(1250),
            ..facts(300)
        });
        assert_eq!((moved.lock, moved.screen_off), (false, false));
        assert_eq!(moved.next, Some(secs(1250 + 300)));
    }

    /// The lock held by a fullscreen window or a playing player: no lock however long, the
    /// screen-off (which nothing holds here) unaffected; once the hold has ended the count starts
    /// from then.
    #[test]
    fn a_hold_of_the_lock_stops_the_lock_and_not_the_screen_off() {
        let (lock, off) = (Some(5 * MIN), Some(10 * MIN));
        let held = idle_step(
            IdleFacts {
                lock_held: true,
                ..facts(3600)
            },
            lock,
            off,
        );
        assert!(!held.lock);
        assert!(held.screen_off, "this hold is the lock's alone");
        // Both done or not, the timer comes back to look again, not at a deadline in the past.
        assert!(held.next.is_some_and(|at| at > secs(4600)));

        // Held for an hour, released at second 4500: 10 s later it has not locked.
        let released = |idle_after: u64| IdleFacts {
            lock_since: secs(4500),
            ..facts(3600 + idle_after)
        };
        let soon = idle_step(released(110), lock, off);
        assert!(!soon.lock, "locked {} s after the hold ended", 10);
        assert_eq!(soon.next, Some(secs(4500 + 300)));
        // A full lock_after after the release it locks.
        let due = idle_step(released(300 + 900), lock, off);
        assert!(due.lock);
        // Input after the release wins over it (the later of the two is `lock_since`).
        let typed = idle_step(
            IdleFacts {
                since: secs(4900),
                lock_since: secs(4900),
                screen_off_since: secs(4900),
                ..facts(3600 + 400)
            },
            lock,
            off,
        );
        assert!(!typed.lock);
    }

    /// The screens held on by a film or a song: they stay on however long, the lock (which
    /// nothing holds here) still comes; once the hold has ended the screens' count starts from
    /// then, and input after that wins.
    #[test]
    fn a_hold_of_the_screens_keeps_them_on_and_not_the_session_unlocked() {
        let (lock, off) = (Some(5 * MIN), Some(10 * MIN));
        let held = idle_step(
            IdleFacts {
                screen_off_held: true,
                ..facts(3600)
            },
            lock,
            off,
        );
        assert!(!held.screen_off);
        assert!(held.lock, "this hold is the screens' alone");
        assert!(held.next.is_some_and(|at| at > secs(4600)), "it looks again later");
        // Both held: neither, and the timer still comes back.
        let both = idle_step(
            IdleFacts {
                lock_held: true,
                screen_off_held: true,
                ..facts(3600)
            },
            lock,
            off,
        );
        assert_eq!((both.lock, both.screen_off), (false, false));
        assert!(both.next.is_some_and(|at| at > secs(4600)));

        // The film ended at second 4500 after an hour: the screens do not go dark 10 s later,
        // but a full screen_off_after after it ended.
        let released = |idle_after: u64| IdleFacts {
            screen_off_since: secs(4500),
            done: IdleDone {
                lock: true,
                screen_off: false,
            },
            ..facts(3600 + idle_after)
        };
        let soon = idle_step(released(110), lock, off);
        assert!(!soon.screen_off);
        assert_eq!(soon.next, Some(secs(4500 + 600)));
        assert!(idle_step(released(900 + 600), lock, off).screen_off);
    }

    /// `lock_holds`: what the flags ask for, and nothing when the lock timer is off.
    #[test]
    fn lock_holds_follow_the_flags() {
        let on = IdleConfig::default();
        assert_eq!(lock_holds(&on, false, false), IdleHolds::default());
        assert_eq!(
            lock_holds(&on, true, false),
            IdleHolds {
                fullscreen: true,
                mpris: false
            }
        );
        assert_eq!(
            lock_holds(&on, true, true).names(),
            vec!["fullscreen".to_owned(), "mpris".to_owned()]
        );
        let no_fullscreen = IdleConfig {
            lock_inhibit_fullscreen: false,
            ..on
        };
        assert_eq!(lock_holds(&no_fullscreen, true, true).names(), vec!["mpris".to_owned()]);
        let neither = IdleConfig {
            lock_inhibit_fullscreen: false,
            lock_inhibit_mpris: false,
            ..on
        };
        assert!(lock_holds(&neither, true, true).is_empty());
        let no_timer = IdleConfig { lock_after: 0, ..on };
        assert!(lock_holds(&no_timer, true, true).is_empty());
    }

    /// `screen_off_holds`: its own flags, nothing while locked or when the timer is off, and
    /// independent of the lock's flags.
    #[test]
    fn screen_off_holds_follow_their_own_flags() {
        let on = IdleConfig::default();
        assert_eq!(
            screen_off_holds(&on, true, true, false).names(),
            vec!["fullscreen".to_owned(), "mpris".to_owned()]
        );
        assert!(screen_off_holds(&on, false, false, false).is_empty());
        // Behind the lock screen nothing keeps the screens on.
        assert!(screen_off_holds(&on, true, true, true).is_empty());
        let films_only = IdleConfig {
            screen_off_inhibit_mpris: false,
            ..on
        };
        assert_eq!(
            screen_off_holds(&films_only, true, true, false).names(),
            vec!["fullscreen".to_owned()]
        );
        // The lock's flags are not the screens'.
        let lock_flags_off = IdleConfig {
            lock_inhibit_fullscreen: false,
            lock_inhibit_mpris: false,
            ..on
        };
        assert_eq!(screen_off_holds(&lock_flags_off, true, true, false).names().len(), 2);
        assert!(lock_holds(&lock_flags_off, true, true).is_empty());
        let no_timer = IdleConfig {
            screen_off_after: 0,
            ..on
        };
        assert!(screen_off_holds(&no_timer, true, true, false).is_empty());
        // And the lock's hold stands without the screens' timer.
        assert!(!lock_holds(&no_timer, true, true).is_empty());
    }
}
