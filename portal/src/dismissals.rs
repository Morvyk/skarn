//! The applications whose user dismissed one of their consent dialogs lately, which are not
//! asked again for a while.
//!
//! Skarn's screencast picker, shortcuts dialog, screenshot picker and colour picker are
//! system-modal, and Skarn shows the next dialog as soon as one ends: an application that
//! answers every dismissal by asking again (another ScreenCast Start, another BindShortcuts or
//! ConfigureShortcuts, another Screenshot or PickColor) would leave the user nothing but VT
//! switching and the exit binding. So once the user dismissed a dialog of an application, its
//! calls that would show that kind of dialog again are cancelled (response 1) without asking for
//! a while: [`DISMISSAL_COOLDOWN`] at first, twice that for each dismissal that follows soon, up
//! to [`MAX_DISMISSAL_COOLDOWN`], time enough to close the application. An answer through the
//! dialog (a share, Allow, Save, a screenshot or a pixel chosen) forgets the application's
//! dismissals. Each kind of dialog keeps its own [`Dismissals`]: dismissing a screencast picker
//! holds back screencast pickers only.

use std::collections::HashMap;
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use crate::dbus::{request, session};

/// How long an application's calls that would ask are cancelled without asking after its user
/// dismissed its dialog, the first time: long enough to close the application, short enough
/// that a user who changed their mind is hardly held up.
pub const DISMISSAL_COOLDOWN: Duration = Duration::from_secs(3);

/// The longest the cooldown grows when the dismissals go on.
pub const MAX_DISMISSAL_COOLDOWN: Duration = Duration::from_secs(60);

/// A dismissal this soon after the previous cooldown ended is a repeat, and doubles the
/// cooldown; a later one starts again from the first.
const REPEAT_WINDOW: Duration = Duration::from_secs(60);

/// The applications whose user dismissed their dialog lately, by [`requester`]; their calls
/// that would ask are cancelled until their cooldown ends (see the module documentation).
#[derive(Debug)]
pub struct Dismissals {
    /// The first cooldown; zero never refuses.
    first: Duration,
    recent: Mutex<HashMap<String, Dismissal>>,
}

/// An application's last dismissal.
#[derive(Clone, Copy, Debug)]
struct Dismissal {
    /// When its calls may ask again.
    until: Instant,
    /// How long the cooldown is, which the next repeat doubles.
    cooldown: Duration,
    /// A cancelled call said so at info level already: an application that keeps asking would
    /// flood the log.
    told: bool,
}

/// A call that is not to ask: how much longer the cooldown lasts, and whether it is the first
/// refused since the dismissal.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Refusal {
    pub left: Duration,
    pub first: bool,
}

impl Dismissals {
    /// No dismissals yet; the first one refuses for `first`.
    pub fn new(first: Duration) -> Self {
        Dismissals {
            first,
            recent: Mutex::new(HashMap::new()),
        }
    }

    fn lock(&self) -> MutexGuard<'_, HashMap<String, Dismissal>> {
        // Nothing panics while it is held; should it, the map is still whole.
        self.recent.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Whether a call of `requester` that would ask is refused at `now`, its cooldown not over.
    pub fn refused(&self, requester: &str, now: Instant) -> Option<Refusal> {
        let mut recent = self.lock();
        let dismissal = recent.get_mut(requester).filter(|dismissal| now < dismissal.until)?;
        let first = !dismissal.told;
        dismissal.told = true;
        Some(Refusal {
            left: dismissal.until - now,
            first,
        })
    }

    /// The user dismissed a dialog of `requester` at `now`: its cooldown starts, twice the last
    /// one when that ended less than [`REPEAT_WINDOW`] ago. Dismissals too old to matter go.
    pub fn dismissed(&self, requester: &str, now: Instant) {
        if self.first.is_zero() {
            return;
        }
        let mut recent = self.lock();
        recent.retain(|_, dismissal| now < dismissal.until + REPEAT_WINDOW);
        let cooldown = match recent.get(requester) {
            Some(last) => (last.cooldown * 2).min(MAX_DISMISSAL_COOLDOWN.max(self.first)),
            None => self.first,
        };
        let dismissal = Dismissal {
            until: now + cooldown,
            cooldown,
            told: false,
        };
        recent.insert(requester.to_owned(), dismissal);
    }

    /// The user answered a dialog of `requester` (shared, allowed): its next dismissal is a
    /// first again.
    pub fn accepted(&self, requester: &str) {
        self.lock().remove(requester);
    }
}

/// Whose dismissals count together: an application by its id, which a sandboxed one cannot
/// change; a host application, which has none, by its connection to the bus, as the path of its
/// session or of its request (`path`) names it, so that dismissing one host application's
/// dialog holds back no other. A host application could reconnect and be asked at once, but it
/// is not confined anyway.
pub fn requester(app_id: &str, path: &str) -> String {
    if !app_id.is_empty() {
        return app_id.to_owned();
    }
    session::application_of(path)
        .or_else(|| request::application_of(path))
        .map_or_else(String::new, |name| name.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    const APP: &str = "com.obsproject.Studio";
    const SECOND: Duration = Duration::from_secs(1);

    /// A dismissal refuses the application's calls for the first cooldown, and no other
    /// application's; the first call refused says so, the next ones do not.
    #[test]
    fn a_dismissal_holds_back_the_applications_dialogs_for_a_while() {
        let dismissals = Dismissals::new(3 * SECOND);
        let start = Instant::now();
        assert_eq!(dismissals.refused(APP, start), None);
        dismissals.dismissed(APP, start);
        assert_eq!(
            dismissals.refused(APP, start + SECOND),
            Some(Refusal {
                left: 2 * SECOND,
                first: true
            })
        );
        assert_eq!(
            dismissals.refused(APP, start + 2 * SECOND),
            Some(Refusal {
                left: SECOND,
                first: false
            })
        );
        assert_eq!(dismissals.refused(APP, start + 3 * SECOND), None);
        assert_eq!(dismissals.refused("org.example.Other", start + SECOND), None);
    }

    /// Each dismissal soon after the last cooldown doubles it, up to the most; after a quiet
    /// [`REPEAT_WINDOW`] the first cooldown applies again.
    #[test]
    fn dismissals_that_go_on_hold_back_longer() {
        let dismissals = Dismissals::new(3 * SECOND);
        let mut now = Instant::now();
        let mut cooldowns = Vec::new();
        for _ in 0..8 {
            dismissals.dismissed(APP, now);
            let left = dismissals.refused(APP, now).unwrap().left;
            cooldowns.push(left.as_secs());
            // The dialog comes back when the cooldown ends, and the user takes a while.
            now += left + 10 * SECOND;
        }
        assert_eq!(cooldowns, [3, 6, 12, 24, 48, 60, 60, 60]);
        // Dismissed at the very end of the window: still a repeat.
        now += REPEAT_WINDOW - 10 * SECOND - Duration::from_millis(1);
        dismissals.dismissed(APP, now);
        assert_eq!(dismissals.refused(APP, now).unwrap().left, MAX_DISMISSAL_COOLDOWN);
        now += MAX_DISMISSAL_COOLDOWN + REPEAT_WINDOW;
        dismissals.dismissed(APP, now);
        assert_eq!(dismissals.refused(APP, now).unwrap().left, 3 * SECOND);
    }

    /// An answer through the dialog forgets the application's dismissals: the next is a first.
    #[test]
    fn an_answer_forgets_the_dismissals() {
        let dismissals = Dismissals::new(3 * SECOND);
        let start = Instant::now();
        dismissals.dismissed(APP, start);
        dismissals.dismissed(APP, start + 4 * SECOND);
        assert_eq!(dismissals.refused(APP, start + 4 * SECOND).unwrap().left, 6 * SECOND);
        dismissals.accepted(APP);
        assert_eq!(dismissals.refused(APP, start + 5 * SECOND), None);
        dismissals.dismissed(APP, start + 11 * SECOND);
        assert_eq!(dismissals.refused(APP, start + 11 * SECOND).unwrap().left, 3 * SECOND);
    }

    /// Without a cooldown nothing is held back; and dismissals too old to double the next are
    /// not kept.
    #[test]
    fn dismissals_are_kept_only_while_they_matter() {
        let never = Dismissals::new(Duration::ZERO);
        let start = Instant::now();
        never.dismissed(APP, start);
        assert_eq!(never.refused(APP, start), None);
        assert!(never.lock().is_empty());

        let dismissals = Dismissals::new(3 * SECOND);
        dismissals.dismissed(APP, start);
        dismissals.dismissed("org.example.Other", start + 3 * SECOND + REPEAT_WINDOW);
        assert_eq!(dismissals.lock().keys().collect::<Vec<_>>(), ["org.example.Other"]);
    }

    /// Applications are told apart by their ids, host applications by their connections, which
    /// the paths of their sessions and requests name.
    #[test]
    fn dismissals_count_per_application() {
        let session = |sender: &str| format!("/org/freedesktop/portal/desktop/session/{sender}/t1");
        let request = |sender: &str| format!("/org/freedesktop/portal/desktop/request/{sender}/t1");
        assert_eq!(requester(APP, &session("1_42")), APP);
        // Whatever connection a sandboxed one comes back on.
        assert_eq!(requester(APP, &session("1_43")), APP);
        assert_eq!(requester(APP, &request("1_43")), APP);
        assert_eq!(requester("", &session("1_42")), ":1.42");
        assert_eq!(requester("", &session("1_43")), ":1.43");
        assert_eq!(requester("", &request("1_42")), ":1.42");
        assert_eq!(requester("", &request("1_44")), ":1.44");
        assert_eq!(requester("", "/elsewhere"), "");
    }
}
