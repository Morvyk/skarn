//! The portal binary's startup, run as Skarn and a user would run it: the command line, the
//! exit codes without a usable `WAYLAND_SOCKET`, and a start on a socket the test answers as
//! Skarn would.
//!
//! No test can reach the desktop's compositor or session bus: `XDG_RUNTIME_DIR` points into a
//! temporary directory, `WAYLAND_DISPLAY` is cleared or names a socket there, and
//! `DBUS_SESSION_BUS_ADDRESS` leads nowhere or to a private bus.

mod common;

use std::os::unix::net::UnixListener;
use std::path::Path;
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

use common::{Dirs, FakeSkarn, PrivateBus, portal};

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
        "SKARN_PORTAL_NO_ROUTING_INSTALL",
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

/// Started as Skarn starts it, the portal takes its connection from `WAYLAND_SOCKET`, starts
/// logging, binds Skarn's globals, serves on the session bus while the connection is open, tells
/// Skarn once that it is ready, and exits 0 once Skarn closes the connection.
///
/// The binary under test is a debug build, so `connect` asserts that no thread existed when it
/// took the socket (a panic would exit 101). The log filter comes from `SKARN_PORTAL_LOG`, and
/// `RUST_LOG`, which the portal inherits from Skarn, is ignored: with the filter off, the log
/// file stays empty and nothing goes to journald.
#[test]
fn started_by_skarn_it_runs_until_the_connection_closes() {
    let dirs = Dirs::new();
    let bus = PrivateBus::start();
    let (skarn, portal_end) = FakeSkarn::new();
    let mut child = portal(&dirs)
        .env("WAYLAND_SOCKET", "0")
        .env("DBUS_SESSION_BUS_ADDRESS", bus.address())
        .env("RUST_LOG", "trace")
        .env("SKARN_PORTAL_LOG", "off")
        .stdin(Stdio::from(portal_end))
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn xdg-desktop-portal-skarn");

    // The media thread binds the globals once logging is up; the D-Bus side sends ready once it
    // owns its name.
    for request in ["bind skarn_portal_manager_v1 1", "ready"] {
        if let Err(err) = skarn.wait_for(request) {
            let _ = child.kill();
            let output = child.wait_with_output().unwrap();
            panic!("{err}; the portal exited with {}:\n{}", output.status, stderr(&output));
        }
    }
    let log_dir = dirs.log_dir();
    assert!(
        log_dir.join("portal.log").is_symlink(),
        "no portal.log in {}",
        log_dir.display()
    );

    // Ready, the portal serves until Skarn goes, and says so only once.
    std::thread::sleep(Duration::from_millis(300));
    assert!(
        child.try_wait().unwrap().is_none(),
        "the portal exited while Skarn was still there"
    );
    assert_eq!(skarn.count("ready"), 1, "{:?}", skarn.requests());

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

/// Waits up to ten seconds for `child` to exit after Skarn went away, and asserts that it
/// exited 0.
fn exits_normally(mut child: Child) {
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
}

/// Started by Skarn, the portal installs the routing files xdg-desktop-portal needs into
/// `XDG_DATA_HOME` before it is ready, since no system-wide installation provides them; with
/// `SKARN_PORTAL_NO_ROUTING_INSTALL=1` it writes nothing.
///
/// The frontend's own datadir and sysconfdir (/usr/share, /etc) cannot be pointed elsewhere: a
/// system-wide installation there leaves nothing to install, which is checked instead.
#[test]
fn started_by_skarn_it_installs_its_routing_files() {
    let installed_system_wide = Path::new("/usr/share/xdg-desktop-portal/portals/skarn.portal").exists()
        && ["/etc", "/usr/share"]
            .iter()
            .any(|dir| Path::new(dir).join("xdg-desktop-portal/skarn-portals.conf").exists());
    for install in [true, false] {
        let dirs = Dirs::new();
        let bus = PrivateBus::start();
        let (skarn, portal_end) = FakeSkarn::new();
        let nowhere = dirs.run.join("nowhere");
        let mut command = portal(&dirs);
        command
            .env("WAYLAND_SOCKET", "0")
            .env("DBUS_SESSION_BUS_ADDRESS", bus.address())
            .env("SKARN_PORTAL_LOG", "off")
            .env("XDG_DATA_DIRS", &nowhere)
            .env("XDG_CONFIG_DIRS", &nowhere)
            .stdin(Stdio::from(portal_end))
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if !install {
            command.env("SKARN_PORTAL_NO_ROUTING_INSTALL", "1");
        }
        let mut child = command.spawn().expect("spawn xdg-desktop-portal-skarn");
        if let Err(err) = skarn.wait_for("ready") {
            let _ = child.kill();
            let output = child.wait_with_output().unwrap();
            panic!("{err}; the portal exited with {}:\n{}", output.status, stderr(&output));
        }

        let routing = dirs.data.join("xdg-desktop-portal");
        if install && !installed_system_wide {
            for (file, data) in [
                ("portals/skarn.portal", include_str!("../../data/skarn.portal")),
                ("skarn-portals.conf", include_str!("../../data/skarn-portals.conf")),
            ] {
                let text = std::fs::read_to_string(routing.join(file)).unwrap_or_else(|err| panic!("{file}: {err}"));
                assert!(text.starts_with("# Installed by xdg-desktop-portal-skarn"), "{text}");
                assert!(text.ends_with(data), "{text}");
            }
        } else {
            assert!(!routing.exists(), "written with install {install}");
        }

        drop(skarn);
        exits_normally(child);
    }
}

/// `debug model` prints what the media thread sees: each output with its geometry and the
/// identity Skarn sent for it, and the windows. It needs no session bus.
#[test]
fn debug_model_lists_outputs_with_identity_and_toplevels() {
    let dirs = Dirs::new();
    let (skarn, portal_end) = FakeSkarn::new();
    let output = run(portal(&dirs)
        .args(["debug", "model"])
        .env("WAYLAND_SOCKET", "0")
        .env("SKARN_PORTAL_LOG", "off")
        .stdin(Stdio::from(portal_end)));
    assert_eq!(output.status.code(), Some(0), "stderr:\n{}", stderr(&output));
    let model = stdout(&output);
    for line in [
        "capture: monitors, windows",
        "cursor modes: hidden, embedded",
        "skarn_portal_manager_v1: capabilities none",
        "outputs:",
        "  DP-1: Test Monitor (DP-1)",
        "    logical 1920x1080 at 0,0; mode 1920x1080 @ 60.000 Hz; scale 1; transform normal",
        r#"    identity: make "DEL", model "DELL U2723QE", serial "7XK2F83""#,
        "  HDMI-A-1: Test Monitor (HDMI-A-1)",
        "    logical 1920x1080 at 1920,0; mode 1920x1080 @ 60.000 Hz; scale 1; transform normal",
        "    identity: none",
        "toplevels:",
        r#"  f3a9c0de5b7a4e1f: app_id "org.gnome.Nautilus", title "Home""#,
    ] {
        assert!(
            model.lines().any(|printed| printed == line),
            "{line:?} missing from:\n{model}"
        );
    }
    // A tool, not the portal: it never says ready.
    assert_eq!(skarn.count("ready"), 0, "{:?}", skarn.requests());
}
