//! Logging: journald (`journalctl --user -t xdg-desktop-portal-skarn`), a daily file next to
//! Skarn's (`$XDG_STATE_HOME/skarn/portal.<date>.log`, with `portal.log` pointing at the current
//! one), and stderr when someone reads it.
//!
//! This mirrors Skarn's own setup with two differences. The filter comes from
//! `SKARN_PORTAL_LOG`, not `RUST_LOG`: the portal inherits Skarn's environment, and a
//! `RUST_LOG=skarn=debug` meant for Skarn would silence it. And stderr is left alone: Skarn
//! hands the portal its own log pipe as stderr, so panics and whatever the C libraries print
//! already land in Skarn's log, and the records themselves only go there as well when asked
//! for (they are in journald and the file anyway).

use std::io::IsTerminal;
use std::path::{Path, PathBuf};

use tracing_appender::non_blocking::WorkerGuard;
use tracing_subscriber::{EnvFilter, layer::SubscriberExt, util::SubscriberInitExt};

use crate::paths;

/// The variable holding the log filter, in `RUST_LOG` syntax.
pub const FILTER_ENV: &str = "SKARN_PORTAL_LOG";

/// The filter used when [`FILTER_ENV`] is unset, empty or malformed.
pub const DEFAULT_FILTER: &str = "info,xdg_desktop_portal_skarn=debug";

/// Set to log to stderr even when it is not a terminal, i.e. into Skarn's log as well.
pub const STDERR_ENV: &str = "SKARN_PORTAL_LOG_STDERR";

/// The syslog identifier of the journald records.
const SYSLOG_IDENTIFIER: &str = "xdg-desktop-portal-skarn";

/// The filter of the command-line tools that need no Skarn (`permissions`): what goes wrong.
const TOOL_FILTER: &str = "warn";

/// The filter for `SKARN_PORTAL_LOG = value` (`None` when unset or not UTF-8): the parsed
/// directives, or the default plus a warning to log once the subscriber exists when they do not
/// parse.
fn filter(value: Option<&str>) -> (EnvFilter, Option<String>) {
    filter_or(value, DEFAULT_FILTER)
}

/// [`filter`] with `default` in place of [`DEFAULT_FILTER`].
fn filter_or(value: Option<&str>, default: &str) -> (EnvFilter, Option<String>) {
    let Some(value) = value.filter(|value| !value.trim().is_empty()) else {
        return (EnvFilter::new(default), None);
    };
    match EnvFilter::try_new(value) {
        Ok(filter) => (filter, None),
        Err(err) => (
            EnvFilter::new(default),
            Some(format!(
                "{FILTER_ENV}={value:?} is not a valid filter ({err}); using {default:?}"
            )),
        ),
    }
}

/// What [`init`] set up, for the startup log line.
pub struct Logging {
    /// Keeps the file writer thread alive; dropping it flushes and stops file logging.
    _guard: Option<WorkerGuard>,
    /// The log directory when the file layer is active.
    pub log_dir: Option<PathBuf>,
    /// Whether journald accepted the connection.
    pub journald: bool,
    /// Whether records also go to stderr.
    pub stderr: bool,
    /// Problems met while setting up the optional layers (logged once the subscriber exists).
    pub warnings: Vec<String>,
}

/// Installs the `tracing` subscriber: journald and the daily file unless unavailable, stderr
/// when it is a terminal or [`STDERR_ENV`] is set. The returned value must live until the
/// process is about to exit so that the file layer keeps flushing.
///
/// The file layer starts a writer thread, so this must not run before the Wayland connection
/// is taken from the environment (see `connect` in `main.rs`).
pub fn init() -> Logging {
    let (filter, filter_warning) = filter(std::env::var(FILTER_ENV).ok().as_deref());
    let terminal = std::io::stderr().is_terminal();
    let mut logging = Logging {
        _guard: None,
        log_dir: None,
        journald: false,
        stderr: terminal || crate::env_flag(STDERR_ENV),
        warnings: filter_warning.into_iter().collect(),
    };

    // Colours only for a terminal: in Skarn's log they would be escape sequences.
    let stderr = logging.stderr.then(|| {
        tracing_subscriber::fmt::layer()
            .compact()
            .with_ansi(terminal)
            .with_writer(std::io::stderr)
    });

    let journald = match tracing_journald::layer() {
        Ok(layer) => {
            logging.journald = true;
            Some(layer.with_syslog_identifier(SYSLOG_IDENTIFIER.into()))
        }
        Err(err) => {
            logging.warnings.push(format!("journald logging disabled: {err}"));
            None
        }
    };

    let file = match paths::state_dir() {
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

/// Installs the `tracing` subscriber of the command-line tools that need no Skarn
/// (`permissions`): stderr alone, warnings and errors unless [`FILTER_ENV`] says otherwise.
/// They run from a terminal, at the user's word; their records belong neither in journald nor
/// in the portal's log file, where they would read as the running portal's.
pub fn init_tool() {
    let (filter, warning) = filter_or(std::env::var(FILTER_ENV).ok().as_deref(), TOOL_FILTER);
    let stderr = tracing_subscriber::fmt::layer()
        .compact()
        .without_time()
        .with_target(false)
        .with_ansi(std::io::stderr().is_terminal())
        .with_writer(std::io::stderr);
    tracing_subscriber::registry().with(filter).with(stderr).init();
    if let Some(warning) = warning {
        tracing::warn!("{warning}");
    }
}

/// Creates the log directory and a non-blocking, daily-rotated `portal.<date>.log` writer with
/// a `portal.log` symlink to the current file.
fn open_log_file(dir: &Path) -> Result<(tracing_appender::non_blocking::NonBlocking, WorkerGuard), String> {
    std::fs::create_dir_all(dir).map_err(|err| format!("cannot create the directory: {err}"))?;
    let appender = tracing_appender::rolling::RollingFileAppender::builder()
        .rotation(tracing_appender::rolling::Rotation::DAILY)
        .filename_prefix("portal")
        .filename_suffix("log")
        .latest_symlink("portal.log")
        .build(dir)
        .map_err(|err| format!("cannot open the log file: {err}"))?;
    Ok(tracing_appender::non_blocking(appender))
}

/// Sends panics through `tracing` before the default hook prints them.
///
/// The default hook's message goes to stderr, which is Skarn's log pipe; with this the panic,
/// with a backtrace, is also in journald and the portal's log file, next to the records that
/// led up to it.
pub fn install_panic_hook() {
    let default = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let backtrace = std::backtrace::Backtrace::force_capture();
        tracing::error!("panic: {info}\nbacktrace:\n{backtrace}");
        default(info);
    }));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_filters_parse() {
        assert!(EnvFilter::try_new(DEFAULT_FILTER).is_ok());
        assert!(EnvFilter::try_new(TOOL_FILTER).is_ok());
        let (filter_, warning) = filter_or(None, TOOL_FILTER);
        assert!(warning.is_none());
        assert_eq!(filter_.to_string(), EnvFilter::new(TOOL_FILTER).to_string());
    }

    #[test]
    fn malformed_filter_falls_back_with_a_warning() {
        let (filter_, warning) = filter(None);
        assert!(warning.is_none());
        assert_eq!(filter_.to_string(), EnvFilter::new(DEFAULT_FILTER).to_string());
        let (_, warning) = filter(Some("  "));
        assert!(warning.is_none());
        // `EnvFilter`'s Display orders directives by specificity, so compare normalised forms.
        let (filter_, warning) = filter(Some("warn,xdg_desktop_portal_skarn=trace"));
        assert!(warning.is_none());
        assert_eq!(
            filter_.to_string(),
            EnvFilter::new("warn,xdg_desktop_portal_skarn=trace").to_string()
        );
        let (filter_, warning) = filter(Some("xdg_desktop_portal_skarn=notalevel"));
        let warning = warning.expect("a malformed filter warns");
        assert!(warning.contains(FILTER_ENV), "{warning}");
        assert_eq!(filter_.to_string(), EnvFilter::new(DEFAULT_FILTER).to_string());
    }
}
