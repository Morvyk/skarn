//! The compositor's own standing with the scheduler (`[general] priority`).
//!
//! A compositor has a deadline every refresh: when its main thread wakes (input, the frame's
//! layout, the renderer's commands, the page flip) it must get a CPU at once, or every window on
//! the screen is a frame late however idle the GPU is. Two things stood in the way:
//!
//! * Skarn ran at whatever niceness the program that started it had, and a display manager is
//!   often pushed down: CachyOS's ananicy rules put greetd at niceness 16, so the whole session
//!   ran below every ordinary program and a compiler on all cores was enough to drop frames.
//! * What Skarn starts inherits from Skarn, so every application without a rule of its own was
//!   down there with it.
//!
//! So the session sets its main thread's standing itself, when it starts and before the renderer
//! and its threads exist:
//!
//! * `"realtime"` (the default): `SCHED_RR` at the lowest real-time priority, which is what KWin,
//!   sway and Hyprland take, with niceness [`NICE`] beneath it for when real time is refused.
//!   A real-time thread runs before every ordinary one, at any load.
//! * `"high"`: niceness [`NICE`] and ordinary scheduling.
//! * `"inherit"`: nothing is touched.
//!
//! What holds for both:
//!
//! * **Only the main thread.** It gets `SCHED_RESET_ON_FORK` with its policy, which makes the
//!   kernel start every thread and every program it creates with the defaults (ordinary
//!   scheduling, niceness 0) instead of a copy of its own: nothing Skarn starts is real-time
//!   because of Skarn, and nothing is held back by what Skarn was started with. The threads
//!   that exist already (the log's) are set to niceness 0 as well; the workers that give
//!   themselves a lower priority (`ui::kit::raster`, the screenshot's) still do.
//! * **As far as the system allows, and never an error.** Real time needs `RLIMIT_RTPRIO` of 1
//!   or more, niceness -10 needs `RLIMIT_NICE` of 30 or more, and `CAP_SYS_NICE` gives both. On
//!   Arch and CachyOS the `realtime-privileges` package grants the limits to the group
//!   `realtime`. What is refused is said once in the log ([`shortfall`]), and Skarn takes what
//!   it can: real time without the niceness, the niceness without real time, or neither.
//! * **The lowest real-time priority.** PipeWire's and the kernel's own real-time threads rank
//!   above it, so sound never waits for the compositor. A main thread that hangs keeps one CPU
//!   busy and no more: the kernel leaves ordinary threads their share of every CPU.
//! * **Only the real session.** Headless Skarn, the command-line modes and the tests never call
//!   [`start`], and [`reload`] does nothing without it.
//!
//! A reload applies a changed key to the main thread at once ([`reload`]); the threads and the
//! programs that exist keep what they started with, so the whole of it is there at the next start.

use std::{
    io,
    sync::{Mutex, PoisonError},
};

use rustix::process::{getpriority_process, getrlimit, setpriority_process, Pid, Resource};
use serde::{Deserialize, Serialize};
use tracing::{debug, info, warn};

/// `[general] priority`: the standing Skarn's main thread asks for (see the module
/// documentation).
#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Priority {
    /// `SCHED_RR` at the lowest real-time priority, over niceness [`NICE`].
    #[default]
    Realtime,
    /// Niceness [`NICE`], ordinary scheduling.
    High,
    /// What the program that started Skarn had.
    Inherit,
}

impl Priority {
    /// The config spelling.
    pub fn as_str(self) -> &'static str {
        match self {
            Priority::Realtime => "realtime",
            Priority::High => "high",
            Priority::Inherit => "inherit",
        }
    }
}

/// The niceness the main thread asks for: well above ordinary programs, and within what
/// `realtime-privileges` grants (-11).
pub const NICE: i32 = -10;

/// A thread's standing with the scheduler.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Standing {
    /// Its real-time priority (`SCHED_RR` or `SCHED_FIFO`); `None` under an ordinary policy.
    pub realtime: Option<i32>,
    /// Its niceness, which is what counts when it is not real-time.
    pub nice: i32,
    /// Whether what it creates starts with the defaults (`SCHED_RESET_ON_FORK`).
    pub reset_on_fork: bool,
}

impl Standing {
    /// Whether a thread or a program this one creates starts at niceness 0 with ordinary
    /// scheduling, whatever this one has (sched(7): the flag resets a real-time policy and a
    /// negative niceness, and nothing else).
    pub fn children_start_fresh(self) -> bool {
        self.reset_on_fork && (self.realtime.is_some() || self.nice < 0)
    }
}

/// What the process may take without `CAP_SYS_NICE`: the soft limits (`None`: unlimited).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Limits {
    /// `RLIMIT_NICE`.
    pub nice: Option<u64>,
    /// `RLIMIT_RTPRIO`.
    pub rtprio: Option<u64>,
}

impl Limits {
    fn current() -> Limits {
        Limits { nice: getrlimit(Resource::Nice).current, rtprio: getrlimit(Resource::Rtprio).current }
    }

    /// The lowest niceness the limit allows (setpriority(2): `20 - RLIMIT_NICE`).
    pub fn nice_floor(self) -> i32 {
        20 - self.nice.map_or(40, |limit| limit.min(40)) as i32
    }
}

/// The session's main thread: what [`start`] found and what was last asked for.
#[derive(Debug)]
struct Session {
    tid: libc::pid_t,
    /// The niceness it started with, which `"inherit"` gives back.
    inherited_nice: i32,
    applied: Priority,
}

/// `None` until [`start`], and for good in everything but the real session.
static SESSION: Mutex<Option<Session>> = Mutex::new(None);

/// Sets the standing of the calling thread, which must be the session's main thread, to what
/// `[general] priority` asks for, and brings the threads that exist up to niceness 0. Once, at
/// startup, before the renderer makes its threads (see the module documentation).
pub(crate) fn start(wanted: Priority) {
    let inherited = standing();
    if inherited.realtime.is_some() {
        // Started under `chrt`: somebody chose this, and with a priority of their own.
        info!(?inherited, "started with a real-time policy: [general] priority leaves it alone");
        return;
    }
    let limits = Limits::current();
    let lifted = if wanted == Priority::Inherit { 0 } else { lift_other_threads(limits) };
    let now = apply(wanted, inherited.nice, limits);
    // SAFETY: gettid has no preconditions.
    let tid = unsafe { libc::gettid() };
    *SESSION.lock().unwrap_or_else(PoisonError::into_inner) =
        Some(Session { tid, inherited_nice: inherited.nice, applied: wanted });
    report(wanted, inherited.nice, now, limits, lifted);
}

/// Applies a changed `[general] priority` to the main thread (a reload). Nothing when the key
/// is what was last applied, and nothing at all where [`start`] never ran.
pub(crate) fn reload(wanted: Priority) {
    let mut session = SESSION.lock().unwrap_or_else(PoisonError::into_inner);
    let Some(session) = session.as_mut() else {
        return;
    };
    if session.applied == wanted {
        return;
    }
    // SAFETY: gettid has no preconditions.
    if unsafe { libc::gettid() } != session.tid {
        debug!("[general] priority changed off the main thread: applied at the next start");
        return;
    }
    session.applied = wanted;
    let limits = Limits::current();
    let now = apply(wanted, session.inherited_nice, limits);
    report(wanted, session.inherited_nice, now, limits, 0);
}

/// One line for what the main thread has now, and one for what was refused.
fn report(wanted: Priority, inherited_nice: i32, now: Standing, limits: Limits, lifted: usize) {
    info!(
        priority = wanted.as_str(),
        realtime = ?now.realtime,
        nice = now.nice,
        inherited_nice,
        children_start_fresh = now.children_start_fresh(),
        threads_lifted = lifted,
        "the main thread's scheduling is set"
    );
    if let Some(shortfall) = shortfall(wanted, now, limits) {
        warn!("{shortfall}");
    }
}

/// What `wanted` asked for and the system refused, in words for the log; `None` when all of it
/// was given.
pub fn shortfall(wanted: Priority, now: Standing, limits: Limits) -> Option<String> {
    if wanted == Priority::Inherit || (wanted == Priority::Realtime && now.realtime.is_some()) {
        return None;
    }
    let mut refused = Vec::new();
    if wanted == Priority::Realtime {
        refused.push(match limits.rtprio {
            Some(0) => "real-time scheduling was refused (RLIMIT_RTPRIO is 0, 1 is needed)".to_owned(),
            // The limit allows it and the kernel does not: real-time group scheduling, for a
            // cgroup that was given no real-time budget.
            limit => format!(
                "real-time scheduling was refused although RLIMIT_RTPRIO is {} (a cgroup without a real-time budget?)",
                limit_text(limit)
            ),
        });
    }
    if now.nice > NICE {
        refused.push(format!(
            "niceness {NICE} was refused (RLIMIT_NICE is {}, {} is needed)",
            limit_text(limits.nice),
            20 - NICE
        ));
    }
    if refused.is_empty() {
        return None;
    }
    // A niceness above 0 is one the kernel hands on, whatever the flag says.
    let inherit = if now.nice > 0 { ", and so does every program Skarn starts" } else { "" };
    Some(format!(
        "[general] priority = \"{}\": {}. The main thread runs at niceness {}{inherit}. The group `realtime` \
         (realtime-privileges) or CAP_SYS_NICE grants it: see \"The compositor's priority\" in docs/GUIDE.md",
        wanted.as_str(),
        refused.join(" and "),
        now.nice,
    ))
}

fn limit_text(limit: Option<u64>) -> String {
    limit.map_or_else(|| "unlimited".to_owned(), |limit| limit.to_string())
}

/// Gives the calling thread what `wanted` asks for, as far as the system allows, and returns
/// what it has afterwards. `inherited_nice` is the niceness it started with; it must not have
/// started real-time ([`start`] sees to that).
fn apply(wanted: Priority, inherited_nice: i32, limits: Limits) -> Standing {
    let before = standing();
    match wanted {
        Priority::Inherit => {
            // What an earlier call took is given back. SCHED_RESET_ON_FORK stays where it was
            // set (only CAP_SYS_NICE may clear it) and means nothing to a thread that is neither
            // real-time nor below niceness 0.
            if before.realtime.is_some() {
                ordinary(before.reset_on_fork);
            }
            if before.nice < inherited_nice {
                if let Err(err) = setpriority_process(None, inherited_nice) {
                    debug!("cannot go back to niceness {inherited_nice}: {err}");
                }
            }
        }
        Priority::High | Priority::Realtime => {
            // The niceness first: it is kept beneath a real-time policy, and is what the thread
            // falls back on when real time is refused or given up later.
            lower_nice(None, before.nice, NICE, limits);
            let realtime = wanted == Priority::Realtime && real_time().is_ok();
            if !realtime {
                // Also what leaves real time on a change from "realtime" to "high".
                ordinary(true);
            }
        }
    }
    standing()
}

/// Lowers the niceness of thread `who` (`None`: the calling thread) from `current` towards
/// `wanted`: to `wanted` when the process may (`CAP_SYS_NICE`, or the limit reaches it), else as
/// far as `RLIMIT_NICE` goes. Never raises it. Returns the niceness it has afterwards.
fn lower_nice(who: Option<Pid>, current: i32, wanted: i32, limits: Limits) -> i32 {
    if wanted >= current {
        return current;
    }
    if setpriority_process(who, wanted).is_ok() {
        return wanted;
    }
    let bounded = wanted.max(limits.nice_floor());
    if bounded < current && setpriority_process(who, bounded).is_ok() {
        return bounded;
    }
    current
}

/// Sets every other thread of the process whose niceness is above 0 to 0 (as far as
/// [`lower_nice`] may), and returns how many moved. At startup these are the threads made
/// before the config was read (the log's), which inherited what Skarn was started with.
fn lift_other_threads(limits: Limits) -> usize {
    // SAFETY: gettid has no preconditions.
    let own = unsafe { libc::gettid() };
    let Ok(tasks) = std::fs::read_dir("/proc/self/task") else {
        return 0;
    };
    tasks
        .flatten()
        .filter_map(|task| task.file_name().to_str()?.parse::<libc::pid_t>().ok())
        .filter(|tid| *tid != own)
        .filter_map(Pid::from_raw)
        .filter(|tid| {
            // A thread that has gone since the listing has no niceness to read.
            let Ok(nice) = getpriority_process(Some(*tid)) else {
                return false;
            };
            lower_nice(Some(*tid), nice, 0, limits) < nice
        })
        .count()
}

/// The calling thread's standing.
fn standing() -> Standing {
    // SAFETY: plain integers; 0 is the calling thread.
    let raw = unsafe { libc::sched_getscheduler(0) };
    let (policy, reset_on_fork) = if raw < 0 {
        (libc::SCHED_OTHER, false)
    } else {
        (raw & !libc::SCHED_RESET_ON_FORK, raw & libc::SCHED_RESET_ON_FORK != 0)
    };
    let realtime = matches!(policy, libc::SCHED_RR | libc::SCHED_FIFO).then(|| {
        // SAFETY: a zeroed sched_param is valid (integers only) and outlives the call.
        let mut param: libc::sched_param = unsafe { std::mem::zeroed() };
        // SAFETY: as above; 0 is the calling thread.
        unsafe { libc::sched_getparam(0, &mut param) };
        param.sched_priority
    });
    Standing { realtime, nice: getpriority_process(None).unwrap_or(0), reset_on_fork }
}

/// `SCHED_RR` at the lowest real-time priority for the calling thread, with
/// `SCHED_RESET_ON_FORK`. `EPERM` where neither `RLIMIT_RTPRIO` nor `CAP_SYS_NICE` allows it,
/// and on kernels with real-time group scheduling for a cgroup without a real-time budget.
fn real_time() -> io::Result<()> {
    // SAFETY: plain integers.
    let lowest = unsafe { libc::sched_get_priority_min(libc::SCHED_RR) };
    set_scheduler(libc::SCHED_RR | libc::SCHED_RESET_ON_FORK, lowest.max(1))
}

/// Ordinary scheduling for the calling thread, with `SCHED_RESET_ON_FORK` when `reset_on_fork`.
/// Its niceness is kept (sched_setscheduler(2)). Always permitted, so a failure is only logged.
fn ordinary(reset_on_fork: bool) {
    let flag = if reset_on_fork { libc::SCHED_RESET_ON_FORK } else { 0 };
    if let Err(err) = set_scheduler(libc::SCHED_OTHER | flag, 0) {
        debug!("cannot set the main thread's scheduling policy: {err}");
    }
}

fn set_scheduler(policy: libc::c_int, priority: libc::c_int) -> io::Result<()> {
    // SAFETY: a zeroed sched_param is valid (integers only).
    let mut param: libc::sched_param = unsafe { std::mem::zeroed() };
    param.sched_priority = priority;
    // SAFETY: `param` outlives the call; 0 is the calling thread.
    if unsafe { libc::sched_setscheduler(0, policy, &param) } == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{parse, Config};

    const NO_LIMITS: Limits = Limits { nice: Some(0), rtprio: Some(0) };

    /// The scheduling policy and the niceness of a program started by the calling thread, from
    /// its own `/proc/self/stat` (proc(5): fields 41 and 19; the name, field 2, may hold spaces).
    fn child() -> (i32, i32) {
        let out = std::process::Command::new("cat").arg("/proc/self/stat").output().unwrap();
        let stat = String::from_utf8(out.stdout).unwrap();
        let fields: Vec<&str> = stat.rsplit_once(") ").unwrap().1.split_whitespace().collect();
        (fields[41 - 3].parse().unwrap(), fields[19 - 3].parse().unwrap())
    }

    #[test]
    fn the_default_is_real_time_and_the_key_takes_three_words() {
        assert_eq!(Config::default().general.priority, Priority::Realtime);
        assert_eq!(parse("[general]\n").unwrap().general.priority, Priority::Realtime);
        for priority in [Priority::Realtime, Priority::High, Priority::Inherit] {
            let text = format!("[general]\npriority = \"{}\"\n", priority.as_str());
            assert_eq!(parse(&text).unwrap().general.priority, priority);
            assert_eq!(serde_json::to_value(priority).unwrap(), priority.as_str());
        }
        assert!(parse("[general]\npriority = \"low\"\n").is_err());
        assert!(parse("[general]\npriority = true\n").is_err());
    }

    #[test]
    fn the_nice_limit_is_a_ceiling_counted_down_from_twenty() {
        let floor = |nice| Limits { nice, rtprio: Some(0) }.nice_floor();
        // No limit granted: nothing below 20, which is nothing at all.
        assert_eq!(floor(Some(0)), 20);
        assert_eq!(floor(Some(20)), 0);
        // realtime-privileges: `@realtime - nice -11`, which PAM stores as 31.
        assert_eq!(floor(Some(31)), -11);
        assert_eq!(floor(Some(40)), -20);
        assert_eq!(floor(Some(u64::MAX)), -20);
        assert_eq!(floor(None), -20);
    }

    #[test]
    fn what_was_refused_is_said_with_the_limit_that_refused_it() {
        let ordinary = |nice| Standing { realtime: None, nice, reset_on_fork: true };
        let real_time = Standing { realtime: Some(1), nice: 16, reset_on_fork: true };
        let granted = Limits { nice: Some(31), rtprio: Some(98) };

        // All of it given, or nothing asked for.
        assert_eq!(shortfall(Priority::Realtime, real_time, NO_LIMITS), None);
        assert_eq!(shortfall(Priority::High, ordinary(NICE), granted), None);
        assert_eq!(shortfall(Priority::Inherit, ordinary(16), NO_LIMITS), None);

        // Real time refused, the niceness given: programs start fresh all the same.
        let text = shortfall(Priority::Realtime, ordinary(NICE), Limits { rtprio: Some(0), ..granted }).unwrap();
        assert!(text.contains("real-time scheduling was refused (RLIMIT_RTPRIO is 0, 1 is needed)"), "{text}");
        assert!(text.contains("runs at niceness -10."), "{text}");
        assert!(!text.contains("niceness -10 was refused"), "{text}");
        assert!(!text.contains("every program"), "{text}");

        // Nothing given, under a display manager at niceness 16: the applications are there too.
        let text = shortfall(Priority::Realtime, ordinary(16), NO_LIMITS).unwrap();
        assert!(text.contains("real-time scheduling was refused"), "{text}");
        assert!(text.contains("and niceness -10 was refused (RLIMIT_NICE is 0, 30 is needed)"), "{text}");
        assert!(text.contains("runs at niceness 16, and so does every program Skarn starts"), "{text}");
        assert!(text.contains("docs/GUIDE.md"), "{text}");

        // "high" never mentions real time, and a limit that stops short is named.
        let text = shortfall(Priority::High, ordinary(0), Limits { nice: Some(20), rtprio: Some(0) }).unwrap();
        assert!(text.starts_with("[general] priority = \"high\": niceness -10 was refused (RLIMIT_NICE is 20"));
        assert!(!text.contains("real-time"), "{text}");
        assert!(!text.contains("every program"), "{text}");
    }

    #[test]
    fn children_start_fresh_only_from_a_thread_the_flag_does_something_for() {
        let standing = |realtime, nice, reset_on_fork| Standing { realtime, nice, reset_on_fork };
        assert!(standing(Some(1), 16, true).children_start_fresh());
        assert!(standing(None, -10, true).children_start_fresh());
        // The kernel resets a real-time policy and a negative niceness, never a positive one.
        assert!(!standing(None, 16, true).children_start_fresh());
        assert!(!standing(None, 0, true).children_start_fresh());
        assert!(!standing(Some(1), -10, false).children_start_fresh());
    }

    /// The real calls, on a thread of its own (a standing is a thread's): whatever this machine
    /// grants, a program and a thread the thread starts get what [`Standing::children_start_fresh`]
    /// says, `"high"` leaves real time and `"inherit"` gives everything back.
    #[test]
    fn a_thread_takes_what_the_system_grants_and_its_children_start_fresh() {
        std::thread::spawn(|| {
            let limits = Limits::current();
            let inherited = standing();
            assert_eq!(inherited.realtime, None, "the tests are not run under chrt");
            assert_eq!(apply(Priority::Inherit, inherited.nice, limits), inherited);
            assert_eq!(child(), (libc::SCHED_OTHER, inherited.nice));

            let now = apply(Priority::Realtime, inherited.nice, limits);
            assert!(now.reset_on_fork);
            assert!(now.nice <= inherited.nice);
            if limits.nice_floor() <= NICE {
                assert_eq!(now.nice, NICE.min(inherited.nice));
            }
            // The lowest real-time priority, or none: refused without the limit, and with it
            // where the cgroup has no real-time budget (CONFIG_RT_GROUP_SCHED).
            assert!(matches!(now.realtime, None | Some(1)), "{now:?}");
            assert_eq!(shortfall(Priority::Realtime, now, limits).is_none(), now.realtime.is_some());

            // The niceness something started by a thread of this standing has.
            let handed_on = |parent: Standing| if parent.children_start_fresh() { 0 } else { parent.nice };
            assert_eq!(child(), (libc::SCHED_OTHER, handed_on(now)));
            let thread = std::thread::spawn(standing).join().unwrap();
            assert_eq!(thread, Standing { realtime: None, nice: handed_on(now), reset_on_fork: false });

            let high = apply(Priority::High, inherited.nice, limits);
            assert_eq!(high, Standing { realtime: None, nice: now.nice, reset_on_fork: true });
            assert_eq!(child(), (libc::SCHED_OTHER, handed_on(high)));

            // The flag stays (only CAP_SYS_NICE clears it), so a thread that was below 0 from
            // the start hands on 0 from now on.
            let back = apply(Priority::Inherit, inherited.nice, limits);
            assert_eq!(back, Standing { realtime: None, nice: inherited.nice, reset_on_fork: true });
            assert_eq!(child(), (libc::SCHED_OTHER, handed_on(back)));
        })
        .join()
        .unwrap();
    }

    #[test]
    fn a_reload_does_nothing_where_the_session_never_started() {
        let before = standing();
        reload(Priority::High);
        reload(Priority::Realtime);
        assert_eq!(standing(), before);
        assert!(SESSION.lock().unwrap().is_none());
    }
}
