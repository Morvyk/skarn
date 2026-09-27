//! The auth glue (01 §2, §6.5, §8; contract A10, A11, A16): Skarn's side of skarn-auth, for the
//! native lock screen's PAM conversation and the polkit agent's dialogs, and the sleep lock's
//! answer to the panel helper.
//!
//! * **Supervision.** skarn-auth runs whenever the panel does, started and restarted like the
//!   panel helper ([`crate::helpers`]); its exit code 2 (another build, no valid link) is final.
//!   Switching the panel off while the session is locked leaves it running until the unlock, so
//!   a lock that holds can always be opened.
//! * **The link** is the panel link's [`Link`], with `ToAuth`/`FromAuth` on it. Its callback
//!   decodes, checks the bounds and stages; [`Skarn::panel_refresh`] applies, runs the deadlines
//!   and flushes, as for the panel helper. Nothing on it is ever logged but the message's kind:
//!   passwords travel Skarn → skarn-auth only, in a [`Secret`] whose page is zeroed as soon as
//!   the message is encoded, and the encoded frames zero themselves once sent.
//! * **Unlock attempts** ([`Skarn::panel_unlock`]): each has 60 s ([`ATTEMPT_TIMEOUT`]), after
//!   which the lock screen hears [`UnlockEvent::TimedOut`] and skarn-auth `UnlockCancel`; a PAM
//!   module that still has not returned at 90 s ([`ATTEMPT_KILL`]) cannot be interrupted, so
//!   skarn-auth is killed and restarted. An attempt the process takes with it ends
//!   `ServiceRestarting`; the lock itself never depends on the process (contract A11).
//! * **Polkit requests** queue here, at most [`MAX_POLKIT`] (more are cancelled at once), and
//!   are shown one at a time, never while the session is locked: the head waits for the unlock
//!   ([`PolkitEvent::Show`]).
//! * **Whether locking may start** ([`Skarn::panel_can_lock`], A11): not when skarn-auth is
//!   missing or given up on, or said PAM is unavailable; while it (re)starts, yes.
//! * **The sleep lock** (A11): the panel helper's `SleepImminent { cookie }` reaches the UI as
//!   [`PanelEvent::SleepImminent`]; whoever handles it calls [`Skarn::panel_sleep_lock_ready`]
//!   once it locked (or decided not to), and `SleepLockReady { cookie }` goes back as soon as
//!   the session is not half-locked ([`Skarn::lock_is_shown`]), and 4 s after the event at the
//!   latest ([`SLEEP_LOCK_PATIENCE`]) whatever happened, so that logind's delay inhibitor is
//!   never held past its limit by a panel that did not answer.

#[cfg(test)]
mod tests;

use std::{
    collections::{BTreeMap, VecDeque},
    os::fd::OwnedFd,
    time::{Duration, Instant},
};

use rustix::{io::Errno, net::AddressFamily, net::SocketFlags, net::SocketType};
use skarn_panel_proto::{
    auth::{
        AuthHelperConfig, FromAuth, HelperHello, PolkitOutcome, PolkitRequest, Service, ServiceState, SkarnAuthHello,
        ToAuth, UnlockOutcome, Validate,
    },
    panel::ToHelper,
    wire::{self, WireError, WireMessage},
    BoundError, Secret, BUILD_ID,
};
use smithay::reexports::calloop::{generic::Generic, Interest, Mode, PostAction};
use tracing::{debug, error, info, trace, warn};

use super::{
    link::{Link, LinkEnd},
    PanelEvent, ProtocolError, HELLO_TIMEOUT,
};
use crate::{
    helpers::{
        self,
        process::{spawn_helper, KILL_TIMEOUT},
        AfterExit, Failure, HelperExit, HelperProcess, HelperSpec, HelperSupervisor, ProcState,
    },
    lock::PhaseKind,
    panel::stats::HelperState,
    portal::supervisor::GateWaiter,
    screenshot::config::PathEnv,
    state::Skarn,
};

/// skarn-auth (01 §3.2, §8): exit code 2 says it cannot run here, which no restart mends.
pub const AUTH_HELPER: HelperSpec = HelperSpec {
    binary: "skarn-auth",
    env_override: "SKARN_AUTH_HELPER",
    fatal_codes: &[2],
    what: "skarn-auth",
};

/// How long an unlock attempt may take before the lock screen hears it timed out and skarn-auth
/// is told to cancel it (01 §8.2: fingerprint readers wait).
pub const ATTEMPT_TIMEOUT: Duration = Duration::from_secs(60);

/// How long an attempt may go without a result before skarn-auth is killed: a PAM module that
/// hangs cannot be interrupted, and a new process can serve the next attempt.
pub const ATTEMPT_KILL: Duration = Duration::from_secs(90);

/// The most polkit requests Skarn keeps (03 §6.12: the modal manager's limit); the ninth is
/// cancelled when it arrives.
pub const MAX_POLKIT: usize = 8;

/// The longest the sleep lock holds logind's delay inhibitor after `SleepImminent`: logind's
/// own `InhibitDelayMaxUSec` is 5 s by default (01 §7.3.12, contract A11).
pub const SLEEP_LOCK_PATIENCE: Duration = Duration::from_secs(4);

/// What the lock screen is told when skarn-auth cannot take an attempt at all.
const AUTH_UNAVAILABLE: &str = "the authentication service is unavailable";

/// One unlock attempt: the number the lock screen and skarn-auth know it by.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct AttemptId(pub u64);

/// What the lock screen hears of its attempts (01 §6.5).
#[derive(Clone, Debug, PartialEq)]
pub enum UnlockEvent {
    /// PAM asks something more (a second factor): answered with
    /// [`Skarn::panel_unlock_respond`]. `echo`: the answer may be shown as typed.
    Prompt {
        attempt: AttemptId,
        echo: bool,
        text: String,
    },
    /// PAM says something: an error (`error`) or an information line.
    Info {
        attempt: AttemptId,
        error: bool,
        text: String,
    },
    /// The attempt ended. Only [`UnlockOutcome::Unlocked`] opens the lock.
    Result { attempt: AttemptId, outcome: UnlockOutcome },
    /// The attempt took longer than [`ATTEMPT_TIMEOUT`]: it is cancelled, and whatever it
    /// still says is dropped.
    TimedOut { attempt: AttemptId },
}

/// What the polkit dialog hears (01 §6.5, 03 §6.12). Requests are shown one at a time.
#[derive(Clone, Debug, PartialEq)]
pub enum PolkitEvent {
    /// Show this request now: it heads the queue and the session is unlocked. The dialog starts
    /// its conversation with [`Skarn::panel_polkit_start`].
    Show(PolkitRequest),
    /// The helper asks for an answer (`echo`: it may be shown as typed).
    Prompt { req: u64, echo: bool, text: String },
    /// The helper says something: an error or an information line.
    Info { req: u64, error: bool, text: String },
    /// A conversation ended. `Authorised` ends the request too (the next one may follow with
    /// its `Show`); after `Failed` or `Error` the dialog may start another conversation.
    Result { req: u64, outcome: PolkitOutcome },
    /// The request is over without the dialog having asked for it (polkitd or skarn-auth
    /// cancelled it, too many failed tries, skarn-auth went away): the dialog closes.
    Closed { req: u64 },
}

/// The link to the running skarn-auth, and where its handshake stands.
#[derive(Debug)]
struct AuthLink {
    link: Link,
    /// skarn-auth's `Hello`, once it came.
    hello: Option<HelperHello>,
    hello_deadline: Instant,
}

/// An attempt sent to skarn-auth whose result has not come.
#[derive(Clone, Copy, Debug)]
struct Attempt {
    id: AttemptId,
    started: Instant,
    /// Past [`ATTEMPT_TIMEOUT`]: the lock screen was told, what comes of it is dropped.
    timed_out: bool,
}

/// A sleep lock the panel helper waits for (contract A11).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct SleepLock {
    cookie: u64,
    /// `SleepLockReady` goes at this instant whatever happened.
    deadline: Instant,
    /// [`Skarn::panel_sleep_lock_ready`] was called for it.
    asked: bool,
}

/// What a test attached in place of the process (`attach_auth_for_test`).
#[cfg(test)]
#[derive(Debug, Default)]
pub(crate) struct TestAuth {
    /// A test peer stands in for skarn-auth: restarts are counted, not spawned.
    pub(crate) attached: bool,
    /// How often skarn-auth would have been started since.
    pub(crate) spawns: u32,
    /// How often it would have been killed for a hung attempt.
    pub(crate) kills: u32,
    /// A binary to start instead of the one [`helpers::find_binary`] finds.
    pub(crate) binary: Option<std::path::PathBuf>,
}

/// skarn-auth, its link, the attempts and polkit requests in flight and the sleep locks waiting
/// (01's `AuthState`), in [`super::PanelCore::auth`].
#[derive(Debug)]
pub struct AuthState {
    /// skarn-auth's process.
    pub(crate) helper: HelperSupervisor<()>,
    link: Option<AuthLink>,
    /// Messages decoded by the link's callback, applied by `panel_refresh`.
    inbox: VecDeque<FromAuth>,
    /// Each of skarn-auth's services (`Pam`, `Polkit`), as it last reported them.
    pub services: BTreeMap<Service, ServiceState>,
    attempts: Vec<Attempt>,
    last_attempt: u64,
    /// Polkit requests, oldest first; the head is the one shown when `shown` names it.
    polkit: VecDeque<PolkitRequest>,
    shown: Option<u64>,
    pub(super) sleeps: Vec<SleepLock>,
    /// The running skarn-auth is from another build: its end is final.
    cannot_run: bool,
    /// The startup gate waits for the polkit agent's registration (contract A16).
    gate_pending: bool,
    /// Restarts since the panel was switched on.
    restarts: u32,
    /// The panel was switched off while the session was locked: skarn-auth stops at the unlock.
    stop_deferred: bool,
    /// Another program is the session's polkit agent: said once.
    taken_logged: bool,
    #[cfg(test)]
    pub(crate) test: TestAuth,
}

impl Default for AuthState {
    fn default() -> Self {
        AuthState {
            helper: HelperSupervisor::new(AUTH_HELPER, false),
            link: None,
            inbox: VecDeque::new(),
            services: BTreeMap::new(),
            attempts: Vec::new(),
            last_attempt: 0,
            polkit: VecDeque::new(),
            shown: None,
            sleeps: Vec::new(),
            cannot_run: false,
            gate_pending: false,
            restarts: 0,
            stop_deferred: false,
            taken_logged: false,
            #[cfg(test)]
            test: TestAuth::default(),
        }
    }
}

impl AuthState {
    /// Whether skarn-auth's handshake is done: attempts and polkit answers can go out.
    pub fn connected(&self) -> bool {
        self.link.as_ref().is_some_and(|link| link.hello.is_some())
    }

    /// skarn-auth's process state, as `panel-stats` names it.
    pub fn helper_state(&self) -> HelperState {
        if !self.helper.enabled && !self.stop_deferred {
            return HelperState::Disabled;
        }
        if let Some(link) = &self.link {
            return match link.hello {
                Some(_) => HelperState::Running,
                None => HelperState::Starting,
            };
        }
        match &self.helper.state {
            ProcState::Idle | ProcState::Running(_) => HelperState::Starting,
            ProcState::Disabled => HelperState::Disabled,
            ProcState::Backoff { .. } => HelperState::Restarting,
            ProcState::Failed(Failure::NotInstalled) => HelperState::Missing,
            ProcState::Failed(Failure::FatalExit(2)) => HelperState::Outdated,
            ProcState::Failed(_) => HelperState::Failed,
        }
    }

    /// The polkit request the dialog shows, if one is.
    pub fn polkit_shown(&self) -> Option<&PolkitRequest> {
        let req = self.shown?;
        self.polkit.front().filter(|request| request.req == req)
    }

    /// Polkit requests waiting, the shown one included.
    pub fn polkit_pending(&self) -> usize {
        self.polkit.len()
    }

    /// Whether an attempt is in flight (sent, no result yet, not timed out).
    pub fn attempt_in_flight(&self) -> bool {
        self.attempts.iter().any(|attempt| !attempt.timed_out)
    }

    /// The earliest of the auth side's deadlines: the handshake, a stuck queue, an attempt's
    /// timeout or kill, a sleep lock's patience.
    pub(crate) fn next_deadline(&self) -> Option<Instant> {
        let link = self.link.as_ref();
        let attempts = self.attempts.iter().map(|attempt| match attempt.timed_out {
            false => attempt.started + ATTEMPT_TIMEOUT,
            true => attempt.started + ATTEMPT_KILL,
        });
        [
            link.filter(|link| link.hello.is_none()).map(|link| link.hello_deadline),
            link.and_then(|link| link.link.stuck_at()),
            attempts.min(),
            self.sleeps.iter().map(|sleep| sleep.deadline).min(),
        ]
        .into_iter()
        .flatten()
        .min()
    }

    /// The link's serial, when there is a link.
    fn link_serial(&self) -> Option<u64> {
        self.link.as_ref().map(|link| link.link.serial)
    }

    fn position(&self, req: u64) -> Option<usize> {
        self.polkit.iter().position(|request| request.req == req)
    }
}

/// What skarn-auth's status and process mean for starting a native lock (contract A11): not
/// when the binary is missing, it was given up on or its PAM is unavailable; yes while it starts
/// or restarts, the field waiting for it.
pub fn can_lock<X>(state: &ProcState<X>, pam: Option<&ServiceState>) -> bool {
    let running = match state {
        ProcState::Failed(_) | ProcState::Disabled => false,
        ProcState::Idle | ProcState::Running(_) | ProcState::Backoff { .. } => true,
    };
    running && !matches!(pam, Some(ServiceState::Unavailable { .. }))
}

/// Whether a sleep lock is answered now (contract A11): at its deadline whatever happened;
/// before, once it was asked for and the session is not half-locked (`shown`, from
/// [`Skarn::lock_is_shown`]).
pub fn sleep_lock_due(asked: bool, shown: bool, expired: bool) -> bool {
    expired || (asked && shown)
}

/// Whether the session shows only the lock, or nothing needs to be waited for, for the sleep
/// lock: unlocked (a lock was refused, or the session was never locked), or locked with `locked`
/// sent (every output presented a locked frame or is dark). While locking it does not; an
/// abandoned lock, and the native lock (S2 CMP.14: once every output presented a frame that held
/// the lock screen), do once `ready` (`lock_ready` for its generation) holds.
pub fn lock_shown(phase: PhaseKind, ready: impl FnOnce() -> bool) -> bool {
    match phase {
        PhaseKind::Unlocked | PhaseKind::Locked => true,
        PhaseKind::Locking => false,
        PhaseKind::Abandoned | PhaseKind::Internal => ready(),
    }
}

/// skarn-auth's process supervisor in the event loop's data, for its timers.
fn auth_process(state: &mut Skarn) -> &mut HelperSupervisor<()> {
    &mut state.panel.core.auth.helper
}

impl Skarn {
    // -----------------------------------------------------------------------------------------
    // Lifecycle
    // -----------------------------------------------------------------------------------------

    /// Starts skarn-auth with the panel (from [`Skarn::start_panel`]), making the startup gate
    /// wait for its polkit agent (contract A16).
    pub(crate) fn panel_auth_start(&mut self) {
        let auth = &mut self.panel.core.auth;
        auth.helper.enabled = true;
        auth.gate_pending = true;
        self.portal.gate.wait_for(GateWaiter::AuthAgent);
        self.spawn_auth();
    }

    /// `[general] panel` changed after the start (from [`Skarn::set_panel_enabled`]). Switched
    /// off while the session is locked, skarn-auth keeps running until the unlock: the lock
    /// that holds must stay openable.
    pub(crate) fn panel_auth_set_enabled(&mut self, enabled: bool) {
        let locked = self.is_locked();
        let auth = &mut self.panel.core.auth;
        if enabled {
            auth.stop_deferred = false;
            if auth.helper.enabled {
                return;
            }
            auth.helper.enabled = true;
            auth.helper.policy.reset();
            auth.restarts = 0;
            if matches!(auth.helper.state, ProcState::Running(_)) || auth.link.is_some() {
                return;
            }
            self.spawn_auth();
            return;
        }
        if locked {
            if auth.helper.enabled {
                info!("[general] panel = false: skarn-auth keeps running until the session is unlocked");
                auth.stop_deferred = true;
            }
            auth.helper.enabled = false;
            return;
        }
        auth.helper.enabled = false;
        self.panel_auth_stop();
    }

    /// Stops skarn-auth (SIGTERM, SIGKILL 2 s later): what it had in flight ends.
    fn panel_auth_stop(&mut self) {
        info!("stopping skarn-auth");
        self.auth_link_down();
        let auth = &mut self.panel.core.auth;
        auth.stop_deferred = false;
        auth.cannot_run = false;
        auth.helper.stop(&self.handle, auth_process);
        auth.sleeps.clear();
        #[cfg(test)]
        {
            auth.test.attached = false;
        }
        self.panel.core.dirty = true;
        self.panel_auth_gate_reported();
    }

    /// Compositor exit: SIGTERM to skarn-auth, without waiting.
    pub(crate) fn panel_auth_terminate(&self) {
        self.panel.core.auth.helper.terminate_all();
    }

    /// The `[lock]` and `[panel]` keys skarn-auth is built from changed: the running one hears
    /// them (`polkit_agent` applies at its next start); a new one gets them in its `Hello`.
    pub(crate) fn panel_auth_config_changed(&mut self, config: &AuthHelperConfig) {
        if let Err(err) = config.validate() {
            warn!("skarn-auth keeps its configuration: [lock] {err}");
            return;
        }
        if self.panel.core.auth.connected() {
            self.auth_queue(ToAuth::Config(config.clone()));
        }
    }

    /// skarn-auth's side of `on_lock_changed`: it hears the lock state, a polkit request waiting
    /// for the unlock is shown, the sleep locks are looked at again, and a stop deferred to the
    /// unlock happens.
    pub(crate) fn panel_auth_lock_changed(&mut self, locked: bool) {
        if self.panel.core.auth.connected() {
            self.auth_queue(ToAuth::LockState { locked });
        }
        if !locked {
            if self.panel.core.auth.stop_deferred {
                self.panel_auth_stop();
                return;
            }
            self.auth_polkit_show();
        }
        self.panel_sleep_lock_check();
    }

    /// The config skarn-auth gets in its `Hello`.
    fn auth_hello(&self) -> Result<SkarnAuthHello, BoundError> {
        let config = self.config.panel.auth_config(&self.config.lock, &PathEnv::current());
        config.validate()?;
        Ok(SkarnAuthHello {
            build: BUILD_ID,
            skarn_pid: std::process::id(),
            config,
            locked: self.is_locked(),
        })
    }

    /// Starts skarn-auth over a fresh socket pair and writes its `Hello`; a failure goes through
    /// the policy like an exit.
    fn spawn_auth(&mut self) {
        #[cfg(test)]
        if self.panel.core.auth.test.attached {
            self.panel.core.auth.test.spawns += 1;
            self.panel.core.auth.helper.state = ProcState::Idle;
            return;
        }
        #[cfg(test)]
        let binary = self
            .panel
            .core
            .auth
            .test
            .binary
            .clone()
            .or_else(|| self.panel.core.auth.helper.binary());
        #[cfg(not(test))]
        let binary = self.panel.core.auth.helper.binary();
        let Some(binary) = binary else {
            warn!(
                "{} was found neither through {}, next to skarn nor in {}: the native lock and the polkit agent are \
                 unavailable (from a source tree, start Skarn with `cargo run`, or build it with `cargo build \
                 --workspace`)",
                AUTH_HELPER.binary,
                AUTH_HELPER.env_override,
                helpers::LIBEXECDIR
            );
            self.auth_failed(Failure::NotInstalled);
            return;
        };
        let hello = match self.auth_hello() {
            Ok(hello) => hello,
            Err(err) => {
                error!("cannot start skarn-auth: its configuration breaks a bound: {err}");
                self.auth_failed(Failure::FatalExit(2));
                return;
            }
        };
        let pair = rustix::net::socketpair(AddressFamily::UNIX, SocketType::SEQPACKET, SocketFlags::CLOEXEC, None);
        let (ours, theirs) = match pair {
            Ok(pair) => pair,
            Err(err) => {
                warn!("cannot make skarn-auth's link: {err}");
                self.auth_ended(HelperExit::NotStarted);
                return;
            }
        };
        let serial = self.panel.core.auth.helper.next_serial();
        let env = self.child_env();
        let mut child = match spawn_helper(&binary, theirs, &env) {
            Ok(child) => child,
            Err(err) => {
                warn!(binary = %binary.display(), "cannot start skarn-auth: {err}");
                self.auth_ended(HelperExit::NotStarted);
                return;
            }
        };
        let pidfd = match helpers::watch_exit(&self.handle, &child, move |state: &mut Skarn| state.auth_exited(serial))
        {
            Ok(pidfd) => pidfd,
            Err(err) => {
                warn!("cannot watch skarn-auth: {err}");
                let _ = child.kill();
                let _ = child.wait();
                self.auth_ended(HelperExit::NotStarted);
                return;
            }
        };
        info!(pid = child.id(), binary = %binary.display(), "skarn-auth started");
        self.panel.core.auth.helper.state =
            ProcState::Running(HelperProcess::new(&AUTH_HELPER, serial, child, pidfd, ()));
        self.auth_open_link(ours, serial, hello);
    }

    /// Registers `socket` as skarn-auth's link and writes the `Hello` at once; skarn-auth has
    /// [`HELLO_TIMEOUT`] to answer.
    fn auth_open_link(&mut self, socket: OwnedFd, serial: u64, hello: SkarnAuthHello) {
        let mut link = match Link::new(socket, serial) {
            Ok(link) => link,
            Err(err) => {
                warn!("cannot use skarn-auth's link: {err}");
                self.auth_end_link(serial, false);
                return;
            }
        };
        let source = Generic::new(link.fd(), Interest::READ, Mode::Level);
        match self
            .handle
            .insert_source(source, move |_, _, state| Ok(state.auth_link_readable(serial)))
        {
            Ok(token) => link.read_token = Some(token),
            Err(err) => {
                warn!("cannot watch skarn-auth's link: {}", err.error);
                self.auth_end_link(serial, false);
                return;
            }
        }
        let now = self.panel.core.clock.now();
        self.panel.core.auth.link = Some(AuthLink {
            link,
            hello: None,
            hello_deadline: now + HELLO_TIMEOUT,
        });
        self.auth_queue(ToAuth::Hello(hello));
        self.auth_flush(false);
    }

    /// A test's peer takes skarn-auth's place on `link` (01 §13.2, contract A12): the panel is
    /// switched on, skarn-auth's `Hello` is written at once, and from then on the glue treats the
    /// peer as skarn-auth, except that a restart or a kill only counts ([`TestAuth`]) until the
    /// test attaches the next peer.
    #[cfg(test)]
    pub(crate) fn attach_auth_for_test(&mut self, link: OwnedFd) {
        self.auth_link_down();
        self.panel.enabled = true;
        self.panel.core.started = true;
        let auth = &mut self.panel.core.auth;
        auth.helper.enabled = true;
        auth.test.attached = true;
        // A pending restart is this attach.
        if let ProcState::Backoff { timer } = std::mem::replace(&mut auth.helper.state, ProcState::Idle) {
            self.handle.remove(timer);
        }
        let hello = self.auth_hello().expect("the test's config makes a valid hello");
        let serial = self.panel.core.auth.helper.next_serial();
        self.auth_open_link(link, serial, hello);
    }

    // -----------------------------------------------------------------------------------------
    // The process's end
    // -----------------------------------------------------------------------------------------

    /// The pidfd reports that the process with `serial` exited.
    fn auth_exited(&mut self, serial: u64) {
        let auth = &mut self.panel.core.auth;
        if let Some(process) = auth.helper.take_stopping(serial) {
            let (exit, ()) = process.reap(&self.handle);
            info!(%exit, "skarn-auth stopped");
            return;
        }
        let Some(process) = auth.helper.take_running(serial) else {
            return;
        };
        let uptime = process.started.elapsed();
        let pid = process.child.id();
        let (exit, ()) = process.reap(&self.handle);
        if self.panel.core.auth.link_serial() == Some(serial) {
            self.auth_link_down();
        }
        let exit = match std::mem::take(&mut self.panel.core.auth.cannot_run) {
            true => HelperExit::Code(2),
            false => exit,
        };
        warn!(pid, %exit, ?uptime, "skarn-auth exited");
        self.auth_ended(exit);
    }

    /// skarn-auth ended (or never started): restart it after the policy's delay, or give up.
    fn auth_ended(&mut self, exit: HelperExit) {
        if !self.panel.core.auth.helper.enabled && !self.panel.core.auth.stop_deferred {
            self.panel.core.auth.helper.state = ProcState::Disabled;
            return;
        }
        let after = self
            .panel
            .core
            .auth
            .helper
            .after_exit(&self.handle, exit, |state: &mut Skarn| state.auth_backoff_over());
        match after {
            AfterExit::Backoff(delay) => info!("restarting skarn-auth in {delay:?}"),
            AfterExit::RestartNow => {
                self.panel.core.auth.restarts += 1;
                self.spawn_auth();
            }
            AfterExit::Failed(failure) => self.auth_failed(failure),
        }
    }

    /// The restart delay is over.
    fn auth_backoff_over(&mut self) {
        if self.panel.core.auth.helper.is_backing_off() {
            self.panel.core.auth.restarts += 1;
            self.spawn_auth();
        }
    }

    /// Gives up on skarn-auth until the panel is switched off and on: locking is refused from
    /// now on (contract A11); a lock that holds stays held.
    fn auth_failed(&mut self, failure: Failure) {
        match failure {
            Failure::NotInstalled => {}
            Failure::FatalExit(code) => {
                error!("skarn-auth cannot run in this session (exit code {code}); not restarting it")
            }
            Failure::TooManyRestarts => error!(
                "skarn-auth ended again after {} restarts within {} s; giving up on it until [general] panel is \
                 switched off and on",
                helpers::RestartPolicy::MAX_RESTARTS,
                helpers::RestartPolicy::WINDOW.as_secs()
            ),
        }
        self.panel.core.auth.helper.state = ProcState::Failed(failure);
        self.panel.core.auth.stop_deferred = false;
        self.panel.core.dirty = true;
        self.panel_auth_gate_reported();
    }

    /// The link of `serial` is over: it goes now, and the process follows, told to stop if it
    /// has not exited already. `cannot_run`: from another build, never restarted.
    fn auth_end_link(&mut self, serial: u64, cannot_run: bool) {
        if self.panel.core.auth.link_serial() == Some(serial) {
            self.auth_link_down();
        }
        let auth = &mut self.panel.core.auth;
        #[cfg(test)]
        if auth.test.attached {
            auth.helper.state = ProcState::Idle;
            let exit = HelperExit::Code(if cannot_run { 2 } else { 1 });
            self.auth_ended(exit);
            return;
        }
        if let Some(process) = auth.helper.running_mut().filter(|process| process.serial == serial) {
            auth.cannot_run |= cannot_run;
            debug!(
                pid = process.child.id(),
                "stopping skarn-auth; SIGKILL in {KILL_TIMEOUT:?}"
            );
            process.terminate(&self.handle, auth_process);
        }
    }

    /// An attempt has had no result for [`ATTEMPT_KILL`]: skarn-auth is stuck in PAM, which
    /// cannot be interrupted. SIGKILL at once; the policy restarts it.
    fn auth_kill(&mut self) {
        let Some(serial) = self.panel.core.auth.link_serial() else {
            return;
        };
        warn!(
            "an unlock attempt had no result for {} s; killing skarn-auth",
            ATTEMPT_KILL.as_secs()
        );
        self.auth_link_down();
        let auth = &mut self.panel.core.auth;
        #[cfg(test)]
        if auth.test.attached {
            auth.test.kills += 1;
            auth.helper.state = ProcState::Idle;
            self.auth_ended(HelperExit::Signal(9));
            return;
        }
        if auth
            .helper
            .running_mut()
            .is_some_and(|process| process.serial == serial)
        {
            auth.helper.kill(serial);
        }
    }

    /// The link is gone: its sources go, attempts in flight end `ServiceRestarting` (the lock
    /// stays), the polkit dialog closes (polkitd times its requests out itself), and the
    /// services' states are forgotten until the next process reports them.
    fn auth_link_down(&mut self) {
        let core = &mut self.panel.core;
        let auth = &mut core.auth;
        let Some(mut link) = auth.link.take() else {
            return;
        };
        link.link.remove_sources(&self.handle, true);
        auth.inbox.clear();
        auth.services.clear();
        let attempts = std::mem::take(&mut auth.attempts);
        let shown = auth.shown.take();
        auth.polkit.clear();
        for attempt in attempts.into_iter().filter(|attempt| !attempt.timed_out) {
            core.push_event(PanelEvent::Unlock(UnlockEvent::Result {
                attempt: attempt.id,
                outcome: UnlockOutcome::ServiceRestarting,
            }));
        }
        if let Some(req) = shown {
            core.push_event(PanelEvent::Polkit(PolkitEvent::Closed { req }));
        }
        core.dirty = true;
    }

    /// The startup gate's `AuthAgent` waiter reports, once.
    fn panel_auth_gate_reported(&mut self) {
        if std::mem::take(&mut self.panel.core.auth.gate_pending) {
            self.startup_gate_ready(GateWaiter::AuthAgent);
        }
    }

    /// A broken rule of 01 §4.5: logged with its kind, never the content.
    fn auth_protocol_error(&mut self, serial: u64, err: ProtocolError) {
        warn!(kind = err.kind(), "skarn-auth broke the protocol: {err}; restarting it");
        let cannot_run = matches!(err, ProtocolError::BuildMismatch { .. });
        self.auth_end_link(serial, cannot_run);
    }

    // -----------------------------------------------------------------------------------------
    // The link's sources
    // -----------------------------------------------------------------------------------------

    /// The link of `serial` is readable: reads within the budget, decodes, checks the bounds and
    /// stages; `panel_refresh` applies.
    fn auth_link_readable(&mut self, serial: u64) -> PostAction {
        let core = &mut self.panel.core;
        let Some(link) = core.auth.link.as_mut().filter(|link| link.link.serial == serial) else {
            return PostAction::Remove;
        };
        let read = link.link.read();
        if !read.messages.is_empty() {
            core.dirty = true;
        }
        let mut broken = None;
        for message in read.messages {
            match wire::decode_message::<FromAuth>(message) {
                Ok((message, _fds)) => {
                    trace!(kind = message.kind(), "from skarn-auth");
                    match message.validate() {
                        Ok(()) => core.auth.inbox.push_back(message),
                        Err(error) => {
                            broken = Some(ProtocolError::Bound {
                                kind: message.kind(),
                                error,
                            });
                            break;
                        }
                    }
                }
                Err(err) => {
                    broken = Some(ProtocolError::Wire(err));
                    break;
                }
            }
        }
        let end = match (broken, read.end) {
            (Some(err), _) => Some(Err(err)),
            (None, Some(LinkEnd::Closed)) => Some(Ok(())),
            (None, Some(LinkEnd::Wire(err))) => Some(Err(ProtocolError::Wire(err))),
            (None, None) => None,
        };
        let Some(end) = end else {
            return PostAction::Continue;
        };
        // This source removes itself.
        if let Some(link) = self.panel.core.auth.link.as_mut() {
            link.link.read_token = None;
        }
        match end {
            Ok(()) => {
                info!("skarn-auth closed its link");
                self.auth_end_link(serial, false);
            }
            Err(err) => self.auth_protocol_error(serial, err),
        }
        PostAction::Remove
    }

    /// Sends what is queued as far as the socket takes it, watching for writability while
    /// something is left. `from_source`: called by the write source.
    pub(crate) fn auth_flush(&mut self, from_source: bool) -> PostAction {
        let now = self.panel.core.clock.now();
        let Some(link) = self.panel.core.auth.link.as_mut() else {
            return PostAction::Remove;
        };
        let serial = link.link.serial;
        match link.link.flush(now) {
            Ok(_) => {
                let queued = link.link.has_queued();
                if from_source {
                    if queued {
                        return PostAction::Continue;
                    }
                    link.link.write_token = None;
                    return PostAction::Remove;
                }
                match (queued, link.link.write_token) {
                    (true, None) => {
                        let source = Generic::new(link.link.write_fd(), Interest::WRITE, Mode::Level);
                        match self
                            .handle
                            .insert_source(source, move |_, _, state| Ok(state.auth_link_writable(serial)))
                        {
                            Ok(token) => {
                                if let Some(link) = self.panel.core.auth.link.as_mut() {
                                    link.link.write_token = Some(token);
                                }
                            }
                            Err(err) => warn!("cannot wait for skarn-auth's link: {}", err.error),
                        }
                    }
                    (false, Some(token)) => {
                        link.link.write_token = None;
                        self.handle.remove(token);
                    }
                    _ => {}
                }
                PostAction::Continue
            }
            Err(errno) => {
                if from_source {
                    link.link.write_token = None;
                }
                match errno {
                    Errno::PIPE | Errno::CONNRESET => {
                        info!("skarn-auth closed its link");
                        self.auth_end_link(serial, false);
                    }
                    errno => self.auth_protocol_error(serial, ProtocolError::Wire(WireError::Io(errno))),
                }
                PostAction::Remove
            }
        }
    }

    /// The link of `serial` can take more.
    fn auth_link_writable(&mut self, serial: u64) -> PostAction {
        if self.panel.core.auth.link_serial() != Some(serial) {
            return PostAction::Remove;
        }
        self.auth_flush(true)
    }

    /// Queues `msg` for skarn-auth; `panel_refresh` sends it. The message, and the secret in it,
    /// is dropped here once encoded (its page zeroed); the frames zero themselves once sent.
    /// Whether it was queued: not without a link, nor when it breaks a bound.
    fn auth_queue(&mut self, msg: ToAuth) -> bool {
        let now = self.panel.core.clock.now();
        let Some(link) = self.panel.core.auth.link.as_mut() else {
            return false;
        };
        if let Err(err) = msg.validate() {
            warn!(
                kind = msg.kind(),
                "not sent to skarn-auth: it breaks a bound ({})",
                err.what()
            );
            return false;
        }
        trace!(kind = msg.kind(), "to skarn-auth");
        let serial = link.link.serial;
        let queued = link.link.queue(&msg, Vec::new(), now);
        drop(msg);
        match queued {
            Ok(()) => {
                self.panel.core.dirty = true;
                true
            }
            Err(err) => {
                self.auth_protocol_error(serial, ProtocolError::Queue(err));
                false
            }
        }
    }

    // -----------------------------------------------------------------------------------------
    // The per-turn step (from `panel_refresh`)
    // -----------------------------------------------------------------------------------------

    /// Applies what skarn-auth sent, in order.
    pub(crate) fn panel_auth_apply(&mut self) {
        while let Some(message) = self.panel.core.auth.inbox.pop_front() {
            if let Err(err) = self.auth_apply_message(message) {
                if let Some(serial) = self.panel.core.auth.link_serial() {
                    self.auth_protocol_error(serial, err);
                }
                break;
            }
        }
    }

    /// The auth side's deadlines: the handshake, a queue skarn-auth does not take, attempts past
    /// their timeout or their kill, sleep locks past their patience.
    pub(crate) fn panel_auth_deadlines(&mut self, now: Instant) {
        let auth = &self.panel.core.auth;
        let overdue = auth.link.as_ref().and_then(|link| {
            if link.hello.is_none() && now >= link.hello_deadline {
                Some(ProtocolError::NoHello)
            } else if link.link.stuck_at().is_some_and(|at| now >= at) {
                Some(ProtocolError::Stuck)
            } else {
                None
            }
        });
        if let (Some(err), Some(serial)) = (overdue, auth.link_serial()) {
            self.auth_protocol_error(serial, err);
        }

        let mut timed_out = Vec::new();
        for attempt in &mut self.panel.core.auth.attempts {
            if !attempt.timed_out && now >= attempt.started + ATTEMPT_TIMEOUT {
                attempt.timed_out = true;
                timed_out.push(attempt.id);
            }
        }
        for attempt in timed_out {
            info!(
                "an unlock attempt had no result within {} s; cancelling it",
                ATTEMPT_TIMEOUT.as_secs()
            );
            self.panel
                .core
                .push_event(PanelEvent::Unlock(UnlockEvent::TimedOut { attempt }));
            self.auth_queue(ToAuth::UnlockCancel { attempt: attempt.0 });
        }
        let hung = self
            .panel
            .core
            .auth
            .attempts
            .iter()
            .any(|attempt| now >= attempt.started + ATTEMPT_KILL);
        if hung {
            self.auth_kill();
        }

        if !self.panel.core.auth.sleeps.is_empty() {
            self.panel_sleep_lock_check();
        }
    }

    /// Applies one message from skarn-auth.
    fn auth_apply_message(&mut self, message: FromAuth) -> Result<(), ProtocolError> {
        let core = &mut self.panel.core;
        let Some(link) = core.auth.link.as_mut() else {
            return Ok(());
        };
        if link.hello.is_none() {
            let FromAuth::Hello(hello) = message else {
                return Err(ProtocolError::BeforeHello(message.kind()));
            };
            if hello.build != BUILD_ID {
                return Err(ProtocolError::BuildMismatch { theirs: hello.build });
            }
            info!(pid = hello.pid, version = hello.version, "skarn-auth connected");
            link.hello = Some(hello);
            core.news = true;
            return Ok(());
        }
        match message {
            FromAuth::Hello(_) => return Err(ProtocolError::SecondHello),
            FromAuth::Status { service, state } => self.auth_status(service, state),
            FromAuth::UnlockPrompt { attempt, echo, text } => {
                let attempt = AttemptId(attempt);
                if self.auth_attempt_open(attempt) {
                    self.panel
                        .core
                        .push_event(PanelEvent::Unlock(UnlockEvent::Prompt { attempt, echo, text }));
                }
            }
            FromAuth::UnlockInfo { attempt, error, text } => {
                let attempt = AttemptId(attempt);
                if self.auth_attempt_open(attempt) {
                    self.panel
                        .core
                        .push_event(PanelEvent::Unlock(UnlockEvent::Info { attempt, error, text }));
                }
            }
            FromAuth::UnlockResult { attempt, outcome } => {
                let attempt = AttemptId(attempt);
                let auth = &mut self.panel.core.auth;
                match auth.attempts.iter().position(|open| open.id == attempt) {
                    Some(at) if !auth.attempts[at].timed_out => {
                        auth.attempts.remove(at);
                        self.panel
                            .core
                            .push_event(PanelEvent::Unlock(UnlockEvent::Result { attempt, outcome }));
                    }
                    Some(at) => {
                        auth.attempts.remove(at);
                        debug!(attempt = attempt.0, "the result of a timed-out attempt; dropped");
                    }
                    None => debug!(attempt = attempt.0, "the result of an unknown attempt; dropped"),
                }
            }
            FromAuth::PolkitBegin(request) => self.auth_polkit_begin(request),
            FromAuth::PolkitPrompt { req, echo, text } => {
                if self.panel.core.auth.position(req).is_some() {
                    self.panel
                        .core
                        .push_event(PanelEvent::Polkit(PolkitEvent::Prompt { req, echo, text }));
                }
            }
            FromAuth::PolkitInfo { req, error, text } => {
                if self.panel.core.auth.position(req).is_some() {
                    self.panel
                        .core
                        .push_event(PanelEvent::Polkit(PolkitEvent::Info { req, error, text }));
                }
            }
            FromAuth::PolkitResult { req, outcome } => {
                let auth = &mut self.panel.core.auth;
                let Some(at) = auth.position(req) else {
                    return Ok(());
                };
                let ends = outcome == PolkitOutcome::Authorised;
                if ends {
                    auth.polkit.remove(at);
                    if auth.shown == Some(req) {
                        auth.shown = None;
                    }
                }
                self.panel
                    .core
                    .push_event(PanelEvent::Polkit(PolkitEvent::Result { req, outcome }));
                if ends {
                    self.auth_polkit_show();
                }
            }
            FromAuth::PolkitCancelled { req } => {
                let auth = &mut self.panel.core.auth;
                if let Some(at) = auth.position(req) {
                    auth.polkit.remove(at);
                    if auth.shown == Some(req) {
                        auth.shown = None;
                        self.panel
                            .core
                            .push_event(PanelEvent::Polkit(PolkitEvent::Closed { req }));
                    }
                    self.auth_polkit_show();
                }
            }
        }
        Ok(())
    }

    /// Whether `attempt` is in flight and not timed out: what skarn-auth says of it reaches the
    /// lock screen.
    fn auth_attempt_open(&self, attempt: AttemptId) -> bool {
        self.panel
            .core
            .auth
            .attempts
            .iter()
            .any(|open| open.id == attempt && !open.timed_out)
    }

    /// A service of skarn-auth reported its state: the startup gate hears of the polkit agent,
    /// the UI of a change (its "Handled by another program" line).
    fn auth_status(&mut self, service: Service, state: ServiceState) {
        let auth = &mut self.panel.core.auth;
        if auth.services.get(&service) == Some(&state) {
            return;
        }
        match (&service, &state) {
            (Service::Pam, ServiceState::Unavailable { detail, .. }) => {
                warn!("skarn-auth cannot check passwords ({detail}): locking is refused until it can")
            }
            (Service::Polkit, ServiceState::Taken { .. }) if !auth.taken_logged => {
                auth.taken_logged = true;
                warn!("another program is the session's polkit agent: Skarn's polkit dialogs stay off")
            }
            _ => debug!(?service, ?state, "skarn-auth service"),
        }
        auth.services.insert(service, state.clone());
        self.panel.core.news = true;
        self.on_panel_service_changed(service, &state);
        if service == Service::Polkit && !matches!(state, ServiceState::Starting) {
            self.panel_auth_gate_reported();
        }
    }

    /// polkitd asks the agent: the request queues, and is shown when it heads the queue and
    /// the session is unlocked. Past [`MAX_POLKIT`] it is cancelled.
    fn auth_polkit_begin(&mut self, request: PolkitRequest) {
        let auth = &mut self.panel.core.auth;
        if auth.position(request.req).is_some() {
            debug!(req = request.req, "a polkit request that is queued already");
            return;
        }
        if auth.polkit.len() >= MAX_POLKIT {
            warn!(
                req = request.req,
                "{MAX_POLKIT} polkit requests wait already; cancelling {}", request.action_id
            );
            self.auth_queue(ToAuth::PolkitCancel { req: request.req });
            return;
        }
        auth.polkit.push_back(request);
        self.auth_polkit_show();
    }

    /// Shows the head of the polkit queue when nothing is shown and the session is unlocked.
    fn auth_polkit_show(&mut self) {
        if self.is_locked() {
            return;
        }
        let auth = &mut self.panel.core.auth;
        if auth.shown.is_some() {
            return;
        }
        let Some(request) = auth.polkit.front().cloned() else {
            return;
        };
        auth.shown = Some(request.req);
        self.panel
            .core
            .push_event(PanelEvent::Polkit(PolkitEvent::Show(request)));
    }

    // -----------------------------------------------------------------------------------------
    // For the lock screen and the polkit dialog (01 §2.6)
    // -----------------------------------------------------------------------------------------

    /// Sends `secret` to PAM as a new unlock attempt; its prompts and its result come back as
    /// [`PanelEvent::Unlock`]. The secret is gone (its page zeroed) when this returns. Without a
    /// connected skarn-auth the attempt ends at once: `ServiceRestarting` while it (re)starts,
    /// an error when it is given up on.
    pub fn panel_unlock(&mut self, secret: Secret) -> AttemptId {
        let auth = &mut self.panel.core.auth;
        auth.last_attempt += 1;
        let attempt = AttemptId(auth.last_attempt);
        let outcome = if !self.panel.enabled && !auth.stop_deferred {
            Some(UnlockOutcome::Error(AUTH_UNAVAILABLE.into()))
        } else if !auth.connected() {
            Some(match auth.helper.state {
                ProcState::Failed(_) | ProcState::Disabled => UnlockOutcome::Error(AUTH_UNAVAILABLE.into()),
                _ => UnlockOutcome::ServiceRestarting,
            })
        } else {
            None
        };
        if let Some(outcome) = outcome {
            drop(secret);
            self.panel
                .core
                .push_event(PanelEvent::Unlock(UnlockEvent::Result { attempt, outcome }));
            self.panel.core.dirty = true;
            return attempt;
        }
        let now = self.panel.core.clock.now();
        if self.auth_queue(ToAuth::UnlockTry {
            attempt: attempt.0,
            secret,
        }) {
            self.panel.core.auth.attempts.push(Attempt {
                id: attempt,
                started: now,
                timed_out: false,
            });
        } else {
            // Not sent: a newline or NUL no password holds, or the link just broke.
            let outcome = match self.panel.core.auth.connected() {
                true => UnlockOutcome::Wrong,
                false => UnlockOutcome::ServiceRestarting,
            };
            self.panel
                .core
                .push_event(PanelEvent::Unlock(UnlockEvent::Result { attempt, outcome }));
        }
        self.panel.core.dirty = true;
        attempt
    }

    /// Answers PAM's further prompt of `attempt` ([`UnlockEvent::Prompt`]). Dropped (the
    /// secret zeroed) when the attempt is over.
    pub fn panel_unlock_respond(&mut self, attempt: AttemptId, secret: Secret) {
        if !self.auth_attempt_open(attempt) {
            debug!(attempt = attempt.0, "an answer for an attempt that is over; dropped");
            return;
        }
        self.auth_queue(ToAuth::UnlockRespond {
            attempt: attempt.0,
            secret,
        });
    }

    /// Cancels `attempt` (Esc on a second prompt): its result still comes, as a failure.
    pub fn panel_unlock_cancel(&mut self, attempt: AttemptId) {
        if self.auth_attempt_open(attempt) {
            self.auth_queue(ToAuth::UnlockCancel { attempt: attempt.0 });
        }
    }

    /// The polkit request the dialog shows, if one is.
    pub fn panel_polkit_current(&self) -> Option<&PolkitRequest> {
        self.panel.core.auth.polkit_shown()
    }

    /// Starts a conversation for request `req` as its identity number `identity` (the first
    /// when the dialog opens, another chosen in its dropdown, or again after a failure).
    pub fn panel_polkit_start(&mut self, req: u64, identity: u32) {
        if self.panel.core.auth.position(req).is_some() {
            self.auth_queue(ToAuth::PolkitStart { req, identity });
        }
    }

    /// Answers the conversation's prompt of request `req`. Dropped (the secret zeroed) when the
    /// request is over.
    pub fn panel_polkit_respond(&mut self, req: u64, secret: Secret) {
        if self.panel.core.auth.position(req).is_none() {
            debug!(req, "an answer for a polkit request that is over; dropped");
            return;
        }
        self.auth_queue(ToAuth::PolkitRespond { req, secret });
    }

    /// The dialog cancelled request `req` (Esc, Cancel): it goes at once, and the next one is
    /// shown.
    pub fn panel_polkit_cancel(&mut self, req: u64) {
        let auth = &mut self.panel.core.auth;
        let Some(at) = auth.position(req) else {
            return;
        };
        auth.polkit.remove(at);
        if auth.shown == Some(req) {
            auth.shown = None;
        }
        self.auth_queue(ToAuth::PolkitCancel { req });
        self.auth_polkit_show();
    }

    /// Whether a native lock may start now (contract A11): skarn-auth can unlock it, or will
    /// once it is back. False with the panel off, when skarn-auth's binary is missing, when it
    /// was given up on, and when it reported PAM unavailable; true while it starts, runs or waits
    /// to restart.
    pub fn panel_can_lock(&self) -> bool {
        let auth = &self.panel.core.auth;
        (self.panel.enabled || auth.stop_deferred) && can_lock(&auth.helper.state, auth.services.get(&Service::Pam))
    }

    /// The panel helper said the machine is about to sleep (`SleepImminent`, from the batch that
    /// carried it): the event goes to the UI, and `SleepLockReady` goes back within
    /// [`SLEEP_LOCK_PATIENCE`] whatever the UI does.
    pub(crate) fn panel_sleep_imminent(&mut self, cookie: u64) {
        let core = &mut self.panel.core;
        let deadline = core.clock.now() + SLEEP_LOCK_PATIENCE;
        info!(cookie, "the machine is about to sleep");
        core.auth.sleeps.retain(|sleep| sleep.cookie != cookie);
        core.auth.sleeps.push(SleepLock {
            cookie,
            deadline,
            asked: false,
        });
        core.push_event(PanelEvent::SleepImminent { cookie });
        core.dirty = true;
    }

    /// Whoever handled [`PanelEvent::SleepImminent`] locked the session (or refused to, and it
    /// stays unlocked): `SleepLockReady { cookie }` goes to the panel helper as soon as the
    /// session is not half-locked, at once when it is unlocked, else once every output presented
    /// a locked frame or is dark ([`Skarn::lock_is_shown`]).
    pub fn panel_sleep_lock_ready(&mut self, cookie: u64) {
        let Some(sleep) = self
            .panel
            .core
            .auth
            .sleeps
            .iter_mut()
            .find(|sleep| sleep.cookie == cookie)
        else {
            debug!(cookie, "a sleep lock that was answered already");
            return;
        };
        sleep.asked = true;
        self.panel_sleep_lock_check();
    }

    /// Answers the sleep locks that are due: on a presented locked frame (`lock_check`), an
    /// output going dark, a lock change, the patience's end.
    pub(crate) fn panel_sleep_lock_check(&mut self) {
        if self.panel.core.auth.sleeps.is_empty() {
            return;
        }
        let now = self.panel.core.clock.now();
        let shown = self.lock_is_shown();
        let sleeps = std::mem::take(&mut self.panel.core.auth.sleeps);
        let (due, waiting): (Vec<SleepLock>, Vec<SleepLock>) = sleeps
            .into_iter()
            .partition(|sleep| sleep_lock_due(sleep.asked, shown, now >= sleep.deadline));
        self.panel.core.auth.sleeps = waiting;
        for sleep in due {
            match (sleep.asked, shown) {
                (true, true) => info!(cookie = sleep.cookie, "ready to sleep"),
                _ => warn!(
                    cookie = sleep.cookie,
                    asked = sleep.asked,
                    "the lock was not shown within {} s of the sleep notice; letting the machine sleep",
                    SLEEP_LOCK_PATIENCE.as_secs()
                ),
            }
            self.panel_queue(ToHelper::SleepLockReady { cookie: sleep.cookie });
        }
    }

    /// Whether the session shows the lock (or has none to wait for), for the sleep lock: see
    /// [`lock_shown`].
    pub fn lock_is_shown(&self) -> bool {
        lock_shown(self.lock.phase(), || self.lock_ready_now())
    }

    /// skarn-auth's state for `panel-stats`.
    pub fn panel_auth_status(&self) -> AuthStatus {
        let auth = &self.panel.core.auth;
        AuthStatus {
            state: auth.helper_state(),
            pid: match &auth.helper.state {
                ProcState::Running(process) => Some(process.child.id()),
                _ => None,
            },
            restarts: auth.restarts,
            version: auth
                .link
                .as_ref()
                .and_then(|link| link.hello.as_ref())
                .map(|hello| hello.version.clone()),
            services: auth.services.clone(),
        }
    }
}

/// skarn-auth in [`super::PanelStatus`].
#[derive(Clone, Debug, Default, PartialEq)]
pub struct AuthStatus {
    pub state: HelperState,
    /// The running skarn-auth's pid.
    pub pid: Option<u32>,
    /// Restarts since the panel was switched on.
    pub restarts: u32,
    /// Its version, from its `Hello`.
    pub version: Option<String>,
    pub services: BTreeMap<Service, ServiceState>,
}
