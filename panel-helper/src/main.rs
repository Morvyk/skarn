//! skarn-panel-helper: the entry point. Everything but the order of the steps lives in the
//! library.
//!
//! The order is the contract's (A28) and matters for security: the entry checks on the inherited
//! link (01 §3.2); a blocking, `poll`-bounded read of Skarn's `Hello` and its build check;
//! `no_new_privs` and Landlock, while this is the only thread, so that every later thread and child
//! inherits them; then logging (its file writer is the first thread), the runtime, and the rest.
//! Until logging exists, errors go to stderr, which is Skarn's log.

mod migrate;

use std::process::ExitCode;

use skarn_panel_helper::{
    BusAddresses, Dirs, Environment, Exit, NAME, Seams, build_info, link, logging, runtime, sandbox, serve, services,
};
use tokio::signal::unix::{SignalKind, signal};

const USAGE: &str = "usage: skarn-panel-helper [--build-info]\n\
                     Skarn's panel helper; Skarn starts it with the panel on ([general] panel = true).";

/// The number of threads of this process (`Threads:` in `/proc/self/status`).
fn thread_count() -> Option<usize> {
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    status
        .lines()
        .find_map(|line| line.strip_prefix("Threads:"))?
        .trim()
        .parse()
        .ok()
}

/// Resolves on SIGTERM, SIGINT or SIGHUP (logind sends SIGHUP right after SIGTERM when it stops a
/// session), so the state files are written before the helper ends. Must run on the runtime.
fn terminated() -> std::io::Result<impl Future<Output = ()>> {
    let mut term = signal(SignalKind::terminate())?;
    let mut interrupt = signal(SignalKind::interrupt())?;
    let mut hangup = signal(SignalKind::hangup())?;
    Ok(async move {
        tokio::select! {
            _ = term.recv() => tracing::info!("SIGTERM: shutting down"),
            _ = interrupt.recv() => tracing::info!("SIGINT: shutting down"),
            _ = hangup.recv() => tracing::info!("SIGHUP: shutting down"),
        }
    })
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.iter().map(String::as_str).collect::<Vec<_>>()[..] {
        [] => {}
        ["--build-info"] => {
            println!("{}", build_info());
            return ExitCode::SUCCESS;
        }
        ["--help" | "-h"] => {
            println!("{USAGE}");
            return ExitCode::SUCCESS;
        }
        _ => {
            eprintln!("{NAME}: unexpected arguments {args:?}\n{USAGE}");
            return Exit::CannotRun.into();
        }
    }
    run().into()
}

fn run() -> Exit {
    let socket = match link::entry_checks() {
        Ok(socket) => socket,
        Err(link::EntryError::Orphaned) => return Exit::Normal,
        Err(err) => {
            eprintln!("{NAME}: {err}");
            return Exit::CannotRun;
        }
    };
    let hello = match link::read_hello(&socket, link::HELLO_TIMEOUT) {
        Ok(hello) => hello,
        Err(err) => {
            eprintln!("{NAME}: {err}");
            return err.exit();
        }
    };

    // The sandbox, while this is the only thread (contract A28).
    debug_assert!(
        thread_count().is_none_or(|threads| threads == 1),
        "the sandbox must come before the first thread"
    );
    let seams = Seams::from_env();
    // Non-dumpable and no core files, before the first thread: the helper handles passwords
    // (05 §4.2).
    let hardening = sandbox::harden(seams.dumpable);
    let Some(dirs) = Dirs::from_env() else {
        eprintln!("{NAME}: neither the XDG base directories nor HOME are set");
        return Exit::Fatal;
    };
    let plan = sandbox::Plan::new(&dirs, &hello.config.favourites_file, &seams);
    let (outcome, uncreated) = match sandbox::apply(hello.config.sandbox, &plan) {
        Ok(applied) => applied,
        Err(err) => {
            eprintln!("{NAME}: {err}");
            return Exit::Fatal;
        }
    };

    let logging = logging::init(Some(&dirs.state_root));
    logging::install_panic_hook();
    for warning in &logging.warnings {
        tracing::warn!("{warning}");
    }
    for failure in &hardening {
        tracing::warn!("hardening: {failure}");
    }
    if seams.dumpable {
        tracing::warn!("SKARN_PANEL_DUMPABLE is set: the helper stays dumpable");
    }
    for refused in &seams.refused {
        tracing::warn!("{refused}");
    }
    tracing::info!(
        pid = std::process::id(),
        journald = logging.journald,
        stderr = logging.stderr,
        log_dir = ?logging.log_dir,
        "{}",
        build_info()
    );
    match outcome {
        sandbox::Outcome::Off => tracing::warn!("[panel] sandbox = false: running without Landlock"),
        sandbox::Outcome::Full => tracing::info!("Landlock: fully enforced"),
        sandbox::Outcome::Partial => tracing::info!("Landlock: partially enforced (an older kernel)"),
        sandbox::Outcome::Unsupported => tracing::warn!("Landlock: not supported by this kernel"),
    }
    for (dir, err) in uncreated {
        tracing::warn!("cannot create {}: {err}; the helper cannot write there", dir.display());
    }

    let runtime = match runtime() {
        Ok(runtime) => runtime,
        Err(err) => {
            tracing::error!("cannot start the runtime: {err}");
            return Exit::Fatal;
        }
    };
    let env = Environment {
        seams: seams.into(),
        dirs: dirs.into(),
        buses: BusAddresses::from_env(),
    };
    let exit = runtime.block_on(async move {
        let stop = match terminated() {
            Ok(stop) => stop,
            Err(err) => {
                tracing::error!("cannot handle SIGTERM, SIGINT and SIGHUP: {err}");
                return Exit::Fatal;
            }
        };
        // The port's state, once, before any service reads the files it writes (04 D15, A17).
        migrate::import_once(migrate::Paths::new(&env.dirs, &hello.config.favourites_file)).await;
        serve(socket, hello, env, services::registry(), stop).await
    });
    tracing::info!("exiting: {exit:?}");
    exit
}
