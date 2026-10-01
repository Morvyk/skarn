//! The `skarn-auth-pam` thread and the lock screen's attempts (01 §8.2, contract A10).
//!
//! PAM blocks (a password hash, a fingerprint reader, a module that hangs), so it runs on a
//! thread of its own, one attempt at a time; the runtime keeps serving the link meanwhile. The
//! thread gets [`Job`]s in order and answers with `FromAuth` messages:
//!
//! * `Try { attempt, secret }`: the stack is chosen afresh ([`service::choose`]), then
//!   `pam_authenticate` and `pam_acct_mgmt`. The password answers the **first** hidden prompt;
//!   every further prompt goes to Skarn as `UnlockPrompt` and waits for `UnlockRespond` (or
//!   `UnlockCancel`, which fails the conversation); PAM's messages become `UnlockInfo`. Success
//!   (`PAM_NEW_AUTHTOK_REQD` from the account step counts, with an info line) is
//!   `UnlockResult::Unlocked`, then `pam_setcred(PAM_REFRESH_CRED)` and `pam_end`.
//! * A `Try` arriving while an attempt waits for an answer supersedes it: the waiting attempt's
//!   conversation fails and it ends with `Error("cancelled")`, then the new one runs.
//! * `Configure`: a new config (at the start and after each reload): the stack is chosen and
//!   probed (`pam_start` and `pam_end`, no authentication), and `Status { Pam, .. }` says whether
//!   unlocking can work. The status is sent again whenever an attempt finds it changed.
//!
//! skarn-auth keeps no timer: Skarn gives an attempt 60 s and kills skarn-auth at 90 s, since a
//! module stuck inside PAM cannot be interrupted.

use std::collections::VecDeque;
use std::ffi::{CStr, CString};
use std::path::PathBuf;
use std::sync::mpsc;

use skarn_panel_proto::Secret;
use skarn_panel_proto::auth::{AuthHelperConfig, FromAuth, Service, ServiceState, UnlockOutcome};
use skarn_panel_proto::common::{Unavailable, bounds};
use tokio::sync::mpsc::UnboundedSender;
use tracing::{debug, info, warn};

use crate::pam::{self, Conversation, Pam};
use crate::service::{self, Lookup, Stack, Unusable};

/// What the thread is asked to do, in the order Skarn asked.
pub enum Job {
    Configure(AuthHelperConfig),
    Try { attempt: u64, secret: Secret },
    Respond { attempt: u64, secret: Secret },
    Cancel { attempt: u64 },
}

impl Job {
    fn name(&self) -> &'static str {
        match self {
            Job::Configure(_) => "configure",
            Job::Try { .. } => "try",
            Job::Respond { .. } => "respond",
            Job::Cancel { .. } => "cancel",
        }
    }
}

/// The handle of the `skarn-auth-pam` thread. The thread ends when this is dropped (and its
/// current attempt has ended).
pub struct PamThread {
    jobs: mpsc::Sender<Job>,
}

impl PamThread {
    /// Starts the thread; its answers go to `events`. `user` is the PAM user (`None`: unknown,
    /// and every attempt fails).
    pub fn start(user: Option<CString>, events: UnboundedSender<FromAuth>) -> std::io::Result<PamThread> {
        let (jobs, rx) = mpsc::channel();
        std::thread::Builder::new()
            .name("skarn-auth-pam".into())
            .spawn(move || Worker::new(user, events, rx).run())?;
        Ok(PamThread { jobs })
    }

    /// Queues a job. A thread that has gone (it never ends on its own) drops it.
    pub fn send(&self, job: Job) {
        let _ = self.jobs.send(job);
    }
}

/// The thread's state.
struct Worker {
    user: Option<CString>,
    events: UnboundedSender<FromAuth>,
    jobs: mpsc::Receiver<Job>,
    /// Jobs taken off the channel while an attempt waited for an answer, to run next.
    deferred: VecDeque<Job>,
    config: Option<AuthHelperConfig>,
    /// The last `Status` sent.
    status: Option<ServiceState>,
    /// The running binary, for the development-tree fallback.
    exe: Option<PathBuf>,
    uid: u32,
    /// The file of the last fallback logged, so that the line comes once, not per attempt.
    fallback_logged: Option<PathBuf>,
}

impl Worker {
    fn new(user: Option<CString>, events: UnboundedSender<FromAuth>, jobs: mpsc::Receiver<Job>) -> Self {
        let exe = std::env::current_exe()
            .ok()
            .and_then(|exe| std::fs::canonicalize(exe).ok());
        Worker {
            user,
            events,
            jobs,
            deferred: VecDeque::new(),
            config: None,
            status: None,
            exe,
            uid: rustix::process::getuid().as_raw(),
            fallback_logged: None,
        }
    }

    fn run(mut self) {
        loop {
            let job = match self.deferred.pop_front() {
                Some(job) => job,
                None => match self.jobs.recv() {
                    Ok(job) => job,
                    Err(_) => return,
                },
            };
            match job {
                Job::Configure(config) => {
                    self.config = Some(config);
                    self.probe();
                }
                Job::Try { attempt, secret } => {
                    let outcome = self.attempt(attempt, secret);
                    self.send(FromAuth::UnlockResult { attempt, outcome });
                }
                // An answer or a cancel for an attempt that has already ended.
                job @ (Job::Respond { .. } | Job::Cancel { .. }) => debug!("{} for no waiting attempt", job.name()),
            }
        }
    }

    fn send(&self, msg: FromAuth) {
        let _ = self.events.send(msg);
    }

    /// Sends `Status { Pam, state }` when it differs from the last one (`force`: always).
    fn set_status(&mut self, state: ServiceState, force: bool) {
        if force || self.status.as_ref() != Some(&state) {
            match &state {
                ServiceState::Ready => debug!("PAM ready"),
                ServiceState::Unavailable { detail, .. } => warn!("unlocking is unavailable: {detail}"),
                _ => {}
            }
            self.status = Some(state.clone());
            self.send(FromAuth::Status {
                service: Service::Pam,
                state,
            });
        }
    }

    fn unavailable(&mut self, why: Unusable, force: bool) {
        self.set_status(
            ServiceState::Unavailable {
                reason: why.reason,
                detail: clip(why.detail),
            },
            force,
        );
    }

    /// The stack for the current config, logging the development-tree fallback once.
    fn stack(&mut self) -> Result<Stack, Unusable> {
        let Some(config) = &self.config else {
            return Err(Unusable {
                reason: Unavailable::Failed,
                detail: "no configuration yet".into(),
            });
        };
        let system: Vec<&std::path::Path> = service::SYSTEM_DIRS.iter().map(std::path::Path::new).collect();
        let lookup = Lookup {
            system_dirs: &system,
            exe: self.exe.as_deref(),
            user: self.uid,
        };
        let stack = service::choose(config, &lookup)?;
        if let Stack::ConfDir {
            file, fallback: true, ..
        } = &stack
        {
            if self.fallback_logged.as_ref() != Some(file) {
                info!(
                    "no PAM service {} is installed; this build from a source tree uses {}",
                    config.pam_service,
                    file.display()
                );
                self.fallback_logged = Some(file.clone());
            }
        }
        Ok(stack)
    }

    /// Chooses the stack and starts PAM on it without authenticating: whether unlocking can work.
    fn probe(&mut self) {
        let stack = match self.stack() {
            Ok(stack) => stack,
            Err(why) => return self.unavailable(why, true),
        };
        let Some(user) = self.user.clone() else {
            return self.unavailable(no_user(), true);
        };
        let service = self.config.as_ref().map(|c| c.pam_service.clone()).unwrap_or_default();
        let mut silent = Silent;
        let started = Pam::start(&service, &user, stack.confdir(), &mut silent).map(drop);
        match started {
            Ok(()) => {
                debug!("PAM stack {}", stack.file().display());
                self.set_status(ServiceState::Ready, true);
            }
            Err(why) => self.unavailable(
                Unusable {
                    reason: Unavailable::Failed,
                    detail: format!("PAM cannot start {}: {why}", stack.file().display()),
                },
                true,
            ),
        }
    }

    /// One attempt, from the stack's choice to `pam_end`.
    fn attempt(&mut self, attempt: u64, secret: Secret) -> UnlockOutcome {
        let stack = match self.stack() {
            Ok(stack) => stack,
            Err(why) => {
                let detail = clip(why.detail.clone());
                self.unavailable(why, false);
                return UnlockOutcome::Error(detail);
            }
        };
        let Some(user) = self.user.clone() else {
            let why = no_user();
            let detail = why.detail.clone();
            self.unavailable(why, false);
            return UnlockOutcome::Error(detail);
        };
        let service = self.config.as_ref().map(|c| c.pam_service.clone()).unwrap_or_default();
        let mut conv = AttemptConv {
            attempt,
            first: Some(secret),
            events: &self.events,
            jobs: &self.jobs,
            deferred: &mut self.deferred,
            cancelled: false,
        };
        let (outcome, started) = authenticate(&service, &user, &stack, &mut conv);
        let cancelled = conv.cancelled;
        // The password's page is zeroed here if PAM never asked for it.
        drop(conv);
        match started {
            Ok(()) => self.set_status(ServiceState::Ready, false),
            Err(why) => self.unavailable(
                Unusable {
                    reason: Unavailable::Failed,
                    detail: why,
                },
                false,
            ),
        }
        if cancelled && outcome != UnlockOutcome::Unlocked {
            return UnlockOutcome::Error("cancelled".into());
        }
        outcome
    }
}

/// Runs PAM for one attempt. The second value is whether PAM started (its error otherwise).
fn authenticate(
    service: &str,
    user: &CStr,
    stack: &Stack,
    conv: &mut AttemptConv<'_>,
) -> (UnlockOutcome, Result<(), String>) {
    let attempt = conv.attempt;
    let events = conv.events.clone();
    let mut pam = match Pam::start(service, user, stack.confdir(), conv) {
        Ok(pam) => pam,
        Err(why) => {
            let why = clip(format!("PAM cannot start {}: {why}", stack.file().display()));
            return (UnlockOutcome::Error(why.clone()), Err(why));
        }
    };
    let status = pam.authenticate();
    let outcome = match status {
        pam::PAM_SUCCESS => match pam.acct_mgmt() {
            pam::PAM_SUCCESS => UnlockOutcome::Unlocked,
            // The password must be changed, but it was the right one: unlocking is not the place
            // to change it.
            pam::PAM_NEW_AUTHTOK_REQD => {
                let _ = events.send(FromAuth::UnlockInfo {
                    attempt,
                    error: false,
                    text: "Your password has expired; change it soon".into(),
                });
                UnlockOutcome::Unlocked
            }
            other => UnlockOutcome::Error(clip(pam.strerror(other))),
        },
        pam::PAM_AUTH_ERR
        | pam::PAM_PERM_DENIED
        | pam::PAM_CRED_INSUFFICIENT
        | pam::PAM_USER_UNKNOWN
        | pam::PAM_MAXTRIES => UnlockOutcome::Wrong,
        other => UnlockOutcome::Error(clip(pam.strerror(other))),
    };
    if outcome == UnlockOutcome::Unlocked {
        let refreshed = pam.refresh_cred();
        if refreshed != pam::PAM_SUCCESS {
            debug!("pam_setcred(PAM_REFRESH_CRED): {}", pam.strerror(refreshed));
        }
    } else if status == pam::PAM_AUTHINFO_UNAVAIL {
        warn!("PAM cannot check the password: {}", pam.strerror(status));
    }
    (outcome, Ok(()))
}

/// The conversation of one attempt.
struct AttemptConv<'a> {
    attempt: u64,
    /// The password, until the first hidden prompt takes it.
    first: Option<Secret>,
    events: &'a UnboundedSender<FromAuth>,
    jobs: &'a mpsc::Receiver<Job>,
    deferred: &'a mut VecDeque<Job>,
    /// Skarn cancelled this attempt, or a newer one superseded it.
    cancelled: bool,
}

impl Conversation for AttemptConv<'_> {
    fn prompt(&mut self, echo: bool, text: &str) -> Option<Secret> {
        if !echo {
            if let Some(secret) = self.first.take() {
                return Some(secret);
            }
        }
        if self.cancelled {
            return None;
        }
        let _ = self.events.send(FromAuth::UnlockPrompt {
            attempt: self.attempt,
            echo,
            text: clip(text.into()),
        });
        loop {
            match self.jobs.recv() {
                // skarn-auth is ending.
                Err(_) => return None,
                Ok(Job::Respond { attempt, secret }) if attempt == self.attempt => return Some(secret),
                Ok(Job::Cancel { attempt }) if attempt == self.attempt => {
                    self.cancelled = true;
                    return None;
                }
                Ok(job @ Job::Try { .. }) => {
                    self.deferred.push_back(job);
                    self.cancelled = true;
                    return None;
                }
                Ok(job @ Job::Configure(_)) => self.deferred.push_back(job),
                Ok(job) => debug!("{} for another attempt while one waits", job.name()),
            }
        }
    }

    fn info(&mut self, error: bool, text: &str) {
        let _ = self.events.send(FromAuth::UnlockInfo {
            attempt: self.attempt,
            error,
            text: clip(text.into()),
        });
    }
}

/// A conversation for probes: PAM asks nothing at `pam_start`, and anything it says is dropped.
struct Silent;

impl Conversation for Silent {
    fn prompt(&mut self, _: bool, _: &str) -> Option<Secret> {
        None
    }

    fn info(&mut self, _: bool, _: &str) {}
}

fn no_user() -> Unusable {
    Unusable {
        reason: Unavailable::Failed,
        detail: "the user is not in the password database".into(),
    }
}

/// Text within the link's bound for a string (01 §5.7), cut at a character boundary.
fn clip(mut text: String) -> String {
    if text.len() > bounds::STRING {
        let mut end = bounds::STRING;
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        text.truncate(end);
    }
    text
}

#[cfg(test)]
mod tests {
    use super::clip;
    use skarn_panel_proto::common::bounds;

    #[test]
    fn text_is_clipped_to_the_bound_on_a_character_boundary() {
        assert_eq!(clip("Password: ".into()), "Password: ");
        let long = "é".repeat(bounds::STRING);
        let clipped = clip(long);
        assert!(clipped.len() <= bounds::STRING && clipped.len() >= bounds::STRING - 1);
        assert!(clipped.chars().all(|c| c == 'é'));
    }
}
