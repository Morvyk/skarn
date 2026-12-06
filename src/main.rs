//! Skarn: a KMS/DRM-only Wayland compositor with a custom Vulkan renderer, built on Smithay.
//!
//! Usage:
//!   skarn                         run the compositor (from a TTY)
//!   skarn --test-renderer [N]     render + read back a test frame on render node N (no KMS needed)
//!   skarn --bench-renderer [...]  time the renderer on 4K scenes, offscreen (docs/PERFORMANCE.md)
//!   skarn --check-config [path]   parse a config file (default ~/.config/skarn/config.toml) and
//!                                 print what it sets, or the error
//!   skarn --ui-preview [out-dir]  render Skarn's dialogs offscreen, check them and write PNGs
//!                                 (no KMS needed); `--bless` rewrites the panel's goldens,
//!                                 `--golden-dir <dir>` reads and writes them elsewhere
//!   skarn --headless [options]    run the compositor on offscreen outputs, for tests (no KMS, no
//!                                 seat; see `backend::headless`)
//!   skarn msg [options] <command> talk to a running Skarn over its IPC socket (see skarn msg --help)
//!
//! Exit the compositor with Super+Shift+E (or the `exit` binding in the config).

mod activation;
mod anim;
mod backend;
mod capture;
mod client;
mod color;
mod config;
mod covering;
#[cfg(test)]
mod covering_tests;
mod cursor;
mod dead_roles;
mod decor;
mod dispatch;
mod effects;
mod foreign;
mod gamma;
mod gtk;
mod helpers;
mod hooks;
mod idle;
mod input;
mod ipc;
mod layer;
mod lock;
mod lid;
mod mirror;
mod autostart;
mod night_light;
mod output_management;
mod panel;
mod gestures;
mod ime;
mod placement;
mod pointer_binds;
mod portal;
mod priority;
mod power;
mod render;
mod screenshot;
mod selection;
mod shadows;
mod shell;
mod snap;
mod shortcuts_inhibit;
mod state;
mod switcher;
mod synthetic;
mod tablet;
mod tearing;
mod touch;
mod toplevel_management;
mod ui;
mod window;
mod workspace;
mod x11_helper;
mod xwayland;
mod zoom;

use std::{
    io::{self, Write},
    path::PathBuf,
    process::ExitCode,
    time::{Duration, Instant},
};

use tracing_appender::non_blocking::WorkerGuard;
use tracing_subscriber::{layer::SubscriberExt, util::SubscriberInitExt, EnvFilter, Layer};

/// The log filter used when `RUST_LOG` is unset. `skarn::gpu` is held back: its debug level turns the
/// GPU timestamps on (`render/gputime.rs`), which a session does not need unless asked.
const DEFAULT_LOG_FILTER: &str = "info,skarn=debug,skarn::gpu=info";

/// The filter for `RUST_LOG = rust_log` (`None` when unset or empty): the parsed directives,
/// or the default plus a warning to log once the subscriber exists when they do not parse.
fn log_filter(rust_log: Option<&str>) -> (EnvFilter, Option<String>) {
    let Some(value) = rust_log.filter(|value| !value.trim().is_empty()) else {
        return (EnvFilter::new(DEFAULT_LOG_FILTER), None);
    };
    match EnvFilter::try_new(value) {
        Ok(filter) => (filter, None),
        Err(err) => (
            EnvFilter::new(DEFAULT_LOG_FILTER),
            Some(format!("RUST_LOG={value:?} is not a valid filter ({err}); using {DEFAULT_LOG_FILTER:?}")),
        ),
    }
}

/// Sends panics through `tracing` before the default hook prints them.
///
/// The arguments after `--ui-preview`: the output directory, and the panel goldens' `--bless` and
/// `--golden-dir <dir>` (04 §2.5), which are handed to the preview here.
fn preview_args(args: &[String]) -> Result<Option<String>, Box<dyn std::error::Error>> {
    let (mut out_dir, mut bless, mut golden_dir) = (None, false, None);
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--bless" => bless = true,
            "--golden-dir" => {
                let dir = args.next().ok_or("--golden-dir needs a directory")?;
                golden_dir = Some(PathBuf::from(dir));
            }
            flag if flag.starts_with("--") => return Err(format!("unknown option {flag}").into()),
            dir if out_dir.is_none() => out_dir = Some(dir.to_owned()),
            extra => return Err(format!("unexpected argument {extra}").into()),
        }
    }
    panel::preview::configure_goldens(bless, golden_dir);
    Ok(out_dir)
}

/// A panic message otherwise only reaches the terminal Skarn was started from, which is the
/// one place a compositor crash makes unreadable; with this it lands in journald and the log
/// file (`journalctl --user -t skarn`) together with a backtrace.
fn install_panic_hook() {
    let default = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let backtrace = std::backtrace::Backtrace::force_capture();
        tracing::error!("panic: {info}\nbacktrace:\n{backtrace}");
        default(info);
    }));
}

/// The terminal Skarn was started from, kept open after the process's own stderr has been
/// redirected into the log (see [`capture_stderr`]).
#[derive(Clone)]
struct Terminal(std::sync::Arc<std::fs::File>);

impl std::io::Write for &Terminal {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        (&*self.0).write(buf)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        (&*self.0).flush()
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for Terminal {
    type Writer = &'a Terminal;

    fn make_writer(&'a self) -> Self::Writer {
        self
    }
}

/// Redirects the process's stderr into the log and returns the real terminal to keep writing
/// to.
///
/// Everything that bypasses `tracing` writes to stderr: the panic handler's own output, the
/// Vulkan driver, xkbcommon, libinput and every other C library Skarn links. On a compositor
/// that terminal is the one place nobody can read afterwards, so stderr is replaced with a
/// pipe that a thread turns into log records (journald and the log file), and the original
/// file descriptor is handed back so those records still appear on the terminal too.
fn capture_stderr() -> Result<Terminal, String> {
    use std::io::{BufRead, BufReader};
    use std::os::fd::{AsFd, FromRawFd, IntoRawFd, OwnedFd};

    // Neither is for the programs Skarn starts: they get the pipe as their stderr, not its
    // reading end, and not the terminal.
    let terminal = rustix::io::fcntl_dupfd_cloexec(std::io::stderr().as_fd(), 3)
        .map_err(|err| format!("cannot duplicate stderr: {err}"))?;
    let (read, write) = rustix::pipe::pipe_with(rustix::pipe::PipeFlags::CLOEXEC)
        .map_err(|err| format!("cannot create a pipe: {err}"))?;
    rustix::stdio::dup2_stderr(write.as_fd()).map_err(|err| format!("cannot redirect stderr: {err}"))?;
    drop(write);

    let reader: OwnedFd = read;
    std::thread::Builder::new()
        .name("stderr".into())
        .spawn(move || {
            // SAFETY: `reader` is an owned pipe end, turned into the `File` that owns it.
            let file = unsafe { std::fs::File::from_raw_fd(reader.into_raw_fd()) };
            for line in BufReader::new(file).lines() {
                match line {
                    Ok(line) if line.trim().is_empty() => {}
                    Ok(line) => tracing::warn!(target: "stderr", "{line}"),
                    Err(_) => break,
                }
            }
        })
        .map_err(|err| format!("cannot start the stderr reader: {err}"))?;

    // SAFETY: `terminal` is an owned duplicate of the original stderr.
    let file = unsafe { std::fs::File::from_raw_fd(terminal.into_raw_fd()) };
    Ok(Terminal(std::sync::Arc::new(file)))
}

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
    let rust_log = std::env::var("RUST_LOG").ok();
    let (filter, filter_warning) = log_filter(rust_log.as_deref());
    let mut logging = Logging {
        _guard: None,
        log_dir: None,
        journald: false,
        warnings: filter_warning.into_iter().collect(),
    };
    if quiet {
        let stderr = tracing_subscriber::fmt::layer().compact().with_writer(std::io::stderr);
        tracing_subscriber::registry().with(filter).with(stderr).init();
        return logging;
    }

    // The compositor's stderr goes into the log; the terminal layer writes to the real
    // terminal so the two do not feed each other.
    let terminal = match capture_stderr() {
        Ok(terminal) => Some(terminal),
        Err(err) => {
            logging
                .warnings
                .push(format!("stderr is not captured into the log: {err}"));
            None
        }
    };
    let stderr = match terminal {
        Some(terminal) => tracing_subscriber::fmt::layer().compact().with_writer(terminal).boxed(),
        None => tracing_subscriber::fmt::layer()
            .compact()
            .with_writer(std::io::stderr)
            .boxed(),
    };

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

/// The log file's writer: the daily-rotated appender, and an `fsync` of the current file after
/// an ERROR line (at most once per [`SyncOnError::INTERVAL`]) and when logging stops. The
/// lines otherwise sit in the page cache, and a hard reset after a hung GPU lost the errors
/// that said why, while journald, which syncs, kept them.
struct SyncOnError {
    appender: tracing_appender::rolling::RollingFileAppender,
    /// The `skarn.log` symlink: the current file, whatever the rotation did.
    latest: PathBuf,
    last_sync: Option<Instant>,
}

impl SyncOnError {
    const INTERVAL: Duration = Duration::from_secs(1);

    fn sync(&mut self) {
        self.last_sync = Some(Instant::now());
        let _ = self.appender.flush();
        if let Ok(file) = std::fs::File::open(&self.latest) {
            let _ = file.sync_data();
        }
    }
}

/// Whether `line`, as the file layer formats it (`<timestamp> <LEVEL> ...`), is an ERROR.
fn is_error_line(line: &[u8]) -> bool {
    line.split(u8::is_ascii_whitespace)
        .filter(|token| !token.is_empty())
        .nth(1)
        == Some(b"ERROR".as_slice())
}

impl Write for SyncOnError {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.appender.write(buf)
    }

    /// The writer thread hands each event over whole, here.
    fn write_all(&mut self, buf: &[u8]) -> io::Result<()> {
        self.appender.write_all(buf)?;
        if is_error_line(buf) && self.last_sync.map_or(true, |at| at.elapsed() >= Self::INTERVAL) {
            self.sync();
        }
        Ok(())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.appender.flush()
    }
}

/// The writer thread drops it once the last line is written (the guard is dropped).
impl Drop for SyncOnError {
    fn drop(&mut self) {
        self.sync();
    }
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
    Ok(tracing_appender::non_blocking(SyncOnError {
        appender,
        latest: dir.join("skarn.log"),
        last_sync: None,
    }))
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    // `skarn msg` is a client of a running Skarn: no tracing subscriber, no log file, no panic
    // hook. It prints its own errors, and its stdout may be a PNG or a stream of JSON lines.
    if args.first().map(String::as_str) == Some("msg") {
        return skarn_ipc::cli::main(&args[1..]);
    }
    let quiet = !args.is_empty();
    let logging = init_logging(quiet);
    install_panic_hook();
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
        Some("--bench-renderer") => match render::bench::run(&args[1..]) {
            Ok(()) => ExitCode::SUCCESS,
            Err(err) => {
                eprintln!("renderer benchmark: FAIL: {err}");
                ExitCode::FAILURE
            }
        },
        Some("--ui-preview") => match preview_args(&args[1..]).and_then(|dir| ui::preview::run(dir.as_deref())) {
            Ok(dir) => {
                eprintln!("ui preview: PASS (PNGs in {})", dir.display());
                ExitCode::SUCCESS
            }
            Err(err) => {
                eprintln!("ui preview: FAIL: {err}");
                ExitCode::FAILURE
            }
        },
        Some("--headless") => {
            tracing::info!("skarn {} starting headless", env!("CARGO_PKG_VERSION"));
            backend::headless::main(&args[1..])
        }
        Some("--check-config") => {
            let path = args
                .get(1)
                .map(PathBuf::from)
                .unwrap_or_else(config::config_path);
            match config::load(&path) {
                Ok(cfg) => {
                    // What the system has of what the config names (the font, the helpers, the
                    // PAM file) blocks on the file system; the CLI may.
                    let path_env = screenshot::config::PathEnv::current();
                    let facts = config::lint::Facts::gather(&cfg, &path_env);
                    for line in config::lint::report(&path, &cfg, &path_env, &facts) {
                        eprintln!("{line}");
                    }
                    ExitCode::SUCCESS
                }
                Err(err) => {
                    eprintln!("{}: {err}", path.display());
                    ExitCode::FAILURE
                }
            }
        }
        Some("--help") | Some("-h") => {
            eprintln!(
                "usage: skarn [--test-renderer [/dev/dri/renderD128]] [--bench-renderer [scenario|all] [--frames N] [--json out]] [--check-config [path]] [--ui-preview [out-dir] [--bless] [--golden-dir dir]]"
            );
            eprintln!("       {}", backend::headless::USAGE);
            eprintln!("       skarn msg [options] <command> [args]    talk to a running Skarn (see skarn msg --help)");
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn error_lines_are_recognised_by_their_level() {
        assert!(is_error_line(b"2026-10-09T11:12:16.857005Z ERROR drm_atomic: smithay: Failed\n"));
        assert!(is_error_line(b"2026-10-09T11:12:16.857005Z ERROR skarn::backend::surface: rendering failed\n"));
        assert!(!is_error_line(b"2026-10-09T11:12:16.857005Z  WARN skarn: ERROR in the message\n"));
        assert!(!is_error_line(b"2026-10-09T11:12:16.857005Z  INFO skarn: ok\n"));
        assert!(!is_error_line(b""));
    }

    #[test]
    fn the_default_filter_leaves_the_gpu_timestamps_off() {
        assert!(DEFAULT_LOG_FILTER.contains("skarn::gpu=info"));
    }

    #[test]
    fn malformed_rust_log_falls_back_with_a_warning() {
        let (_, warning) = log_filter(None);
        assert!(warning.is_none());
        let (_, warning) = log_filter(Some("  "));
        assert!(warning.is_none());
        // `EnvFilter`'s Display orders directives by specificity, so compare normalised forms.
        let (filter, warning) = log_filter(Some("info,skarn=trace"));
        assert!(warning.is_none());
        assert_eq!(filter.to_string(), EnvFilter::new("info,skarn=trace").to_string());
        let (filter, warning) = log_filter(Some("skarn=notalevel"));
        let warning = warning.expect("a malformed filter warns");
        assert!(warning.contains("RUST_LOG"), "{warning}");
        assert_eq!(filter.to_string(), EnvFilter::new(DEFAULT_LOG_FILTER).to_string());
    }
}
