//! The real `skarn-panel-helper` binary, started as Skarn starts it (01 §3.2): its end of a
//! `SOCK_SEQPACKET` socketpair inherited and named by `SKARN_HELPER_FD`, this test's pid in
//! `SKARN_PID` (the test is its parent and the socket's creator, as Skarn is).
//!
//! Every helper runs with a cleared environment: temporary XDG directories, the log filter off (so
//! nothing reaches the user's journal), and buses that are private (`skarn-testkit`) or do not
//! exist. None of them can reach the user's session or system bus.

use std::os::fd::{AsRawFd, OwnedFd};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use skarn_panel_proto::panel::{
    ImageSizes, NotificationSettings, PanelHelperConfig, Service, ServiceState, SkarnHello, ToHelper, ToSkarn, WatchSet,
};
use skarn_panel_proto::testing::Peer;
use skarn_panel_proto::{BUILD_ID, BuildId};

const BINARY: &str = env!("CARGO_BIN_EXE_skarn-panel-helper");

/// Held while a helper's socket is inheritable: no other child of this test process may be
/// started (and inherit it) meanwhile.
static SPAWN: Mutex<()> = Mutex::new(());

fn config(dir: &Path, sandbox: bool) -> PanelHelperConfig {
    PanelHelperConfig {
        favourites_file: dir.join("favourites/favourites.json"),
        calculator: Default::default(),
        currency_rates: false,
        weather: None,
        notifications: None,
        clipboard: None,
        wallpaper_folder: dir.join("wallpapers"),
        tray: false,
        gpu: Default::default(),
        sandbox,
        icon_theme: "breeze".into(),
        lock_on_sleep: false,
        lock_on_logind_request: false,
        network: None,
        bluetooth: None,
    }
}

fn hello(build: BuildId, config: PanelHelperConfig) -> SkarnHello {
    SkarnHello {
        build,
        skarn_pid: std::process::id(),
        config,
        sizes: ImageSizes::default(),
        held_images: Vec::new(),
        locked: false,
        watch: WatchSet::empty(),
    }
}

/// The helper's environment: everything in `dir`, no bus unless `session_bus` names one.
fn command(dir: &Path, session_bus: Option<&str>) -> Command {
    let mut command = Command::new(BINARY);
    let nobus = format!("unix:path={}", dir.join("no-bus").display());
    command
        .env_clear()
        .env("HOME", dir.join("home"))
        .env("XDG_STATE_HOME", dir.join("state"))
        .env("XDG_CACHE_HOME", dir.join("cache"))
        .env("XDG_DATA_HOME", dir.join("data"))
        .env("XDG_DATA_DIRS", dir.join("data-dirs"))
        .env("XDG_RUNTIME_DIR", dir)
        .env("DBUS_SESSION_BUS_ADDRESS", session_bus.unwrap_or(&nobus))
        .env(
            "DBUS_SYSTEM_BUS_ADDRESS",
            format!("unix:path={}", dir.join("no-system-bus").display()),
        )
        .env("SKARN_PANEL_HELPER_LOG", "off")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    command
}

/// Starts the helper with `link` as its end of the link.
fn spawn(mut command: Command, link: OwnedFd) -> Child {
    let _serial = SPAWN.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    rustix::io::fcntl_setfd(&link, rustix::io::FdFlags::empty()).unwrap();
    command
        .env("SKARN_HELPER_FD", link.as_raw_fd().to_string())
        .env("SKARN_PID", std::process::id().to_string())
        .spawn()
        .expect("cannot start skarn-panel-helper")
}

/// Waits for the helper's exit code, killing it after `patience`.
fn exit_code(child: &mut Child, patience: Duration) -> Option<i32> {
    let deadline = Instant::now() + patience;
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            return status.code();
        }
        if Instant::now() > deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!("skarn-panel-helper did not exit within {patience:?}");
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn stderr(child: &mut Child) -> String {
    let mut text = String::new();
    std::io::Read::read_to_string(child.stderr.as_mut().unwrap(), &mut text).unwrap();
    text
}

#[test]
fn build_info_prints_the_build_id() {
    let output = Command::new(BINARY).arg("--build-info").env_clear().output().unwrap();
    assert!(output.status.success());
    assert_eq!(
        String::from_utf8(output.stdout).unwrap(),
        format!(
            "skarn-panel-helper {} build={} test-seams=no\n",
            env!("CARGO_PKG_VERSION"),
            BUILD_ID.hex()
        )
    );
}

#[test]
fn without_skarn_it_cannot_run() {
    let output = Command::new(BINARY).env_clear().output().unwrap();
    assert_eq!(output.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&output.stderr).contains("must be started by Skarn"));
    let output = Command::new(BINARY).arg("--frobnicate").env_clear().output().unwrap();
    assert_eq!(output.status.code(), Some(2));
}

/// 01 §3.4: a helper from another tree logs both ids and exits 2, which Skarn never restarts.
#[test]
fn a_build_mismatch_exits_2() {
    let dir = tempfile::tempdir().unwrap();
    let (peer, theirs) = Peer::pair().unwrap();
    let other = BuildId([0x5a; 16]);
    peer.send(&ToHelper::Hello(hello(other, config(dir.path(), false))), Vec::new())
        .unwrap();
    let mut child = spawn(command(dir.path(), None), theirs);
    assert_eq!(exit_code(&mut child, Duration::from_secs(10)), Some(2));
    let stderr = stderr(&mut child);
    assert!(stderr.contains("built from another tree"), "{stderr}");
    assert!(
        stderr.contains(&BUILD_ID.hex()) && stderr.contains(&other.hex()),
        "{stderr}"
    );
}

fn no_new_privs_everywhere(pid: u32) -> Vec<String> {
    let mut missing = Vec::new();
    for task in std::fs::read_dir(format!("/proc/{pid}/task")).unwrap().flatten() {
        let status = std::fs::read_to_string(task.path().join("status")).unwrap_or_default();
        if !status
            .lines()
            .any(|line| line.split_whitespace().eq(["NoNewPrivs:", "1"]))
        {
            missing.push(task.file_name().to_string_lossy().into_owned());
        }
    }
    missing
}

fn statuses(peer: &mut Peer) -> Vec<(Service, ServiceState)> {
    let mut statuses = Vec::new();
    loop {
        match peer.recv::<ToSkarn>().expect("the startup batch").0 {
            ToSkarn::Status { service, state } => statuses.push((service, state)),
            ToSkarn::Done { .. } => return statuses,
            // The services start right after the handshake: their first objects may share the batch.
            ToSkarn::Snapshot { .. } | ToSkarn::Upsert(_) | ToSkarn::Remove(_) => {}
            other => panic!("unexpected {other:?} in the startup batch"),
        }
    }
}

/// The handshake with the sandbox on: the helper answers with this build and its pid, reports the
/// buses (none here), and every one of its threads has `NoNewPrivs: 1` (contract A28). The end of
/// the link ends it with 0.
#[test]
fn the_handshake_runs_sandboxed_and_the_link_end_exits_0() {
    let dir = tempfile::tempdir().unwrap();
    let (mut peer, theirs) = Peer::pair().unwrap();
    peer.send(&ToHelper::Hello(hello(BUILD_ID, config(dir.path(), true))), Vec::new())
        .unwrap();
    let mut child = spawn(command(dir.path(), None), theirs);
    let ToSkarn::Hello(answer) = peer.recv::<ToSkarn>().unwrap().0 else {
        panic!("the helper answers with its Hello");
    };
    assert_eq!(answer.build, BUILD_ID);
    assert_eq!(answer.pid, child.id());
    let statuses = statuses(&mut peer);
    assert!(
        matches!(statuses[0], (Service::SessionBus, ServiceState::Unavailable { .. })),
        "{statuses:?}"
    );
    assert!(
        matches!(statuses[1], (Service::SystemBus, ServiceState::Unavailable { .. })),
        "{statuses:?}"
    );
    let missing = no_new_privs_everywhere(child.id());
    assert!(missing.is_empty(), "threads without NoNewPrivs: {missing:?}");
    assert!(
        dir.path().join("state/skarn").is_dir(),
        "the sandbox created the state directory"
    );
    assert!(dir.path().join("favourites").is_dir(), "and the favourites file's");

    drop(peer);
    assert_eq!(exit_code(&mut child, Duration::from_secs(10)), Some(0));
}

/// The core limit of process `pid`: the soft value of `Max core file size` in its `limits`.
fn core_limit(pid: u32) -> String {
    let limits = std::fs::read_to_string(format!("/proc/{pid}/limits")).unwrap();
    let line = limits
        .lines()
        .find(|line| line.starts_with("Max core file size"))
        .expect("a core limit");
    line.split_whitespace().rev().nth(2).unwrap().to_owned()
}

/// 05 §4.2: the helper holds Wi-Fi passwords and Bluetooth PINs, so it is non-dumpable and
/// writes no core file (as skarn-auth is): another process of the user cannot read its
/// environment, memory or descriptors through `/proc`, while `comm`, `stat`, `status` and
/// `cmdline` stay readable, which is all Skarn and the tools around it use. The
/// `SKARN_PANEL_DUMPABLE` seam keeps it dumpable for the headless suite's reads of its
/// environment; the core limit is then left alone too.
#[test]
fn the_helper_is_not_dumpable_unless_the_seam_says_so() {
    if rustix::process::geteuid().is_root() {
        println!("SKIP: a root test process can read every /proc entry");
        return;
    }
    for dumpable in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let (mut peer, theirs) = Peer::pair().unwrap();
        peer.send(&ToHelper::Hello(hello(BUILD_ID, config(dir.path(), false))), Vec::new())
            .unwrap();
        let mut run = command(dir.path(), None);
        if dumpable {
            run.env("SKARN_PANEL_DUMPABLE", "1");
        }
        let mut child = spawn(run, theirs);
        let ToSkarn::Hello(answer) = peer.recv::<ToSkarn>().unwrap().0 else {
            panic!("the helper answers with its Hello");
        };
        // Past the Hello, `main` is long past its hardening.
        let pid = answer.pid;
        let environ = std::fs::read(format!("/proc/{pid}/environ"));
        if dumpable {
            let environ = environ.expect("a dumpable helper's environment is readable");
            assert!(
                String::from_utf8_lossy(&environ).contains("SKARN_PANEL_DUMPABLE=1"),
                "the seam is in the environment"
            );
            assert_ne!(core_limit(pid), "0");
        } else {
            let err = environ.expect_err("a non-dumpable helper's environment is hidden");
            assert_eq!(err.kind(), std::io::ErrorKind::PermissionDenied, "{err}");
            assert_eq!(core_limit(pid), "0");
        }
        for file in ["comm", "stat", "status", "cmdline"] {
            std::fs::read(format!("/proc/{pid}/{file}"))
                .unwrap_or_else(|err| panic!("/proc/{pid}/{file} must stay readable: {err}"));
        }
        assert_eq!(
            std::fs::read_to_string(format!("/proc/{pid}/comm")).unwrap().trim_end(),
            "skarn-panel-hel"
        );
        drop(peer);
        assert_eq!(exit_code(&mut child, Duration::from_secs(10)), Some(0));
    }
}

/// Contract A16: the names are claimed with `DoNotQueue` before anything else, and the claim is
/// reported as a final state: `Ready` when the helper owns the name, `Taken` with the owner's pid
/// and command when another program had it first. `Shutdown` ends the helper with 0.
#[test]
fn the_names_are_claimed_first() {
    let _serial = SPAWN.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let bus = match skarn_testkit::PrivateBus::session() {
        Ok(bus) => bus,
        Err(_) => return,
    };
    drop(_serial);
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let other = runtime.block_on(async {
        let other = bus.connect().await;
        other.request_name("org.freedesktop.Notifications").await.unwrap();
        other
    });

    let dir = tempfile::tempdir().unwrap();
    let mut config = config(dir.path(), false);
    config.tray = true;
    config.notifications = Some(NotificationSettings {
        history_size: 200,
        history_days: 7,
    });
    let (mut peer, theirs) = Peer::pair().unwrap();
    peer.send(&ToHelper::Hello(hello(BUILD_ID, config)), Vec::new())
        .unwrap();
    let mut child = spawn(command(dir.path(), Some(bus.address())), theirs);
    let ToSkarn::Hello(answer) = peer.recv::<ToSkarn>().unwrap().0 else {
        panic!("the helper answers with its Hello");
    };
    assert!(answer.services.contains(&Service::Notifications) && answer.services.contains(&Service::TrayWatcher));
    let statuses = statuses(&mut peer);
    let state = |service| {
        statuses
            .iter()
            .find(|(other, _)| *other == service)
            .map(|(_, state)| state.clone())
            .unwrap_or_else(|| panic!("no status for {service:?} in {statuses:?}"))
    };
    assert_eq!(state(Service::SessionBus), ServiceState::Ready);
    assert_eq!(state(Service::TrayWatcher), ServiceState::Ready);
    let comm = std::fs::read_to_string("/proc/self/comm").unwrap();
    assert_eq!(
        state(Service::Notifications),
        ServiceState::Taken {
            owner_pid: Some(std::process::id()),
            owner: Some(comm.trim_end().to_owned()),
        }
    );

    peer.send(&ToHelper::Shutdown, Vec::new()).unwrap();
    assert_eq!(exit_code(&mut child, Duration::from_secs(10)), Some(0));
    drop(other);
}
