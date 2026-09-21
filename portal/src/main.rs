//! xdg-desktop-portal-skarn: the xdg-desktop-portal backend of the Skarn compositor.
//!
//! Skarn spawns the portal with a privileged Wayland connection in `WAYLAND_SOCKET` and restarts
//! it when it dies. The portal serves ScreenCast, GlobalShortcuts and FileChooser on the session
//! bus as `org.freedesktop.impl.portal.desktop.skarn`. The command line is in `cli.rs`.
//!
//! Startup runs in a fixed order: the command line, then the Wayland connection (taken from the
//! environment before any thread exists, see [`connect`]), then logging, then the work.

mod cli;
mod logging;
mod paths;

use std::env::VarError;
use std::io::ErrorKind;
use std::process::ExitCode;

use wayland_client::backend::WaylandError;
use wayland_client::{ConnectError, Connection, DispatchError};

/// How the portal exits. Skarn restarts it after anything but [`Exit::NoSessionBus`] and
/// [`Exit::NameTaken`], which a restart would not cure. A panic on the main thread exits with
/// Rust's 101.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Exit {
    /// 0: a normal shutdown: Skarn closed the Wayland connection, SIGTERM or SIGINT arrived, or
    /// the bus name was lost.
    Normal = 0,
    /// 1: a fatal error: no `WAYLAND_SOCKET` (without `--dev`), a failed Wayland connection, a
    /// panic on the media thread, or a bad command line.
    Fatal = 1,
    /// 2: there is no session bus.
    // Returned by the D-Bus side, which does not exist yet.
    #[allow(dead_code)]
    NoSessionBus = 2,
    /// 3: the bus name still belongs to another live instance after the retries (another Skarn
    /// session of the same user).
    // Returned by the D-Bus side, which does not exist yet.
    #[allow(dead_code)]
    NameTaken = 3,
}

impl From<Exit> for ExitCode {
    fn from(exit: Exit) -> Self {
        ExitCode::from(exit as u8)
    }
}

/// Whether the switch `name` (e.g. `SKARN_PORTAL_LOG_STDERR=1`) is on: set to anything but an
/// empty string, `0`, `false` or `no`, as Skarn reads its own.
pub fn env_flag(name: &str) -> bool {
    std::env::var(name).is_ok_and(|value| flag_on(&value))
}

fn flag_on(value: &str) -> bool {
    !matches!(value.trim(), "" | "0" | "false" | "no")
}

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

/// Opens the connection to Skarn and names the variable it came from: the privileged socket
/// Skarn handed down in `WAYLAND_SOCKET`, or, when that is missing and `needs_skarn` is false
/// (`--dev`, the debug tools), an ordinary connection through `WAYLAND_DISPLAY`.
///
/// This must run before anything starts a thread. `connect_to_env` takes the socket out of the
/// environment with `env::remove_var`, which is undefined behaviour while another thread reads
/// the environment (libc's `getenv` included), and logging starts one: tracing-appender's file
/// writer. So errors here cannot be logged yet; they go to stderr, which is Skarn's log pipe or
/// the terminal.
fn connect(needs_skarn: bool) -> Result<(Connection, &'static str), String> {
    debug_assert!(
        thread_count().is_none_or(|threads| threads == 1),
        "WAYLAND_SOCKET must be taken before any thread starts"
    );
    let via = match std::env::var("WAYLAND_SOCKET") {
        Ok(_) => "WAYLAND_SOCKET",
        Err(VarError::NotUnicode(_)) => return Err("WAYLAND_SOCKET is not a file descriptor number".into()),
        Err(VarError::NotPresent) if needs_skarn => {
            return Err(
                "must be started by Skarn: WAYLAND_SOCKET is not set (--dev connects through WAYLAND_DISPLAY instead)"
                    .into(),
            );
        }
        Err(VarError::NotPresent) => "WAYLAND_DISPLAY",
    };
    match Connection::connect_to_env() {
        Ok(connection) => Ok((connection, via)),
        Err(ConnectError::InvalidFd) => Err("WAYLAND_SOCKET does not hold a usable socket".into()),
        Err(err) if via == "WAYLAND_DISPLAY" => {
            let display = std::env::var_os("WAYLAND_DISPLAY");
            let display = display
                .as_deref()
                .map_or("(unset)".into(), |display| display.to_string_lossy());
            Err(format!("cannot connect through WAYLAND_DISPLAY={display}: {err}"))
        }
        Err(err) => Err(format!("cannot connect through {via}: {err}")),
    }
}

/// The exit after the Wayland connection failed with `err`: normal when Skarn closed it (it
/// exited, or dropped the portal), fatal otherwise (a protocol error Skarn raised, a broken
/// socket).
fn wayland_ended(err: WaylandError) -> Exit {
    match err {
        WaylandError::Io(err) if matches!(err.kind(), ErrorKind::BrokenPipe | ErrorKind::ConnectionReset) => {
            tracing::info!("Skarn closed the Wayland connection");
            Exit::Normal
        }
        err => {
            tracing::error!("the Wayland connection failed: {err}");
            Exit::Fatal
        }
    }
}

/// The normal run. For now the portal only holds its connection: it checks that Skarn answers
/// and then waits until Skarn closes it. The D-Bus interfaces and the media thread, which will
/// own the connection, take over from here; until the D-Bus side's runtime handles SIGTERM and
/// SIGINT, those still end the process by their default action.
fn serve(connection: &Connection, via: &str, options: cli::ServeOptions) -> Exit {
    if via != "WAYLAND_SOCKET" {
        tracing::warn!("--dev: connected through {via} as an ordinary client, without the portal's privileges");
    }
    if options.allow_any_sender {
        tracing::warn!("--allow-any-sender: any D-Bus peer may call the portal interfaces");
    }
    if let Err(err) = connection.roundtrip() {
        return wayland_ended(err);
    }
    tracing::debug!("Skarn answered; waiting until it closes the connection");

    // Nothing is bound, so nothing arrives: the read returns when the socket closes, or with the
    // error Skarn raised.
    let mut queue = connection.new_event_queue::<()>();
    loop {
        match queue.blocking_dispatch(&mut ()) {
            Ok(_) => {}
            Err(DispatchError::Backend(err)) => return wayland_ended(err),
            Err(err) => {
                tracing::error!("the Wayland connection failed: {err}");
                return Exit::Fatal;
            }
        }
    }
}

/// Everything after the command line: connect, start logging, work.
fn run(command: cli::Command) -> Exit {
    let (connection, via) = match connect(command.needs_skarn()) {
        Ok(connected) => connected,
        Err(err) => {
            eprintln!("xdg-desktop-portal-skarn: {err}");
            return Exit::Fatal;
        }
    };

    // Threads may start from here on.
    let logging = logging::init();
    logging::install_panic_hook();
    for warning in &logging.warnings {
        tracing::warn!("{warning}");
    }
    let log_dir = logging
        .log_dir
        .as_ref()
        .map(|dir| dir.display().to_string())
        .unwrap_or_else(|| "(disabled)".into());
    tracing::info!(
        wayland = via,
        log_dir,
        journald = logging.journald,
        stderr = logging.stderr,
        "xdg-desktop-portal-skarn {} starting",
        env!("CARGO_PKG_VERSION")
    );

    // `logging` (and its worker guard) lives until the end of this function, so the file is
    // flushed after the last record.
    match command {
        cli::Command::Serve(options) => serve(&connection, via, options),
        cli::Command::Debug(tool) => {
            // The debug tools drive the media thread, which does not exist yet.
            tracing::error!("debug {} is not available in this version", tool.name());
            Exit::Fatal
        }
        // Answered in `main` without connecting.
        cli::Command::Help | cli::Command::Version => Exit::Normal,
    }
}

fn main() -> ExitCode {
    // No thread exists yet, and none may until `run` has connected.
    let command = match cli::parse(std::env::args_os().skip(1)) {
        Ok(cli::Command::Help) => {
            print!("{}", cli::USAGE);
            return ExitCode::SUCCESS;
        }
        Ok(cli::Command::Version) => {
            println!("xdg-desktop-portal-skarn {}", env!("CARGO_PKG_VERSION"));
            return ExitCode::SUCCESS;
        }
        Ok(command) => command,
        Err(err) => {
            eprintln!("xdg-desktop-portal-skarn: {err} (see --help)");
            return Exit::Fatal.into();
        }
    };
    run(command).into()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exit_codes() {
        let codes = [Exit::Normal, Exit::Fatal, Exit::NoSessionBus, Exit::NameTaken].map(|exit| exit as u8);
        assert_eq!(codes, [0, 1, 2, 3]);
    }

    #[test]
    fn flags_read_like_skarns() {
        for on in ["1", "yes", "true", " 1 "] {
            assert!(flag_on(on), "{on:?}");
        }
        for off in ["", " ", "0", "false", "no"] {
            assert!(!flag_on(off), "{off:?}");
        }
    }

    #[test]
    fn wayland_eof_is_a_normal_exit() {
        let eof = |kind: ErrorKind| WaylandError::Io(std::io::Error::from(kind));
        assert_eq!(wayland_ended(eof(ErrorKind::BrokenPipe)), Exit::Normal);
        assert_eq!(wayland_ended(eof(ErrorKind::ConnectionReset)), Exit::Normal);
        assert_eq!(wayland_ended(eof(ErrorKind::PermissionDenied)), Exit::Fatal);
    }

    #[test]
    fn thread_count_reads_proc() {
        // The test harness runs tests on threads of its own, so only check that it parses.
        assert!(thread_count().is_some_and(|threads| threads >= 1));
    }
}
