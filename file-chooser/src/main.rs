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
//!
//! `SKARN_FC_TRACE_STARTUP=1` logs when each step from `main` to the window's first frame was
//! done ([`Startup`]); `file-chooser/bench-startup.sh` measures the dialog with it.

use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io::{self, IsTerminal, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::OnceLock;
use std::thread;
use std::time::{Duration, Instant};

use skarn_file_chooser::ipc::{self, Request, RequestError, Response, Warning};
use tracing::{error, info, warn};
use tracing_subscriber::EnvFilter;

mod app;
mod icons;
mod mime;
mod model;
mod places;
mod scan;
mod state_store;
mod theme;
mod view;
mod watch;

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

/// When `main` started: the zero of the startup trace, set only while the trace is on.
static TRACE_START: OnceLock<Instant> = OnceLock::new();

/// The steps of the startup trace logged so far, a bit each ([`Startup::bit`]).
static TRACED: AtomicU8 = AtomicU8::new(0);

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

/// A step on the way to the first frame. With `SKARN_FC_TRACE_STARTUP=1` each is logged once,
/// at info, with when it was done in milliseconds since `main` started: where the time to the
/// first frame goes, whose budget is 60 ms (04 §15).
#[derive(Clone, Copy, Debug)]
pub enum Startup {
    /// The request was read and checked.
    Request,
    /// The dialog is ready to show: its theme, memory, MIME database and places are loaded,
    /// and its first folder is being read.
    Prepared,
    /// iced has connected to the compositor; the window is opened next.
    Connected,
    /// The system fonts are loaded, which took the prewarm thread this long.
    Fonts(Duration),
    /// The first folder is listed, with this many rows.
    Listed(usize),
    /// The first frame is drawn and presented; its drawing began at this instant.
    FirstFrame(Instant),
}

impl Startup {
    const FIRST_FRAME: u8 = 1 << 5;

    fn bit(self) -> u8 {
        match self {
            Startup::Request => 1,
            Startup::Prepared => 1 << 1,
            Startup::Connected => 1 << 2,
            Startup::Fonts(_) => 1 << 3,
            Startup::Listed(_) => 1 << 4,
            Startup::FirstFrame(_) => Startup::FIRST_FRAME,
        }
    }

    /// The trace's line for the step, done at `now`, the trace having started at `start`.
    fn line(self, start: Instant, now: Instant) -> String {
        let ms = |at: Instant| at.saturating_duration_since(start).as_secs_f64() * 1000.0;
        let at = ms(now);
        match self {
            Startup::Request => format!("startup: request read at {at:.1} ms"),
            Startup::Prepared => format!("startup: dialog prepared at {at:.1} ms"),
            Startup::Connected => format!("startup: connected at {at:.1} ms"),
            Startup::Fonts(took) => {
                let took = took.as_secs_f64() * 1000.0;
                format!("startup: fonts loaded at {at:.1} ms, in {took:.1} ms")
            }
            Startup::Listed(rows) => format!("startup: first folder listed at {at:.1} ms, {rows} rows"),
            Startup::FirstFrame(drawn) => {
                let drawn = ms(drawn);
                format!("startup: first frame at {at:.1} ms, drawn from {drawn:.1} ms")
            }
        }
    }
}

/// Turns the startup trace on, counting from `start`, when `SKARN_FC_TRACE_STARTUP` is set to
/// anything but `0`.
fn start_trace(start: Instant) {
    let value = std::env::var_os("SKARN_FC_TRACE_STARTUP");
    if value.is_some_and(|value| !value.is_empty() && value != "0") {
        let _ = TRACE_START.set(start);
    }
}

/// Logs `step` of the startup trace, if the trace is on and the step was not logged before.
pub fn trace_startup(step: Startup) {
    let Some(&start) = TRACE_START.get() else {
        return;
    };
    if TRACED.fetch_or(step.bit(), Ordering::Relaxed) & step.bit() == 0 {
        info!("{}", step.line(start, Instant::now()));
    }
}

/// Whether the startup trace waits for the first frame, which the dialog then watches for.
pub fn trace_awaits_first_frame() -> bool {
    TRACE_START.get().is_some() && TRACED.load(Ordering::Relaxed) & Startup::FIRST_FRAME == 0
}

/// Loads the system fonts on a thread of their own, while the request is read, the dialog is
/// prepared and iced connects to the compositor (04 §4.5): the first frame cannot be laid out
/// without them, and they take longer than all of that together.
///
/// The thread runs while iced's Wayland connection takes `WAYLAND_SOCKET` out of the
/// environment, so it may read the environment only through std, whose lock keeps the two
/// apart (contract §4.1). It does: cosmic-text (and sys-locale in it), fontdb and
/// fontconfig-parser are Rust through and through, and call no C that reads the environment.
fn prewarm_fonts() {
    let prewarm = thread::Builder::new().name("fonts".into()).spawn(|| {
        let start = Instant::now();
        let _ = iced::advanced::graphics::text::font_system();
        trace_startup(Startup::Fonts(start.elapsed()));
    });
    if let Err(err) = prewarm {
        // The first frame loads them instead.
        warn!("cannot load the fonts ahead of the window: {err}");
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

/// Checks that the dialog can reach a compositor, before iced tries to: iced panics when it
/// cannot connect, and a dialog without a compositor is status 2, not a panic's 101.
///
/// The check goes as wayland-client's `connect_to_env` will. `socket` (`WAYLAND_SOCKET`) wins
/// whenever it is set: the dialog socket the portal hands down, which must be an open socket.
/// Otherwise `display` (`WAYLAND_DISPLAY`, the fallback) names the compositor's socket, absolute
/// or in `runtime_dir` (`XDG_RUNTIME_DIR`), which must take a connection: a socket left behind by
/// a compositor that died takes none. The compositor sees that connection come and go.
fn check_wayland(socket: Option<&OsStr>, display: Option<&OsStr>, runtime_dir: Option<&OsStr>) -> Result<(), String> {
    if let Some(socket) = socket {
        let fd = socket
            .to_str()
            .and_then(|fd| fd.parse::<i32>().ok())
            .filter(|&fd| fd >= 0)
            .ok_or_else(|| format!("WAYLAND_SOCKET={socket:?} is not a file descriptor"))?;
        // What the descriptor is open on, as /proc names it: `socket:[<inode>]` for a socket.
        return match std::fs::read_link(format!("/proc/self/fd/{fd}")) {
            Ok(target) if target.to_str().is_some_and(|target| target.starts_with("socket:")) => Ok(()),
            Ok(target) => Err(format!("WAYLAND_SOCKET={fd} is not a socket but {}", target.display())),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Err(format!("WAYLAND_SOCKET={fd} is not open")),
            // No /proc to ask: wayland-client finds out.
            Err(_) => Ok(()),
        };
    }
    let Some(display) = display.filter(|display| !display.is_empty()) else {
        return Err("no Wayland display: neither WAYLAND_SOCKET nor WAYLAND_DISPLAY is set".into());
    };
    let path = Path::new(display);
    let path = match runtime_dir.map(Path::new) {
        _ if path.is_absolute() => path.to_owned(),
        Some(dir) if dir.is_absolute() => dir.join(path),
        _ => return Err(format!("WAYLAND_DISPLAY={display:?} needs an absolute XDG_RUNTIME_DIR")),
    };
    UnixStream::connect(&path)
        .map(drop)
        .map_err(|err| format!("cannot connect to the Wayland display {}: {err}", path.display()))
}

/// Shows the dialog for `request`; the dialog writes the answer with [`respond`]. An error
/// means it could not start.
fn run_dialog(request: Request) -> Result<(), String> {
    app::run(request).map_err(|err| err.to_string())
}

fn main() -> ExitCode {
    let start = Instant::now();
    init_logging();
    install_panic_hook();
    start_trace(start);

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
    if !check {
        prewarm_fonts();
    }

    let request = match read_request(source.as_deref()) {
        Ok(request) => request,
        Err(err) => {
            error!("{err}");
            respond(&Response::error(err.to_string()));
            return exit_code(Status::BadRequest);
        }
    };
    trace_startup(Startup::Request);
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

    let wayland = check_wayland(
        std::env::var_os("WAYLAND_SOCKET").as_deref(),
        std::env::var_os("WAYLAND_DISPLAY").as_deref(),
        std::env::var_os("XDG_RUNTIME_DIR").as_deref(),
    );
    if let Err(message) = wayland {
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

    fn os(value: &str) -> Option<&OsStr> {
        Some(OsStr::new(value))
    }

    #[test]
    fn the_dialog_socket_must_be_an_open_socket() {
        use std::os::fd::AsRawFd;

        let (socket, _peer) = UnixStream::pair().unwrap();
        let fd = socket.as_raw_fd().to_string();
        // The socket is taken whatever WAYLAND_DISPLAY says, as wayland-client takes it.
        assert_eq!(check_wayland(os(&fd), os("wayland-none"), None), Ok(()));

        let file = File::open(env!("CARGO_MANIFEST_DIR")).unwrap();
        let fd = file.as_raw_fd();
        let error = check_wayland(os(&fd.to_string()), None, None).unwrap_err();
        assert!(
            error.starts_with(&format!("WAYLAND_SOCKET={fd} is not a socket but /")),
            "{error}"
        );

        // No descriptor can be this high.
        let error = check_wayland(os("2147483647"), None, None).unwrap_err();
        assert_eq!(error, "WAYLAND_SOCKET=2147483647 is not open");
        for socket in ["", "three", "-1"] {
            let error = check_wayland(os(socket), os("wayland-0"), os("/run/user/1000")).unwrap_err();
            assert!(error.ends_with("is not a file descriptor"), "{error}");
        }
    }

    #[test]
    fn the_display_must_take_a_connection() {
        use std::os::unix::net::UnixListener;

        let dir = tempfile::tempdir().unwrap();
        let runtime_dir = dir.path().as_os_str();
        let _compositor = UnixListener::bind(dir.path().join("wayland-7")).unwrap();
        assert_eq!(check_wayland(None, os("wayland-7"), Some(runtime_dir)), Ok(()));
        let absolute = dir.path().join("wayland-7");
        assert_eq!(check_wayland(None, Some(absolute.as_os_str()), None), Ok(()));

        let error = check_wayland(None, os("wayland-8"), Some(runtime_dir)).unwrap_err();
        assert!(error.starts_with("cannot connect to the Wayland display /"), "{error}");
        assert!(error.contains("wayland-8: "), "{error}");
        // What a compositor that died leaves behind: the socket, with nobody listening.
        drop(UnixListener::bind(dir.path().join("wayland-9")).unwrap());
        assert!(check_wayland(None, os("wayland-9"), Some(runtime_dir)).is_err());

        for runtime_dir in [None, os("run/user/1000")] {
            let error = check_wayland(None, os("wayland-7"), runtime_dir).unwrap_err();
            assert_eq!(error, "WAYLAND_DISPLAY=\"wayland-7\" needs an absolute XDG_RUNTIME_DIR");
        }
        for display in [None, os("")] {
            let error = check_wayland(None, display, Some(runtime_dir)).unwrap_err();
            assert!(
                error.contains("WAYLAND_SOCKET") && error.contains("WAYLAND_DISPLAY"),
                "{error}"
            );
        }
    }

    #[test]
    fn startup_steps_are_told_apart() {
        let start = Instant::now();
        let at = |ms: u64| start + Duration::from_micros(ms * 1000 + 250);
        let steps = [
            Startup::Request,
            Startup::Prepared,
            Startup::Connected,
            Startup::Fonts(Duration::from_millis(12)),
            Startup::Listed(100_000),
            Startup::FirstFrame(at(30)),
        ];
        let bits = steps.iter().fold(0, |bits, step| {
            assert_eq!(bits & step.bit(), 0, "{step:?}");
            bits | step.bit()
        });
        assert_eq!(bits, 0b11_1111);
        assert_eq!(
            steps[3].line(start, at(14)),
            "startup: fonts loaded at 14.2 ms, in 12.0 ms"
        );
        assert_eq!(
            steps[4].line(start, at(95)),
            "startup: first folder listed at 95.2 ms, 100000 rows"
        );
        assert_eq!(
            steps[5].line(start, at(33)),
            "startup: first frame at 33.2 ms, drawn from 30.2 ms"
        );
    }

    /// The `.desktop` file Skarn finds the dialog's titlebar icon through, by its app id.
    #[test]
    fn the_desktop_file_names_the_dialog() {
        let entry = include_str!("../../data/skarn-file-chooser.desktop");
        let mut lines = entry.lines().filter(|line| !line.is_empty() && !line.starts_with('#'));
        assert_eq!(lines.next(), Some("[Desktop Entry]"));
        let keys: Vec<(&str, &str)> = lines.map(|line| line.split_once('=').expect(line)).collect();
        let key = |name| keys.iter().find(|(key, _)| *key == name).map(|&(_, value)| value);
        assert_eq!(key("Type"), Some("Application"));
        assert_eq!(key("Exec"), Some("skarn-file-chooser"));
        assert_eq!(key("StartupWMClass"), Some(app::APP_ID));
        assert_eq!(key("NoDisplay"), Some("true"));
        assert!(key("Icon").is_some_and(|icon| !icon.is_empty()));
    }
}

/// The dialog on a folder of 100 000 files, without a window (04 §15: the list stays smooth,
/// and the dialog under 60 MB of resident memory). It loads what the dialog loads before its
/// window (the system fonts, MIME database and places), reads the folder with the dialog's scan
/// and hands the batches to the dialog as they come, then draws frames scrolling through the list
/// with the dialog's renderer, at scale 1 and 2, and reports the times and this process's
/// resident memory (`/proc/self/status`). A frame is built, laid out, drawn and rasterised whole,
/// as the first frame is; a window's later frames rasterise only what changed. The peak up to the
/// frames at scale 1 must stay under 60 MiB. Those at scale 2 are only reported: their pixels
/// take four times the memory, about what a window at scale 2 keeps in its buffers.
///
/// `file-chooser/bench-startup.sh` runs it in the release profile; by hand,
/// `cargo test --release -p skarn-file-chooser --bin skarn-file-chooser a_large_folder -- --ignored
/// --nocapture`. It fills a temporary folder unless `SKARN_FC_BENCH_DIR` names one to read.
#[cfg(test)]
mod bench {
    use std::sync::Arc;

    use iced::advanced::renderer::{Headless, Style};
    use iced::advanced::widget::operation::scrollable::{scroll_to, AbsoluteOffset};
    use iced::futures::executor::block_on;
    use iced::futures::StreamExt;
    use iced::theme::Base;
    use iced::{mouse, Size};
    use iced_test::runtime::user_interface::{Cache, UserInterface};
    use skarn_file_chooser::ipc::{FsPath, RequestKind};

    use super::*;
    use crate::app::{App, Message};
    use crate::mime::MimeDb;
    use crate::model::fsprobe::RealFs;
    use crate::model::{Effect, Env, Model, ROW_HEIGHT};
    use crate::places::Places;
    use crate::scan::{self, ScanEvent};
    use crate::state_store::AppMemory;
    use crate::view;

    /// How many entries the folder made for the benchmark holds.
    const FILES: usize = 100_000;

    /// The resident memory limit with such a folder, in MiB (04 §15).
    const MAX_RSS: f64 = 60.0;

    /// How many frames are drawn scrolling from each of three places in the list.
    const FRAMES: usize = 40;

    /// Fills `dir` with `count` entries: empty files of a few types, and a folder in a hundred.
    fn fill(dir: &Path, count: usize) {
        const EXTENSIONS: [&str; 6] = ["txt", "png", "rs", "pdf", "tar.gz", "md"];
        for i in 0..count {
            if i % 100 == 0 {
                std::fs::create_dir(dir.join(format!("folder-{i:06}"))).unwrap();
            } else {
                let extension = EXTENSIONS[i % EXTENSIONS.len()];
                File::create(dir.join(format!("file-{i:06}.{extension}"))).unwrap();
            }
        }
    }

    /// This process's resident memory, now and at its peak, in MiB.
    fn memory() -> (f64, f64) {
        let status = std::fs::read_to_string("/proc/self/status").unwrap();
        let mib = |key: &str| {
            let line = status.lines().find_map(|line| line.strip_prefix(key)).unwrap();
            line.trim().trim_end_matches(" kB").parse::<f64>().unwrap() / 1024.0
        };
        (mib("VmRSS:"), mib("VmHWM:"))
    }

    fn ms(duration: Duration) -> f64 {
        duration.as_secs_f64() * 1000.0
    }

    /// The median and the longest of `times`, in milliseconds.
    fn spread(times: &mut [Duration]) -> (f64, f64) {
        times.sort();
        (ms(times[times.len() / 2]), ms(times[times.len() - 1]))
    }

    #[test]
    #[ignore = "a benchmark (100 000 files): bench-startup.sh runs it"]
    fn a_large_folder() {
        let made;
        let dir = match std::env::var_os("SKARN_FC_BENCH_DIR") {
            Some(dir) => PathBuf::from(dir),
            None => {
                made = tempfile::tempdir().unwrap();
                fill(made.path(), FILES);
                made.path().to_owned()
            }
        };
        let (start_rss, _) = memory();

        // What the dialog loads before its window.
        let start = Instant::now();
        let _ = iced::advanced::graphics::text::font_system();
        let fonts = start.elapsed();
        let start = Instant::now();
        let mime = Arc::new(MimeDb::load());
        let (model, effects) = {
            let mut request = Request::new(RequestKind::OpenFile);
            request.options.current_folder = Some(FsPath::Utf8(dir.to_str().unwrap().to_owned()));
            let env = Env {
                home: dirs::home_dir().unwrap_or_else(|| PathBuf::from("/")),
                places: Places::load(),
                mime: Arc::clone(&mime),
                fs: Box::new(RealFs),
            };
            Model::new(&request, env, &AppMemory::default())
        };
        let prepared = start.elapsed();
        let generation = effects
            .iter()
            .find_map(|effect| match effect {
                Effect::StartScan {
                    dir: scanned,
                    generation,
                } if *scanned == dir => Some(*generation),
                _ => None,
            })
            .expect("the folder is read");
        // The scan is started here instead, and its batches handed on as they come.
        let mut app = App::for_tests(model, Vec::new(), Arc::clone(&mime), |_| {});
        let (prepared_rss, _) = memory();

        let start = Instant::now();
        let cancel = Arc::new(AtomicBool::new(false));
        let mut events = scan::spawn(dir.clone(), Arc::clone(&mime), generation, cancel);
        let mut first_batch = None;
        let mut updates = Vec::new();
        loop {
            let event = block_on(events.next()).expect("the scan ends with Done");
            let update = Instant::now();
            let done = match event {
                ScanEvent::Batch(generation, entries) => {
                    first_batch.get_or_insert(start.elapsed());
                    app.send(Message::ScanBatch(generation, entries));
                    false
                }
                ScanEvent::Done(generation, result) => {
                    assert_eq!(result, Ok(()));
                    app.send(Message::ScanDone(generation, result));
                    true
                }
            };
            updates.push(update.elapsed());
            if done {
                break;
            }
        }
        let listed = start.elapsed();
        let rows = app.model().rows().len();
        let (listed_rss, _) = memory();

        // The renderer's SVG images load the system fonts again, into a database of their own,
        // on the UI thread when the first frame draws them: what that costs.
        let start = Instant::now();
        let mut svg_fonts = iced::advanced::graphics::text::cosmic_text::fontdb::Database::new();
        svg_fonts.load_system_fonts();
        let svg_fonts = (start.elapsed(), svg_fonts.len());

        // Frames, the first alone: it rasterises the icons and shapes every text for the first
        // time, and loads those fonts.
        let theme = app.iced_theme();
        let base = theme.base();
        let style = Style {
            text_color: base.text_color,
        };
        let window = app.model().window_size();
        let size = Size::new(window.width as f32, window.height as f32);
        let mut renderer = iced::Renderer::new(app.theme().font, app.theme().text_size.into());
        let mut cache = Cache::default();
        let mut frame = |app: &mut App, y: f32, scale: f32| {
            let start = Instant::now();
            app.model_mut().scrolled(y, size.height);
            let mut ui = UserInterface::build(view::view(app), size, std::mem::take(&mut cache), &mut renderer);
            let offset = AbsoluteOffset { x: None, y: Some(y) };
            ui.operate(&renderer, &mut scroll_to(view::LIST, offset));
            ui.draw(&mut renderer, &theme, &style, mouse::Cursor::Unavailable);
            cache = ui.into_cache();
            let physical = Size::new((size.width * scale) as u32, (size.height * scale) as u32);
            let pixels = renderer.screenshot(physical, scale, base.background_color);
            assert_eq!(pixels.len(), physical.width as usize * physical.height as usize * 4);
            start.elapsed()
        };
        let first_frame = frame(&mut app, 0.0, 1.0);
        // From the top, the middle and near the end, a row and a half a frame.
        let bottom = (rows as f32 * ROW_HEIGHT - size.height).max(0.0);
        let step = 1.5 * ROW_HEIGHT;
        let mut scroll = |app: &mut App, scale: f32| {
            let mut times = Vec::new();
            for from in [0.0, bottom / 2.0, bottom - FRAMES as f32 * step] {
                for i in 0..FRAMES {
                    let y = (from + i as f32 * step).clamp(0.0, bottom);
                    times.push(frame(app, y, scale));
                }
            }
            spread(&mut times)
        };
        let scale_1 = scroll(&mut app, 1.0);
        let (drawn_rss, drawn_peak) = memory();
        // The frames at scale 2 hold four times the pixels, as a window at scale 2 does.
        let scale_2 = scroll(&mut app, 2.0);
        let (_, peak) = memory();

        let batches = updates.len() - 1;
        let (update, longest_update) = spread(&mut updates);
        println!("folder: {} ({rows} rows)", dir.display());
        println!("fonts loaded in {:.1} ms", ms(fonts));
        println!("MIME database, places and model in {:.1} ms", ms(prepared));
        println!(
            "first batch after {:.1} ms, all listed after {:.1} ms",
            ms(first_batch.unwrap()),
            ms(listed)
        );
        println!("UI thread per batch: median {update:.2} ms, longest {longest_update:.2} ms ({batches} batches)");
        println!(
            "fonts for SVG images loaded in {:.1} ms ({} faces)",
            ms(svg_fonts.0),
            svg_fonts.1
        );
        println!(
            "first frame at {}×{}, scale 1: {:.1} ms",
            window.width,
            window.height,
            ms(first_frame)
        );
        for (scale, (median, longest)) in [(1, scale_1), (2, scale_2)] {
            let frames = 3 * FRAMES;
            println!(
                "scrolling at scale {scale}: median {median:.1} ms, longest {longest:.1} ms a frame ({frames} frames)"
            );
        }
        println!(
            "resident memory: {start_rss:.1} MiB at the start, {prepared_rss:.1} MiB prepared, {listed_rss:.1} MiB \
             listed, {drawn_rss:.1} MiB drawn at scale 1 (peak {drawn_peak:.1} MiB), peak {peak:.1} MiB at scale 2"
        );
        assert_eq!(rows, std::fs::read_dir(&dir).unwrap().count());
        assert!(
            drawn_peak < MAX_RSS,
            "the peak resident memory, {drawn_peak:.1} MiB, is over {MAX_RSS} MiB"
        );
    }
}
