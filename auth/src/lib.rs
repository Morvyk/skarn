//! skarn-auth: Skarn's authentication helper (docs/design/panel/01-architecture-helpers.md §8,
//! contract A10, A11, A27).
//!
//! Skarn starts it with one end of a `SOCK_SEQPACKET` socket pair and talks to it in the auth
//! link's messages (`ToAuth`, `FromAuth`, 01 §6.5). It does two things only, both with secrets:
//!
//! * **PAM for the native lock screen** ([`unlock`]): one attempt at a time on the
//!   `skarn-auth-pam` thread, the password answering the first hidden prompt and any further
//!   prompt going to Skarn's field ([`pam`] is the FFI). Which PAM file is used is [`service`]'s
//!   choice: `[lock] pam_config_dir`, else the system's, else, for a build run from its cargo
//!   tree, the tree's `data/pam/` (A10).
//! * **The polkit agent** ([`polkit`]): registered on the system bus for the user's logind
//!   session, it turns polkitd's requests into Skarn's dialog and runs polkit's agent helper with
//!   the answers typed there.
//!
//! Its hardening ([`harden`]) keeps secrets out of core dumps and other processes' reach; the
//! secrets themselves live in locked, undumpable pages (`SecretPage`, A27), never in the whole
//! process locked. The only knobs a test has are the `pam_config_dir` of the config Skarn sends
//! and, in a build with the feature `test-seams`, the polkit paths of [`seams`].

pub mod entry;
pub mod harden;
pub mod logging;
pub mod pam;
pub mod polkit;
pub mod seams;
pub mod service;
pub mod unlock;

use std::ffi::CString;
use std::os::fd::OwnedFd;
use std::process::ExitCode;

use skarn_panel_proto::auth::{FromAuth, HelperHello, Service, ToAuth, Validate};
use skarn_panel_proto::{AsyncLink, BUILD_ID, Incoming, WireMessage};
use tokio::signal::unix::{SignalKind, signal};
use tokio::sync::mpsc;
use tracing::{debug, error, info, warn};

use crate::polkit::{AgentOptions, Command, Polkit};
use crate::unlock::{Job, PamThread};

/// How skarn-auth ends (01 §3.2): the supervisor restarts everything but [`Exit::CannotRun`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Exit {
    /// The link closed, Skarn said `Shutdown`, or SIGTERM.
    Normal = 0,
    /// Something broke: a protocol error, a runtime that would not start.
    Fatal = 1,
    /// It cannot run here: no valid link, or Skarn was built from another tree.
    CannotRun = 2,
}

impl From<Exit> for ExitCode {
    fn from(exit: Exit) -> ExitCode {
        ExitCode::from(exit as u8)
    }
}

/// The services this build has.
pub const SERVICES: &[Service] = &[Service::Pam, Service::Polkit];

/// `--build-info`'s line (contract A6): `skarn-auth <version> build=<hex> test-seams=<yes|no>`.
/// `make install` refuses a binary that says `yes`, the e2e harness one that says `no`.
pub fn build_info() -> String {
    format!(
        "skarn-auth {} build={} test-seams={}",
        env!("CARGO_PKG_VERSION"),
        BUILD_ID.hex(),
        if seams::ENABLED { "yes" } else { "no" }
    )
}

/// Serves the link until it ends: the handshake, then Skarn's messages and the PAM thread's
/// answers. `skarn_pid` is the pid the entry checks found at the other end of the link, which
/// Skarn's `Hello` must name.
pub fn run(link: OwnedFd, skarn_pid: u32) -> Exit {
    // Timers too: the polkit agent's setup patience and its retries are `tokio::time`.
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_io()
        .enable_time()
        .build()
    {
        Ok(runtime) => runtime,
        Err(err) => {
            error!("cannot start the runtime: {err}");
            return Exit::Fatal;
        }
    };
    runtime.block_on(serve(link, skarn_pid))
}

async fn serve(link: OwnedFd, skarn_pid: u32) -> Exit {
    let mut link = match AsyncLink::<ToAuth, FromAuth>::new(link) {
        Ok(link) => link,
        Err(err) => {
            error!("cannot use the link: {err}");
            return Exit::CannotRun;
        }
    };
    let mut terminate = match signal(SignalKind::terminate()) {
        Ok(terminate) => terminate,
        Err(err) => {
            error!("cannot handle SIGTERM: {err}");
            return Exit::Fatal;
        }
    };

    // Skarn writes its `Hello` right after the spawn (01 §5.1); anything else first is a
    // protocol error.
    let hello = tokio::select! {
        incoming = link.recv() => match next(incoming) {
            Next::Message(ToAuth::Hello(hello)) => hello,
            Next::Message(other) => return protocol_error(&format!("{} before hello", other.kind())),
            Next::End(exit) => return exit,
        },
        _ = terminate.recv() => return Exit::Normal,
    };
    if hello.build != BUILD_ID {
        error!(
            "skarn-auth was built from another tree (build {}, skarn has {}); rebuild with cargo build --workspace",
            BUILD_ID.hex(),
            hello.build.hex()
        );
        return Exit::CannotRun;
    }
    if hello.skarn_pid != skarn_pid {
        error!(
            "the link's hello names pid {}, but the link's peer is pid {skarn_pid}",
            hello.skarn_pid
        );
        return Exit::CannotRun;
    }
    let answer = FromAuth::Hello(HelperHello {
        build: BUILD_ID,
        pid: std::process::id(),
        version: env!("CARGO_PKG_VERSION").into(),
        services: SERVICES.to_vec(),
    });
    if link.send(answer, Vec::new()).await.is_err() {
        return Exit::Normal;
    }
    info!(
        "skarn-auth {} serving Skarn (pid {skarn_pid})",
        env!("CARGO_PKG_VERSION")
    );

    let (events_tx, mut events) = mpsc::unbounded_channel();
    let pam = match PamThread::start(user_name(), events_tx.clone()) {
        Ok(pam) => pam,
        Err(err) => {
            error!("cannot start the PAM thread: {err}");
            return Exit::Fatal;
        }
    };
    // `polkit_agent` is read from the first config only: a reload's takes effect at the next
    // start of skarn-auth (contract §1.3), since polkitd would see a new agent anyway.
    let polkit = Polkit::spawn(hello.config.polkit_agent, AgentOptions::from_env(), events_tx);
    let polkit_agent = hello.config.polkit_agent;
    pam.send(Job::Configure(hello.config));
    let mut locked = hello.locked;
    debug!(locked, "hello");

    loop {
        tokio::select! {
            incoming = link.recv() => {
                let msg = match next(incoming) {
                    Next::Message(msg) => msg,
                    Next::End(exit) => return exit,
                };
                match msg {
                    ToAuth::Hello(_) => return protocol_error("a second hello"),
                    ToAuth::Config(config) => {
                        if config.polkit_agent != polkit_agent {
                            info!("[panel] polkit_agent changes when skarn-auth next starts");
                        }
                        pam.send(Job::Configure(config));
                    }
                    ToAuth::LockState { locked: now } => {
                        locked = now;
                        debug!(locked, "lock state");
                    }
                    ToAuth::UnlockTry { attempt, secret } => pam.send(Job::Try { attempt, secret }),
                    ToAuth::UnlockRespond { attempt, secret } => pam.send(Job::Respond { attempt, secret }),
                    ToAuth::UnlockCancel { attempt } => pam.send(Job::Cancel { attempt }),
                    ToAuth::PolkitStart { req, identity } => polkit.send(Command::Start { req, identity }),
                    ToAuth::PolkitRespond { req, secret } => polkit.send(Command::Respond { req, secret }),
                    ToAuth::PolkitCancel { req } => polkit.send(Command::Cancel { req }),
                    ToAuth::Shutdown => return Exit::Normal,
                }
            }
            Some(event) = events.recv() => {
                if link.send(event, Vec::new()).await.is_err() {
                    return Exit::Normal;
                }
            }
            _ = terminate.recv() => return Exit::Normal,
        }
    }
}

/// What the link produced.
enum Next {
    Message(ToAuth),
    End(Exit),
}

/// Checks a received message's bounds (a broken one is a protocol error, like a broken frame).
fn next(incoming: Option<Result<Incoming<ToAuth>, skarn_panel_proto::WireError>>) -> Next {
    match incoming {
        // Skarn closed the link: it is stopping us, or it is gone.
        None => Next::End(Exit::Normal),
        Some(Err(err)) => Next::End(protocol_error(&format!("{err} ({})", err.kind()))),
        Some(Ok(Incoming { msg, .. })) => match msg.validate() {
            Ok(()) => Next::Message(msg),
            Err(err) => Next::End(protocol_error(&format!(
                "{} breaks a bound: {}",
                msg.kind(),
                err.what()
            ))),
        },
    }
}

/// Logs a protocol error (the reason and the message kind, never the content, 01 §4.5) and ends
/// the process for the supervisor to restart it.
fn protocol_error(why: &str) -> Exit {
    warn!("protocol error on the auth link: {why}");
    Exit::Fatal
}

/// The user's login name, from the password database (not `$USER`, which the environment could
/// set to anyone): the PAM user of every attempt.
fn user_name() -> Option<CString> {
    let uid = rustix::process::getuid().as_raw();
    let mut buf = vec![0u8; 4096];
    loop {
        let mut pwd = std::mem::MaybeUninit::<libc::passwd>::uninit();
        let mut result = std::ptr::null_mut();
        // `pwd`, `buf` and `result` outlive the call, and `buf`'s length is passed with it.
        let err = unsafe { libc::getpwuid_r(uid, pwd.as_mut_ptr(), buf.as_mut_ptr().cast(), buf.len(), &mut result) };
        if err == libc::ERANGE && buf.len() < 1 << 20 {
            buf.resize(buf.len() * 2, 0);
            continue;
        }
        if err != 0 || result.is_null() {
            warn!("cannot find uid {uid} in the password database");
            return None;
        }
        // On success `result` points at `pwd`, whose `pw_name` points into `buf`.
        let name = unsafe { std::ffi::CStr::from_ptr((*result).pw_name) };
        return Some(name.to_owned());
    }
}
