//! The portal binary's startup, run as Skarn and a user would run it: the command line, the
//! exit codes without a usable `WAYLAND_SOCKET`, and a start on a socket the test answers as
//! Skarn would.
//!
//! No test can reach the desktop's compositor: `XDG_RUNTIME_DIR` points into a temporary
//! directory, and `WAYLAND_DISPLAY` is cleared or names a socket there.

use std::io::{Read, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

const PORTAL: &str = env!("CARGO_BIN_EXE_xdg-desktop-portal-skarn");

/// Private directories for one portal run: `state` for the logs, `run` as `XDG_RUNTIME_DIR`.
struct Dirs {
    _root: tempfile::TempDir,
    state: PathBuf,
    run: PathBuf,
}

impl Dirs {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let state = root.path().join("state");
        let run = root.path().join("run");
        std::fs::create_dir(&run).unwrap();
        Dirs {
            _root: root,
            state,
            run,
        }
    }

    /// Skarn's log directory, where the portal's log files go.
    fn log_dir(&self) -> PathBuf {
        self.state.join("skarn")
    }
}

/// The portal with a clean environment: no Wayland connection, no log settings, private
/// directories.
fn portal(dirs: &Dirs) -> Command {
    let mut command = Command::new(PORTAL);
    command
        .env_remove("WAYLAND_SOCKET")
        .env_remove("WAYLAND_DISPLAY")
        .env_remove("SKARN_PORTAL_LOG")
        .env_remove("SKARN_PORTAL_LOG_STDERR")
        .env("XDG_STATE_HOME", &dirs.state)
        .env("XDG_RUNTIME_DIR", &dirs.run)
        .stdin(Stdio::null());
    command
}

fn run(command: &mut Command) -> Output {
    command.output().expect("run xdg-desktop-portal-skarn")
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

#[test]
fn help_and_version() {
    let dirs = Dirs::new();
    let output = run(portal(&dirs).arg("--help"));
    assert_eq!(output.status.code(), Some(0));
    let usage = stdout(&output);
    for text in [
        "usage: xdg-desktop-portal-skarn",
        "--dev",
        "--allow-any-sender",
        "debug capture",
        "SKARN_PORTAL_LOG",
    ] {
        assert!(usage.contains(text), "{text:?} missing from:\n{usage}");
    }

    let output = run(portal(&dirs).arg("--version"));
    assert_eq!(output.status.code(), Some(0));
    assert_eq!(
        stdout(&output).trim(),
        format!("xdg-desktop-portal-skarn {}", env!("CARGO_PKG_VERSION"))
    );
}

#[test]
fn a_bad_command_line_is_fatal() {
    let dirs = Dirs::new();
    let output = run(portal(&dirs).arg("--frobnicate"));
    assert_eq!(output.status.code(), Some(1));
    assert!(stderr(&output).contains("--frobnicate"), "{}", stderr(&output));
}

/// Without `WAYLAND_SOCKET` the portal refuses to run, before logging starts (so it has not
/// written a log file), and does not fall back to a compositor it could reach through
/// `WAYLAND_DISPLAY`.
#[test]
fn without_wayland_socket_it_exits_1() {
    let dirs = Dirs::new();
    let compositor = UnixListener::bind(dirs.run.join("wayland-test")).unwrap();
    compositor.set_nonblocking(true).unwrap();
    let output = run(portal(&dirs).env("WAYLAND_DISPLAY", "wayland-test"));
    assert_eq!(output.status.code(), Some(1));
    let message = stderr(&output);
    assert!(message.contains("must be started by Skarn"), "{message}");
    assert!(!dirs.log_dir().exists(), "logging started before the connection check");
    let accepted = compositor.accept();
    assert!(
        accepted
            .as_ref()
            .is_err_and(|err| err.kind() == std::io::ErrorKind::WouldBlock),
        "the portal connected through WAYLAND_DISPLAY: {accepted:?}"
    );
}

#[test]
fn a_garbage_wayland_socket_is_fatal() {
    let dirs = Dirs::new();
    let output = run(portal(&dirs).env("WAYLAND_SOCKET", "not-a-number"));
    assert_eq!(output.status.code(), Some(1));
    assert!(stderr(&output).contains("WAYLAND_SOCKET"), "{}", stderr(&output));
}

/// `--dev` connects through `WAYLAND_DISPLAY`; with no compositor there it exits 1.
#[test]
fn dev_without_a_compositor_exits_1() {
    let dirs = Dirs::new();
    let output = run(portal(&dirs).arg("--dev").env("WAYLAND_DISPLAY", "wayland-test-none"));
    assert_eq!(output.status.code(), Some(1));
    let message = stderr(&output);
    assert!(message.contains("WAYLAND_DISPLAY"), "{message}");
    assert!(!message.contains("must be started by Skarn"), "{message}");
}

/// Reads one request from the compositor's end of a Wayland socket: (object, opcode,
/// arguments as words).
fn read_request(socket: &mut UnixStream) -> std::io::Result<(u32, u16, Vec<u32>)> {
    let mut header = [0u8; 8];
    socket.read_exact(&mut header)?;
    let object = u32::from_ne_bytes(header[..4].try_into().unwrap());
    let word = u32::from_ne_bytes(header[4..].try_into().unwrap());
    let (size, opcode) = ((word >> 16) as usize, (word & 0xffff) as u16);
    let mut args = vec![0u8; size.saturating_sub(8)];
    socket.read_exact(&mut args)?;
    let args = args
        .chunks(4)
        .map(|word| u32::from_ne_bytes(word.try_into().unwrap()))
        .collect();
    Ok((object, opcode, args))
}

/// Writes one event: `object`'s event `opcode` with `args`.
fn write_event(socket: &mut UnixStream, object: u32, opcode: u16, args: &[u32]) {
    let size = 8 + 4 * args.len() as u32;
    let mut message = Vec::new();
    for word in [object, (size << 16) | u32::from(opcode)].iter().chain(args) {
        message.extend_from_slice(&word.to_ne_bytes());
    }
    socket.write_all(&message).unwrap();
}

/// Started as Skarn starts it, the portal takes its connection from `WAYLAND_SOCKET`, starts
/// logging, checks that the compositor answers, stays up while the connection is open and exits
/// 0 once Skarn closes it.
///
/// The binary under test is a debug build, so `connect` asserts that no thread existed when it
/// took the socket (a panic would exit 101). The log filter comes from `SKARN_PORTAL_LOG`, and
/// `RUST_LOG`, which the portal inherits from Skarn, is ignored: with the filter off, the log
/// file stays empty and nothing goes to journald.
#[test]
fn started_by_skarn_it_runs_until_the_connection_closes() {
    let dirs = Dirs::new();
    let (mut skarn, portal_end) = UnixStream::pair().unwrap();
    skarn.set_read_timeout(Some(Duration::from_secs(10))).unwrap();

    // The socket reaches the portal as its stdin: `WAYLAND_SOCKET=0` names it without the test
    // having to clear close-on-exec on a descriptor of its own.
    let mut child = portal(&dirs)
        .env("WAYLAND_SOCKET", "0")
        .env("RUST_LOG", "trace")
        .env("SKARN_PORTAL_LOG", "off")
        .stdin(Stdio::from(std::os::fd::OwnedFd::from(portal_end)))
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn xdg-desktop-portal-skarn");

    // wl_display.sync, sent once logging is up.
    let (object, opcode, args) = match read_request(&mut skarn) {
        Ok(request) => request,
        Err(err) => {
            let _ = child.kill();
            let output = child.wait_with_output().unwrap();
            panic!(
                "no request from the portal ({err}); it exited with {}:\n{}",
                output.status,
                stderr(&output)
            );
        }
    };
    assert_eq!((object, opcode, args.len()), (1, 0, 1), "expected wl_display.sync");
    let log_dir = dirs.log_dir();
    assert!(
        log_dir.join("portal.log").is_symlink(),
        "no portal.log in {}",
        log_dir.display()
    );

    // wl_callback.done, then wl_display.delete_id.
    let callback = args[0];
    write_event(&mut skarn, callback, 0, &[1]);
    write_event(&mut skarn, 1, 1, &[callback]);

    // Answered, the portal waits for Skarn.
    std::thread::sleep(Duration::from_millis(300));
    assert!(
        child.try_wait().unwrap().is_none(),
        "the portal exited while Skarn was still there"
    );

    drop(skarn);
    let deadline = Instant::now() + Duration::from_secs(10);
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        if Instant::now() > deadline {
            child.kill().unwrap();
            panic!("the portal did not exit after Skarn closed the connection");
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    let output = child.wait_with_output().unwrap();
    assert_eq!(status.code(), Some(0), "stderr:\n{}", stderr(&output));

    let log = std::fs::read_to_string(log_dir.join("portal.log")).unwrap();
    assert_eq!(
        log, "",
        "SKARN_PORTAL_LOG=off, yet the portal logged (RUST_LOG=trace read?)"
    );
}
