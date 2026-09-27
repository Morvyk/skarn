//! The private programs Skarn starts and keeps running: the portal (`xdg-desktop-portal-skarn`),
//! and with the native panel `skarn-panel-helper` and `skarn-auth`.
//!
//! What every one of them needs is here, taken out of the portal's supervisor so that the panel's
//! helpers are supervised exactly as the portal has been since S1:
//!
//! * [`find_binary`]: the binary is looked for in three fixed places, `$<ENV>`, next to Skarn's
//!   own executable and [`LIBEXECDIR`], never in `PATH`, where a program of the same name would
//!   be handed the privileged connection.
//! * [`RestartPolicy`]: every end is restarted with a growing delay, except the exit codes the
//!   helper uses to say that it cannot run in this session ([`HelperSpec::fatal_codes`]), and a
//!   helper that keeps dying is given up on.
//! * [`HelperSupervisor`] and [`HelperProcess`]: a pidfd in the event loop reports the exit, a
//!   stop is SIGTERM followed by SIGKILL after [`process::KILL_TIMEOUT`], and the process is
//!   reaped when its pidfd says it is gone. Nothing waits: all of it runs from the event loop.
//! * [`process::spawn_helper`]: a helper started with one end of its link socket and the
//!   environment of 01 §3.2.
//!
//! What each helper does with its process (the portal's Wayland client and session
//! environment, the panel's link) stays with its owner, which holds a [`HelperSupervisor`] for
//! the process part.

pub mod policy;
pub mod process;

pub use policy::{Failure, HelperExit, RestartPolicy};
pub use process::{find_binary, watch_exit, AfterExit, HelperProcess, HelperSpec, HelperSupervisor, ProcState};

/// The directory of Skarn's private helpers, baked in at build time: the Makefile builds with
/// `SKARN_LIBEXECDIR=$(LIBEXECDIR)/skarn`, a plain `cargo build` gets the Arch layout. Cargo
/// tracks `option_env!`, so changing the variable rebuilds without a build script.
pub const LIBEXECDIR: &str = match option_env!("SKARN_LIBEXECDIR") {
    Some(dir) => dir,
    None => "/usr/lib/skarn",
};
