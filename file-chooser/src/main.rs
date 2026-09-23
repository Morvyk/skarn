//! skarn-file-chooser: the file dialog xdg-desktop-portal-skarn runs for FileChooser calls.
//!
//! Usage:
//!   skarn-file-chooser                    answer the request on stdin with the dialog
//!   skarn-file-chooser --request FILE|-   read the request from FILE instead (`-`: stdin)
//!   skarn-file-chooser --check            check the request and answer "cancelled", no window
//!   skarn-file-chooser --version
//!
//! The portal runs it without arguments (contract §4.1): the request ([`ipc::Request`]) comes
//! on stdin, which the portal closes after writing it, and the answer is exactly one JSON line
//! on stdout. Nothing else is ever written there, and only that line decides the portal's
//! reply. Logs go to stderr, which ends in Skarn's log, filtered by `SKARN_FILE_CHOOSER_LOG`
//! (`RUST_LOG` syntax; `RUST_LOG` itself is Skarn's, inherited, and not read). The exit status
//! is for that log only:
//!
//! * 0: the response line was written;
//! * 1: the request was unreadable or invalid (the line is a response 2 with the reason);
//! * 2: the dialog could not start (response 2);
//! * 3: stdout could not be written, i.e. the portal is gone (no line);
//! * 101: a panic (response 2, unless a line was written before).
//!
//! Cancelling is a SIGTERM from the portal, deliberately without a handler: the process ends
//! and writes nothing.

use std::ffi::OsString;
use std::fs::File;
use std::io::{self, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, Ordering};

use skarn_file_chooser::ipc::{self, Request, RequestError, Response, Warning};
use tracing::{error, info, warn};
use tracing_subscriber::EnvFilter;

// The dialog's parts. Until the dialog itself is written, only their unit tests use them.
#[cfg_attr(not(test), allow(dead_code))]
mod icons;
#[cfg_attr(not(test), allow(dead_code))]
mod mime;
#[cfg_attr(not(test), allow(dead_code))]
mod model;
#[cfg_attr(not(test), allow(dead_code))]
mod places;
#[cfg_attr(not(test), allow(dead_code))]
mod scan;
#[cfg_attr(not(test), allow(dead_code))]
mod state_store;
#[cfg_attr(not(test), allow(dead_code))]
mod theme;

/// The log filter used when `SKARN_FILE_CHOOSER_LOG` is unset.
const DEFAULT_LOG_FILTER: &str = "warn,skarn_file_chooser=info";

/// How many sanitising changes are logged one by one; the rest are counted. A hostile request
/// can cause thousands.
const LOGGED_WARNINGS: usize = 16;

const USAGE: &str = "usage: skarn-file-chooser [--request FILE|-] [--check] [--version]";

/// Set when the response line is claimed, before it is written: whoever comes later (another
/// finish path, the panic hook) writes nothing, so stdout never carries a second line.
static RESPONDED: AtomicBool = AtomicBool::new(false);

/// Set when writing the response line failed.
static STDOUT_FAILED: AtomicBool = AtomicBool::new(false);

/// The exit statuses besides a panic's 101.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Status {
    Responded = 0,
    BadRequest = 1,
    NoDialog = 2,
    NoStdout = 3,
}

/// `status`, or [`Status::NoStdout`] if the response line could not be written.
fn exit_code(status: Status) -> ExitCode {
    let status = if STDOUT_FAILED.load(Ordering::SeqCst) {
        Status::NoStdout
    } else {
        status
    };
    ExitCode::from(status as u8)
}

/// Writes `response` as the one line on stdout, if no line was written before.
fn respond(response: &Response) {
    if RESPONDED.swap(true, Ordering::SeqCst) {
        return;
    }
    if let Err(err) = response.write_line(io::stdout().lock()) {
        STDOUT_FAILED.store(true, Ordering::SeqCst);
        error!("cannot write the response: {err}");
    }
}

/// The filter for `SKARN_FILE_CHOOSER_LOG = value` (`None` when unset or empty): the parsed
/// directives, or the default plus a warning to log once the subscriber exists when they do
/// not parse.
fn log_filter(value: Option<&str>) -> (EnvFilter, Option<String>) {
    let Some(value) = value.filter(|value| !value.trim().is_empty()) else {
        return (EnvFilter::new(DEFAULT_LOG_FILTER), None);
    };
    match EnvFilter::try_new(value) {
        Ok(filter) => (filter, None),
        Err(err) => (
            EnvFilter::new(DEFAULT_LOG_FILTER),
            Some(format!(
                "SKARN_FILE_CHOOSER_LOG={value:?} is not a valid filter ({err}); using {DEFAULT_LOG_FILTER:?}"
            )),
        ),
    }
}

/// Logs to stderr, without times (the lines end in Skarn's log, which has its own) and without
/// colours unless stderr is a terminal.
fn init_logging() {
    let value = std::env::var("SKARN_FILE_CHOOSER_LOG").ok();
    let (filter, warning) = log_filter(value.as_deref());
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(io::stderr)
        .with_ansi(io::stderr().is_terminal())
        .without_time()
        .compact()
        .init();
    if let Some(warning) = warning {
        warn!("{warning}");
    }
}

/// Answers response 2 before a panic ends the process, and lets every panic end it.
///
/// The portal replies to the application when a line arrives, or with an error only once the
/// process is gone, so the line goes out first. A panic on another thread than the main one
/// would otherwise leave a dialog on screen whose answer can no longer be delivered, so every
/// panic exits with 101, the status of a panic on the main thread.
fn install_panic_hook() {
    let default = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let message = format!("the file chooser panicked: {}", panic_message(info));
        respond(&Response::error(message));
        default(info);
        std::process::exit(101);
    }));
}

/// The message and place of a panic.
fn panic_message(info: &std::panic::PanicHookInfo<'_>) -> String {
    let payload = info.payload();
    let message = payload
        .downcast_ref::<&str>()
        .copied()
        .or_else(|| payload.downcast_ref::<String>().map(String::as_str))
        .unwrap_or("(no message)");
    match info.location() {
        Some(location) => format!("{message} at {location}"),
        None => message.to_owned(),
    }
}

/// What the command line asks for.
#[derive(Debug, PartialEq, Eq)]
enum Command {
    /// Answer a request read from `request` (`None`: stdin): with the dialog, or with
    /// "cancelled" and no window when `check`.
    Answer {
        request: Option<PathBuf>,
        check: bool,
    },
    Version,
    Help,
}

fn parse_args(args: impl IntoIterator<Item = OsString>) -> Result<Command, String> {
    let mut request = None;
    let mut check = false;
    let mut args = args.into_iter();
    while let Some(arg) = args.next() {
        match arg.to_str() {
            Some("--check") => check = true,
            Some("--request") => {
                let path = args.next().ok_or("--request needs a file name, or - for stdin")?;
                request = (path != "-").then(|| PathBuf::from(path));
            }
            Some("--version") => return Ok(Command::Version),
            Some("--help" | "-h") => return Ok(Command::Help),
            _ => return Err(format!("unknown argument {arg:?}")),
        }
    }
    Ok(Command::Answer { request, check })
}

/// Reads, parses and sanitises the request from `path` (`None`: stdin).
fn read_request(path: Option<&Path>) -> Result<Request, RequestError> {
    let request = match path {
        None => Request::read_from(io::stdin().lock())?,
        Some(path) => Request::read_from(File::open(path).map_err(RequestError::Read)?)?,
    };
    let (request, warnings) = request.sanitize()?;
    log_warnings(&warnings);
    Ok(request)
}

fn log_warnings(warnings: &[Warning]) {
    for warning in warnings.iter().take(LOGGED_WARNINGS) {
        warn!("request sanitised: {warning}");
    }
    if warnings.len() > LOGGED_WARNINGS {
        warn!("request sanitised: {} more changes", warnings.len() - LOGGED_WARNINGS);
    }
}

/// Whether a Wayland connection is on offer: `WAYLAND_SOCKET` (the dialog socket the portal
/// hands down) or `WAYLAND_DISPLAY` (the fallback). Checked before the dialog starts, whose
/// event loop would panic without either.
fn has_wayland_display() -> bool {
    ["WAYLAND_SOCKET", "WAYLAND_DISPLAY"]
        .into_iter()
        .any(|name| std::env::var_os(name).is_some_and(|value| !value.is_empty()))
}

/// Shows the dialog for `request`; the dialog writes the answer with [`respond`]. An error
/// means it could not start.
// The dialog is not written yet: until it is, every request that gets this far ends here.
fn run_dialog(_request: Request) -> Result<(), String> {
    Err("this build of skarn-file-chooser has no dialog".into())
}

fn main() -> ExitCode {
    init_logging();
    install_panic_hook();

    let (source, check) = match parse_args(std::env::args_os().skip(1)) {
        Ok(Command::Answer { request, check }) => (request, check),
        Ok(Command::Version) => {
            let version = format!(
                "skarn-file-chooser {} (IPC version {})",
                env!("CARGO_PKG_VERSION"),
                ipc::IPC_VERSION
            );
            let _ = writeln!(io::stdout(), "{version}");
            return ExitCode::SUCCESS;
        }
        Ok(Command::Help) => {
            let _ = writeln!(io::stderr(), "{USAGE}");
            return ExitCode::SUCCESS;
        }
        Err(err) => {
            let _ = writeln!(io::stderr(), "{err}\n{USAGE}");
            respond(&Response::error(err));
            return exit_code(Status::BadRequest);
        }
    };

    let request = match read_request(source.as_deref()) {
        Ok(request) => request,
        Err(err) => {
            error!("{err}");
            respond(&Response::error(err.to_string()));
            return exit_code(Status::BadRequest);
        }
    };
    info!(
        kind = request.kind.as_str(),
        app_id = request.app_id.as_str(),
        parent_app_id = request.context.parent_app_id.as_deref().unwrap_or_default(),
        parent_window = request.parent_window.as_str(),
        handle = request.handle.as_str(),
        "request"
    );

    if check {
        // The request as the dialog would get it, and no dialog. A closed stderr is no reason
        // to fail (`eprintln!` would panic).
        let json = serde_json::to_string_pretty(&request).expect("a request always serialises");
        let _ = writeln!(io::stderr(), "{json}");
        respond(&Response::cancelled());
        return exit_code(Status::Responded);
    }

    if !has_wayland_display() {
        let message = "no Wayland display: neither WAYLAND_SOCKET nor WAYLAND_DISPLAY is set";
        error!("{message}");
        respond(&Response::error(message));
        return exit_code(Status::NoDialog);
    }

    let result = run_dialog(request);
    if let Err(err) = &result {
        error!("the dialog could not start: {err}");
    }
    if RESPONDED.load(Ordering::SeqCst) {
        return exit_code(Status::Responded);
    }
    let message = result
        .err()
        .unwrap_or_else(|| "the dialog ended without an answer".into());
    respond(&Response::error(message));
    exit_code(Status::NoDialog)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(args: &[&str]) -> Result<Command, String> {
        parse_args(args.iter().map(OsString::from))
    }

    #[test]
    fn command_line() {
        assert_eq!(
            args(&[]),
            Ok(Command::Answer {
                request: None,
                check: false
            })
        );
        assert_eq!(
            args(&["--check"]),
            Ok(Command::Answer {
                request: None,
                check: true
            })
        );
        assert_eq!(
            args(&["--request", "r.json", "--check"]),
            Ok(Command::Answer {
                request: Some("r.json".into()),
                check: true
            })
        );
        assert_eq!(
            args(&["--request", "-"]),
            Ok(Command::Answer {
                request: None,
                check: false
            })
        );
        assert_eq!(args(&["--check", "--version"]), Ok(Command::Version));
        assert_eq!(args(&["-h"]), Ok(Command::Help));
        assert!(args(&["--request"]).is_err());
        assert_eq!(args(&["--verbose"]), Err("unknown argument \"--verbose\"".into()));
    }

    /// Makes [`panicking_child`] panic.
    const PANIC_CHILD: &str = "SKARN_FILE_CHOOSER_TEST_PANIC_CHILD";

    /// The panic hook, in a child process: this test binary run again on [`panicking_child`]
    /// alone, which panics on a thread of the test harness, not the main thread.
    #[test]
    fn a_panic_answers_with_an_error_and_status_101() {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["tests::panicking_child", "--exact", "--ignored"])
            .env(PANIC_CHILD, "1")
            .output()
            .unwrap();
        assert_eq!(
            output.status.code(),
            Some(101),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        // The harness writes its own lines to stdout around the answer.
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert_eq!(stdout.matches("{\"version\"").count(), 1, "{stdout}");
        let start = stdout.find("{\"version\"").unwrap();
        let line = stdout[start..].lines().next().unwrap();
        let response = Response::from_json(line.as_bytes()).unwrap();
        assert_eq!(response.response, Response::OTHER);
        let error = response.error.unwrap();
        assert!(error.starts_with("the file chooser panicked: boom at "), "{error}");
    }

    #[test]
    #[ignore = "the child process of a_panic_answers_with_an_error_and_status_101"]
    fn panicking_child() {
        if std::env::var_os(PANIC_CHILD).is_none() {
            return;
        }
        install_panic_hook();
        panic!("boom");
    }

    #[test]
    fn malformed_log_filters_fall_back_with_a_warning() {
        let (_, warning) = log_filter(None);
        assert!(warning.is_none());
        let (_, warning) = log_filter(Some(" "));
        assert!(warning.is_none());
        let (filter, warning) = log_filter(Some("debug"));
        assert!(warning.is_none());
        assert_eq!(filter.to_string(), EnvFilter::new("debug").to_string());
        let (filter, warning) = log_filter(Some("skarn_file_chooser=loud"));
        let warning = warning.expect("a malformed filter warns");
        assert!(warning.contains("SKARN_FILE_CHOOSER_LOG"), "{warning}");
        assert_eq!(filter.to_string(), EnvFilter::new(DEFAULT_LOG_FILTER).to_string());
    }
}
