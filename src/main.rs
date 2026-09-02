//! Skarn: a KMS/DRM-only Wayland compositor with a custom Vulkan renderer, built on Smithay.
//!
//! Usage:
//!   skarn                      run the compositor (from a TTY)
//!   skarn --test-renderer [N]  render + read back a test frame on render node N (no KMS needed)
//!
//! Exit the compositor with Super+Shift+E (or the `exit` binding in the config).

mod backend;
mod color;
mod config;
mod cursor;
mod input;
mod render;
mod shell;
mod state;

use std::{path::PathBuf, process::ExitCode};

use tracing_appender::non_blocking::WorkerGuard;
use tracing_subscriber::{layer::SubscriberExt, util::SubscriberInitExt, EnvFilter};

/// The log filter used when `RUST_LOG` is unset.
const DEFAULT_LOG_FILTER: &str = "info,skarn=debug";

/// Where the log files go (`$XDG_STATE_HOME/skarn` or `~/.local/state/skarn`).
fn log_dir() -> Option<PathBuf> {
    std::env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".local/state")))
        .map(|base| base.join("skarn"))
}

/// What [`init_logging`] set up, for the startup log line.
struct Logging {
    /// Keeps the file writer thread alive; dropping it flushes and stops file logging.
    _guard: Option<WorkerGuard>,
    /// The log directory when the file layer is active.
    log_dir: Option<PathBuf>,
    /// Whether journald accepted the connection.
    journald: bool,
    /// Problems met while setting up the optional layers (logged once the subscriber exists).
    warnings: Vec<String>,
}

/// Installs the `tracing` subscriber: stderr always; journald (syslog identifier `skarn`) and a
/// daily-rotated file under [`log_dir`] unless `quiet` (the renderer self test) or unavailable.
/// The returned value must live as long as the process so the file layer keeps flushing.
fn init_logging(quiet: bool) -> Logging {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new(DEFAULT_LOG_FILTER));
    let stderr = tracing_subscriber::fmt::layer().compact().with_writer(std::io::stderr);
    let mut logging = Logging {
        _guard: None,
        log_dir: None,
        journald: false,
        warnings: Vec::new(),
    };
    if quiet {
        tracing_subscriber::registry().with(filter).with(stderr).init();
        return logging;
    }

    let journald = match tracing_journald::layer() {
        Ok(layer) => {
            logging.journald = true;
            Some(layer.with_syslog_identifier("skarn".into()))
        }
        Err(err) => {
            logging.warnings.push(format!("journald logging disabled: {err}"));
            None
        }
    };

    let file = match log_dir() {
        Some(dir) => match open_log_file(&dir) {
            Ok((writer, guard)) => {
                logging._guard = Some(guard);
                logging.log_dir = Some(dir);
                Some(tracing_subscriber::fmt::layer().with_ansi(false).with_writer(writer))
            }
            Err(err) => {
                logging
                    .warnings
                    .push(format!("file logging disabled ({}): {err}", dir.display()));
                None
            }
        },
        None => {
            logging
                .warnings
                .push("file logging disabled: neither XDG_STATE_HOME nor HOME is set".into());
            None
        }
    };

    tracing_subscriber::registry()
        .with(filter)
        .with(stderr)
        .with(journald)
        .with(file)
        .init();
    logging
}

/// Creates the log directory and a non-blocking, daily-rotated `skarn.<date>.log` writer with a
/// `skarn.log` symlink to the current file.
fn open_log_file(dir: &std::path::Path) -> Result<(tracing_appender::non_blocking::NonBlocking, WorkerGuard), String> {
    std::fs::create_dir_all(dir).map_err(|err| format!("cannot create the directory: {err}"))?;
    let appender = tracing_appender::rolling::RollingFileAppender::builder()
        .rotation(tracing_appender::rolling::Rotation::DAILY)
        .filename_prefix("skarn")
        .filename_suffix("log")
        .latest_symlink("skarn.log")
        .build(dir)
        .map_err(|err| format!("cannot open the log file: {err}"))?;
    Ok(tracing_appender::non_blocking(appender))
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let quiet = !args.is_empty();
    let logging = init_logging(quiet);
    for warning in &logging.warnings {
        tracing::warn!("{warning}");
    }

    match args.first().map(String::as_str) {
        Some("--test-renderer") => match render::selftest::run(args.get(1).map(String::as_str)) {
            Ok(()) => {
                eprintln!("renderer self test: PASS");
                ExitCode::SUCCESS
            }
            Err(err) => {
                eprintln!("renderer self test: FAIL: {err}");
                ExitCode::FAILURE
            }
        },
        Some("--help") | Some("-h") => {
            eprintln!("usage: skarn [--test-renderer [/dev/dri/renderD128]]");
            ExitCode::SUCCESS
        }
        Some(other) => {
            eprintln!("unknown argument: {other}");
            ExitCode::FAILURE
        }
        None => {
            let log_dir = logging
                .log_dir
                .as_ref()
                .map(|dir| dir.display().to_string())
                .unwrap_or_else(|| "(disabled)".into());
            tracing::info!(
                config = %config::config_path().display(),
                log_dir,
                journald = logging.journald,
                "skarn {} starting",
                env!("CARGO_PKG_VERSION")
            );
            let result = backend::run();
            // `logging` (and its worker guard) lives until here, so the file is flushed after
            // the last message.
            match result {
                Ok(()) => ExitCode::SUCCESS,
                Err(err) => {
                    tracing::error!("skarn exited with error: {err}");
                    ExitCode::FAILURE
                }
            }
        }
    }
}
