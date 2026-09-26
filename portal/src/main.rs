//! xdg-desktop-portal-skarn: the xdg-desktop-portal backend of the Skarn compositor.
//!
//! Skarn spawns the portal with a privileged Wayland connection in `WAYLAND_SOCKET` and restarts
//! it when it dies. The portal serves ScreenCast, Screenshot, GlobalShortcuts and FileChooser on
//! the session bus as `org.freedesktop.impl.portal.desktop.skarn`. The command line is in
//! `cli.rs`; all but this entry point lives in the library.
//!
//! Startup runs in a fixed order: the command line, then the Wayland connection (taken from the
//! environment before any thread exists, see [`connect`]), then logging, then the work: the
//! media thread with the Wayland connection, and once Skarn has answered it, the D-Bus side on
//! this thread's runtime.

use std::env::VarError;
use std::process::ExitCode;
use std::time::Duration;

use tokio::signal::unix::{SignalKind, signal};
use wayland_client::{ConnectError, Connection};
use xdg_desktop_portal_skarn::media::api::MediaEvent;
use xdg_desktop_portal_skarn::media::{self, Ended, api};
use xdg_desktop_portal_skarn::shortcuts::store;
use xdg_desktop_portal_skarn::{
    Exit, cli, dbus, debug, dismissals, env_flag, logging, paths, permissions, routing, session_env,
};

/// How long the exit waits for the media thread to let go of its streams and objects.
const MEDIA_PATIENCE: Duration = Duration::from_secs(1);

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

/// Resolves on SIGTERM, SIGINT or SIGHUP. The handlers are installed when this is called, so
/// that a signal that arrives while the portal starts is not lost, and stay installed, so that
/// another one during the shutdown changes nothing. SIGHUP counts because logind, when it stops
/// Skarn's session, sends its processes SIGHUP right after SIGTERM (session scopes have
/// `SendSIGHUP=yes`); left to its default, it would end the portal before it closed its
/// sessions. Must run on the runtime.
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

/// Ends the portal the way the end of the connection during the startup means: 0 when Skarn
/// closed it, 1 when it failed.
fn exit_after(ended: Ended) -> Exit {
    match ended {
        Ended::Disconnected => {
            tracing::info!("{ended}");
            Exit::Normal
        }
        Ended::Failed(reason) => {
            tracing::error!("{reason}");
            Exit::Fatal
        }
    }
}

/// The normal run: the media thread binds Skarn's globals, and once Skarn has answered, the
/// D-Bus side serves on this thread's runtime until Skarn closes the connection, a signal
/// arrives or the bus name is lost.
fn serve(connection: Connection, via: &str, options: cli::ServeOptions) -> Exit {
    if via != "WAYLAND_SOCKET" {
        tracing::warn!("--dev: connected through {via} as an ordinary client, without the portal's privileges");
    }
    let (media, events, media_end) = api::channels();
    let media_thread = match media::spawn(connection, media_end) {
        Ok(thread) => thread,
        Err(err) => return exit_after(err),
    };
    tracing::debug!("Skarn answered: {:?}", media_thread.capabilities);
    // The first environment batch arrived during the startup, so it heads the queue; it is
    // exported before the name is claimed, the later ones as they come.
    let mut events = events;
    let environment = if media_thread.first_environment_queued {
        match events.try_recv() {
            Ok(MediaEvent::Environment(batch)) => batch,
            // Only the startup's batch can be queued this early.
            _ => {
                tracing::warn!("the first environment batch was not at the head of the queue");
                Vec::new()
            }
        }
    } else {
        Vec::new()
    };

    let runtime = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
        Ok(runtime) => runtime,
        Err(err) => {
            tracing::error!("cannot start the D-Bus runtime: {err}");
            return Exit::Fatal;
        }
    };
    let config = dbus::Config {
        allow_any_sender: options.allow_any_sender,
        capabilities: media_thread.capabilities,
        runtime_dir: paths::runtime_dir(),
        environment,
        restart_stale_frontend: !env_flag(session_env::NO_RESTART_ENV),
        // `--dev` runs beside a session's own portal as often as not, and must not change what
        // the frontend routes to.
        routing: Some(routing::Setup {
            locations: routing::Locations::from_env(),
            read_only: if options.dev {
                Some("--dev")
            } else if env_flag(routing::NO_INSTALL_ENV) {
                Some(routing::NO_INSTALL_ENV)
            } else {
                None
            },
        }),
        dismissal_cooldown: dismissals::DISMISSAL_COOLDOWN,
        screenshot_dir: None,
        shortcuts_store: store::default_file(),
    };
    let exit = runtime.block_on(async move {
        let stop = match terminated() {
            Ok(stop) => stop,
            Err(err) => {
                tracing::error!("cannot handle SIGTERM, SIGINT and SIGHUP: {err}");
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
    });
    // The D-Bus side told the media thread to shut down on its way out, or the thread ended
    // first; dropping the runtime drops the last command senders in any case.
    drop(runtime);
    if !media_thread.join(MEDIA_PATIENCE) {
        tracing::warn!("the media thread did not stop within {MEDIA_PATIENCE:?}");
    }
    exit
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
        // On this thread; no media thread, loop or D-Bus is involved.
        cli::Command::Debug(tool) => debug::run(connection, tool),
        // Answered in `main` without connecting.
        cli::Command::Help | cli::Command::Version | cli::Command::Permissions(_) => Exit::Normal,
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
        // The permissions tools need the session bus alone: they make no Wayland connection.
        Ok(cli::Command::Permissions(tool)) => {
            logging::init_tool();
            return permissions::run(tool).into();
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
    fn a_closed_connection_is_a_normal_exit() {
        assert_eq!(exit_after(Ended::Disconnected), Exit::Normal);
        assert_eq!(exit_after(Ended::Failed("protocol error".into())), Exit::Fatal);
    }

    #[test]
    fn thread_count_reads_proc() {
        // The test harness runs tests on threads of its own, so only check that it parses.
        assert!(thread_count().is_some_and(|threads| threads >= 1));
    }
}
