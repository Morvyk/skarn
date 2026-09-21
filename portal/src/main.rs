//! xdg-desktop-portal-skarn: the xdg-desktop-portal backend of the Skarn compositor.
//!
//! Skarn spawns the portal with a privileged Wayland connection in `WAYLAND_SOCKET` and restarts
//! it when it dies. The portal serves ScreenCast, GlobalShortcuts and FileChooser on the session
//! bus as `org.freedesktop.impl.portal.desktop.skarn`. The command line is in `cli.rs`; all but
//! this entry point lives in the library.
//!
//! Startup runs in a fixed order: the command line, then the Wayland connection (taken from the
//! environment before any thread exists, see [`connect`]), then logging, then the work: the
//! D-Bus side on this thread's runtime, the Wayland connection on a thread of its own.

use std::env::VarError;
use std::io::ErrorKind;
use std::process::ExitCode;

use tokio::signal::unix::{SignalKind, signal};
use wayland_client::backend::WaylandError;
use wayland_client::{ConnectError, Connection, DispatchError};
use xdg_desktop_portal_skarn::media::api::{self, EventSender, MediaEnd, MediaEvent};
use xdg_desktop_portal_skarn::{Exit, cli, dbus, env_flag, logging, paths, session_env};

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

/// What the end of the Wayland connection with `err` means: Skarn closed it (it exited, or
/// dropped the portal), or it failed (a protocol error Skarn raised, a broken socket).
fn wayland_ended(err: WaylandError) -> MediaEvent {
    match err {
        WaylandError::Io(err) if matches!(err.kind(), ErrorKind::BrokenPipe | ErrorKind::ConnectionReset) => {
            MediaEvent::Disconnected
        }
        err => MediaEvent::Fatal(format!("the Wayland connection failed: {err}")),
    }
}

/// Stands in for the media thread, which does not exist yet: holds the Wayland connection on a
/// thread of its own and reports its end to the D-Bus side.
///
/// It does not read the commands. The D-Bus side sends none yet that waits for an answer, only
/// `Ready`, which needs the portal protocol bound first, and `Shutdown`, after which the process
/// exits anyway.
fn hold_connection(connection: Connection, media: MediaEnd) -> std::io::Result<()> {
    let MediaEnd { commands, events } = media;
    std::thread::Builder::new()
        .name("wayland".into())
        .spawn(move || {
            let _commands = commands;
            report_end(&connection, &events);
        })
        .map(drop)
}

/// Waits until the Wayland connection ends and sends what that means to `events`. Nothing is
/// bound, so nothing arrives: the read returns when the socket closes, or with the error Skarn
/// raised.
fn report_end(connection: &Connection, events: &EventSender) {
    let mut queue = connection.new_event_queue::<()>();
    let event = loop {
        match queue.blocking_dispatch(&mut ()) {
            Ok(_) => {}
            Err(DispatchError::Backend(err)) => break wayland_ended(err),
            Err(err) => break MediaEvent::Fatal(format!("the Wayland connection failed: {err}")),
        }
    };
    // The D-Bus side may have ended first.
    let _ = events.send(event);
}

/// Resolves on SIGTERM or SIGINT. The handlers are installed when this is called, so that a
/// signal that arrives while the portal starts is not lost. Must run on the runtime.
fn terminated() -> std::io::Result<impl Future<Output = ()>> {
    let mut term = signal(SignalKind::terminate())?;
    let mut interrupt = signal(SignalKind::interrupt())?;
    Ok(async move {
        tokio::select! {
            _ = term.recv() => tracing::info!("SIGTERM: shutting down"),
            _ = interrupt.recv() => tracing::info!("SIGINT: shutting down"),
        }
    })
}

/// The normal run: once Skarn has answered, the D-Bus side serves on this thread's runtime until
/// Skarn closes the connection, a signal arrives or the bus name is lost.
fn serve(connection: Connection, via: &str, options: cli::ServeOptions) -> Exit {
    if via != "WAYLAND_SOCKET" {
        tracing::warn!("--dev: connected through {via} as an ordinary client, without the portal's privileges");
    }
    if let Err(err) = connection.roundtrip() {
        return match wayland_ended(err) {
            MediaEvent::Fatal(err) => {
                tracing::error!("{err}");
                Exit::Fatal
            }
            _ => {
                tracing::info!("Skarn closed the Wayland connection");
                Exit::Normal
            }
        };
    }
    tracing::debug!("Skarn answered");

    let (media, events, media_end) = api::channels();
    if let Err(err) = hold_connection(connection, media_end) {
        tracing::error!("cannot start the Wayland thread: {err}");
        return Exit::Fatal;
    }
    let runtime = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
        Ok(runtime) => runtime,
        Err(err) => {
            tracing::error!("cannot start the D-Bus runtime: {err}");
            return Exit::Fatal;
        }
    };
    let config = dbus::Config {
        allow_any_sender: options.allow_any_sender,
        // Without the portal protocol bound, the compositor offers nothing yet, and has sent no
        // environment to export.
        capabilities: Default::default(),
        runtime_dir: paths::runtime_dir(),
        environment: Vec::new(),
        restart_stale_frontend: !env_flag(session_env::NO_RESTART_ENV),
    };
    runtime.block_on(async move {
        let stop = match terminated() {
            Ok(stop) => stop,
            Err(err) => {
                tracing::error!("cannot handle SIGTERM and SIGINT: {err}");
                return Exit::Fatal;
            }
        };
        let bus = match dbus::session_bus().await {
            Ok(bus) => bus,
            Err(err) => {
                tracing::error!("cannot connect to the session bus: {err}");
                return Exit::NoSessionBus;
            }
        };
        dbus::dbus_main(bus, media, events, config, stop).await
    })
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
        cli::Command::Serve(options) => serve(connection, via, options),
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
    fn wayland_eof_is_a_normal_exit() {
        let eof = |kind: ErrorKind| WaylandError::Io(std::io::Error::from(kind));
        assert!(matches!(
            wayland_ended(eof(ErrorKind::BrokenPipe)),
            MediaEvent::Disconnected
        ));
        assert!(matches!(
            wayland_ended(eof(ErrorKind::ConnectionReset)),
            MediaEvent::Disconnected
        ));
        assert!(matches!(
            wayland_ended(eof(ErrorKind::PermissionDenied)),
            MediaEvent::Fatal(_)
        ));
    }

    #[test]
    fn thread_count_reads_proc() {
        // The test harness runs tests on threads of its own, so only check that it parses.
        assert!(thread_count().is_some_and(|threads| threads >= 1));
    }
}
