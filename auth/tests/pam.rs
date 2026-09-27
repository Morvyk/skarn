//! skarn-auth as Skarn runs it (01 §14.2 AUTH.1, contract §2): the real binary on a socket pair
//! made by this test, which plays Skarn, with private PAM stacks in a directory of the test's
//! (`[lock] pam_config_dir`). No test uses a real password or the system's PAM files: the stacks
//! are `pam_permit`, `pam_deny`, `pam_exec` comparing with a sentinel, `pam_stress` for a second
//! prompt and `pam_echo` for a message.

use std::fs;
use std::io::Read;
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

use skarn_panel_proto::auth::{
    AuthHelperConfig, FromAuth, Service, ServiceState, SkarnAuthHello, ToAuth, UnlockOutcome,
};
use skarn_panel_proto::common::Unavailable;
use skarn_panel_proto::testing::Peer;
use skarn_panel_proto::{BUILD_ID, BuildId, Secret};

/// What the test stacks accept. Never anyone's password.
const SENTINEL: &str = "skarn-auth-sentinel-3f9a1c";
/// What the second prompt of the two-prompt stack accepts.
const SECOND: &str = "271828";

const BINARY: &str = env!("CARGO_BIN_EXE_skarn-auth");

/// A private directory in the target directory (executable, unlike some `/tmp`s).
fn private_dir() -> tempfile::TempDir {
    let dir = tempfile::Builder::new()
        .prefix("skarn-auth-test-")
        .tempdir_in(env!("CARGO_TARGET_TMPDIR"))
        .unwrap();
    set_mode(dir.path(), 0o700);
    dir
}

fn set_mode(path: &Path, mode: u32) {
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
}

fn write(path: &Path, text: &str, mode: u32) {
    fs::write(path, text).unwrap();
    set_mode(path, mode);
}

/// A script for `pam_exec expose_authtok`: the answer arrives on stdin, NUL-terminated. PAM's
/// programs get no `PATH`, hence `/usr/bin/tr`.
fn check_script(dir: &Path, name: &str, expected: &str) -> PathBuf {
    let path = dir.join(name);
    write(
        &path,
        &format!("#!/bin/sh\n[ \"$(/usr/bin/tr -d '\\000')\" = \"{expected}\" ]\n"),
        0o755,
    );
    path
}

/// `pam_exec` checking `script`, as a pass (skip the `pam_deny` line) or `pam_deny`'s
/// `PAM_AUTH_ERR`: a wrong password is a wrong password, not `pam_exec`'s system error.
fn exec_check(script: &Path) -> String {
    format!(
        "auth [success=1 default=ignore] pam_exec.so type=auth expose_authtok quiet {}\n\
         auth requisite pam_deny.so\n",
        script.display()
    )
}

/// The test's PAM directory: one service file per stack.
struct Stacks {
    dir: tempfile::TempDir,
}

impl Stacks {
    fn new() -> Stacks {
        let dir = private_dir();
        let path = dir.path();
        let first = check_script(path, "check-first", SENTINEL);
        let second = check_script(path, "check-second", SECOND);
        let account = "account required pam_permit.so\n";
        write(
            &path.join("permit"),
            &format!("auth required pam_permit.so\n{account}"),
            0o644,
        );
        write(
            &path.join("deny"),
            &format!("auth required pam_deny.so\n{account}"),
            0o644,
        );
        write(
            &path.join("sentinel"),
            &format!("{}auth required pam_permit.so\n{account}", exec_check(&first)),
            0o644,
        );
        // The password answers the first prompt; pam_stress asks a second time (and stores the
        // answer as the token), which the second check reads.
        write(
            &path.join("two-prompts"),
            &format!(
                "{}auth required pam_stress.so\n{}auth required pam_permit.so\n{account}",
                exec_check(&first),
                exec_check(&second)
            ),
            0o644,
        );
        write(
            &path.join("info"),
            &format!("auth optional pam_echo.so Hello from PAM\nauth required pam_permit.so\n{account}"),
            0o644,
        );
        write(
            &path.join("expired"),
            "auth required pam_permit.so\naccount required pam_deny.so\n",
            0o644,
        );
        Stacks { dir }
    }

    fn config(&self, service: &str) -> AuthHelperConfig {
        AuthHelperConfig {
            pam_service: service.into(),
            pam_config_dir: Some(self.dir.path().to_path_buf()),
            polkit_agent: false,
        }
    }
}

/// skarn-auth running, and this test as its Skarn.
struct Auth {
    child: Child,
    peer: Peer,
    log: PathBuf,
    _log_dir: tempfile::TempDir,
}

impl Auth {
    /// Starts `binary` as Skarn does (01 §3.2): its end of the link inherited, `SKARN_HELPER_FD`
    /// and `SKARN_PID`, stderr to a log file of the test's.
    fn spawn_binary(binary: &Path, skarn_pid: u32) -> Auth {
        let (peer, theirs) = Peer::pair().unwrap();
        let log_dir = private_dir();
        let log = log_dir.path().join("skarn-auth.log");
        let child = spawn_with(binary, theirs, skarn_pid, &log);
        Auth {
            child,
            peer,
            log,
            _log_dir: log_dir,
        }
    }

    fn spawn() -> Auth {
        Auth::spawn_binary(Path::new(BINARY), std::process::id())
    }

    /// Spawned, greeted with `config`, and past the helper's `Hello`.
    fn started(config: AuthHelperConfig) -> Auth {
        Auth::started_binary(Path::new(BINARY), config)
    }

    fn started_binary(binary: &Path, config: AuthHelperConfig) -> Auth {
        let mut auth = Auth::spawn_binary(binary, std::process::id());
        auth.send(ToAuth::Hello(SkarnAuthHello {
            build: BUILD_ID,
            skarn_pid: std::process::id(),
            config,
            locked: true,
        }));
        match auth.recv() {
            FromAuth::Hello(hello) => {
                assert_eq!(hello.build, BUILD_ID);
                assert_eq!(hello.pid, auth.child.id());
                assert_eq!(hello.services, vec![Service::Pam, Service::Polkit]);
            }
            other => panic!("expected the helper's hello, got {other:?}"),
        }
        auth
    }

    fn send(&self, msg: ToAuth) {
        self.peer.send(&msg, Vec::new()).unwrap();
    }

    /// The next message but the polkit agent's status (`Disabled` in these tests, sent whenever
    /// its task first runs; polkit/tests.rs covers it).
    fn recv(&mut self) -> FromAuth {
        loop {
            let (msg, fds) = self.peer.recv::<FromAuth>().unwrap();
            assert!(fds.is_empty());
            match msg {
                FromAuth::Status {
                    service: Service::Polkit,
                    state,
                } => assert_eq!(state, ServiceState::Disabled),
                msg => return msg,
            }
        }
    }

    /// The next `Status { Pam, .. }`.
    fn pam_status(&mut self) -> ServiceState {
        match self.recv() {
            FromAuth::Status {
                service: Service::Pam,
                state,
            } => state,
            other => panic!("expected the PAM status, got {other:?}"),
        }
    }

    fn try_unlock(&self, attempt: u64, password: &str) {
        self.send(ToAuth::UnlockTry {
            attempt,
            secret: Secret::from_bytes(password.as_bytes()).unwrap(),
        });
    }

    /// The result of `attempt`, skipping nothing: any other message fails the test.
    fn result(&mut self, attempt: u64) -> UnlockOutcome {
        match self.recv() {
            FromAuth::UnlockResult { attempt: a, outcome } if a == attempt => outcome,
            other => panic!("expected the result of attempt {attempt}, got {other:?}"),
        }
    }

    /// A line of `/proc/<pid>/status`, e.g. `VmLck`.
    fn status_field(&self, field: &str) -> String {
        proc_status_field(&format!("/proc/{}/status", self.child.id()), field)
    }

    /// Waits for the process to end.
    fn wait(&mut self) -> ExitStatus {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                return status;
            }
            assert!(Instant::now() < deadline, "skarn-auth did not exit");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn log_text(&self) -> String {
        let mut text = String::new();
        if let Ok(mut file) = fs::File::open(&self.log) {
            file.read_to_string(&mut text).unwrap();
        }
        text
    }
}

impl Drop for Auth {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn spawn_with(binary: &Path, link: OwnedFd, skarn_pid: u32, log: &Path) -> Child {
    let fd = link.as_raw_fd();
    let mut command = Command::new(binary);
    command
        .env("SKARN_HELPER_FD", fd.to_string())
        .env("SKARN_PID", skarn_pid.to_string())
        .env("SKARN_AUTH_LOG", "trace")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(fs::File::create(log).unwrap());
    // Only this child inherits the link: its close-on-exec flag is cleared after the fork, in
    // the child alone, so the children other tests start at the same moment get none of it.
    unsafe {
        command.pre_exec(move || {
            if libc::fcntl(fd, libc::F_SETFD, 0) < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let child = command.spawn().unwrap();
    drop(link);
    child
}

fn proc_status_field(path: &str, field: &str) -> String {
    let status = fs::read_to_string(path).unwrap();
    status
        .lines()
        .find_map(|line| line.strip_prefix(&format!("{field}:")))
        .unwrap_or_else(|| panic!("no {field} in {path}"))
        .trim()
        .to_string()
}

/// `VmLck: 12 kB` → 12.
fn kib(value: &str) -> u64 {
    value.trim_end_matches("kB").trim().parse().unwrap()
}

#[test]
fn build_info_names_the_build_and_the_seams() {
    let out = Command::new(BINARY).arg("--build-info").output().unwrap();
    assert!(out.status.success());
    let line = String::from_utf8(out.stdout).unwrap();
    let seams = if cfg!(feature = "test-seams") { "yes" } else { "no" };
    assert_eq!(
        line,
        format!(
            "skarn-auth {} build={} test-seams={seams}\n",
            env!("CARGO_PKG_VERSION"),
            BUILD_ID.hex()
        )
    );
    let out = Command::new(BINARY).arg("--frobnicate").output().unwrap();
    assert_eq!(out.status.code(), Some(2));
}

/// 01 §3.2: exit 2 without a valid link, 0 when the parent is not the Skarn named.
#[test]
fn entry_checks() {
    let out = Command::new(BINARY)
        .env_remove("SKARN_PID")
        .env_remove("SKARN_HELPER_FD")
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2));

    // stdin is no link.
    let out = Command::new(BINARY)
        .env("SKARN_PID", std::process::id().to_string())
        .env("SKARN_HELPER_FD", "0")
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2), "{}", String::from_utf8_lossy(&out.stderr));

    // A Skarn that is not the parent: an orphan leaves quietly.
    let mut auth = Auth::spawn_binary(Path::new(BINARY), 1);
    assert_eq!(auth.wait().code(), Some(0));
}

#[test]
fn a_build_mismatch_exits_2_and_a_message_before_hello_is_a_protocol_error() {
    let mut auth = Auth::spawn();
    auth.send(ToAuth::Hello(SkarnAuthHello {
        build: BuildId([0; 16]),
        skarn_pid: std::process::id(),
        config: Stacks::new().config("permit"),
        locked: false,
    }));
    assert_eq!(auth.wait().code(), Some(2));
    assert!(
        auth.log_text().contains("built from another tree"),
        "{}",
        auth.log_text()
    );

    let mut auth = Auth::spawn();
    auth.send(ToAuth::LockState { locked: true });
    assert_eq!(auth.wait().code(), Some(1));

    let stacks = Stacks::new();
    let mut auth = Auth::started(stacks.config("permit"));
    assert_eq!(auth.pam_status(), ServiceState::Ready);
    auth.send(ToAuth::Hello(SkarnAuthHello {
        build: BUILD_ID,
        skarn_pid: std::process::id(),
        config: stacks.config("permit"),
        locked: false,
    }));
    assert_eq!(auth.wait().code(), Some(1), "a second hello");
}

/// 01 §3.2: link EOF, `Shutdown` and SIGTERM all end with status 0.
#[test]
fn it_ends_cleanly() {
    let stacks = Stacks::new();
    let mut auth = Auth::started(stacks.config("permit"));
    auth.pam_status();
    auth.send(ToAuth::Shutdown);
    assert_eq!(auth.wait().code(), Some(0));

    let mut auth = Auth::started(stacks.config("permit"));
    auth.pam_status();
    let (dead, _) = Peer::pair().unwrap();
    let peer = std::mem::replace(&mut auth.peer, dead);
    peer.close();
    assert_eq!(auth.wait().code(), Some(0));

    let mut auth = Auth::started(stacks.config("permit"));
    auth.pam_status();
    unsafe { libc::kill(auth.child.id() as i32, libc::SIGTERM) };
    let status = auth.wait();
    assert_eq!((status.code(), status.signal()), (Some(0), None));
}

#[test]
fn permit_unlocks_and_deny_is_wrong() {
    let stacks = Stacks::new();
    let mut auth = Auth::started(stacks.config("permit"));
    assert_eq!(auth.pam_status(), ServiceState::Ready);
    auth.try_unlock(1, "anything");
    assert_eq!(auth.result(1), UnlockOutcome::Unlocked);

    let mut auth = Auth::started(stacks.config("deny"));
    assert_eq!(auth.pam_status(), ServiceState::Ready);
    auth.try_unlock(1, SENTINEL);
    assert_eq!(auth.result(1), UnlockOutcome::Wrong);

    // A reload to another stack takes effect for the next attempt.
    auth.send(ToAuth::Config(stacks.config("permit")));
    assert_eq!(auth.pam_status(), ServiceState::Ready);
    auth.try_unlock(2, "x");
    assert_eq!(auth.result(2), UnlockOutcome::Unlocked);
}

/// The sentinel unlocks, anything else does not, and no log line of skarn-auth's (at `trace`)
/// holds it.
#[test]
fn the_password_reaches_pam_and_no_log() {
    let stacks = Stacks::new();
    let mut auth = Auth::started(stacks.config("sentinel"));
    assert_eq!(auth.pam_status(), ServiceState::Ready);
    auth.try_unlock(1, "not-it");
    assert_eq!(auth.result(1), UnlockOutcome::Wrong);
    auth.try_unlock(2, &format!("{SENTINEL}x"));
    assert_eq!(auth.result(2), UnlockOutcome::Wrong);
    auth.try_unlock(3, SENTINEL);
    assert_eq!(auth.result(3), UnlockOutcome::Unlocked);
    auth.send(ToAuth::Shutdown);
    auth.wait();
    let log = auth.log_text();
    assert!(log.contains("unlock-try"), "the link logs kinds at trace: {log}");
    assert!(!log.contains(SENTINEL) && !log.contains("not-it"), "{log}");
}

/// A stack that asks twice: the password answers the first prompt, the second goes to Skarn as
/// `UnlockPrompt` and its answer comes back as `UnlockRespond`.
#[test]
fn a_second_prompt_goes_to_skarn() {
    let stacks = Stacks::new();
    let mut auth = Auth::started(stacks.config("two-prompts"));
    assert_eq!(auth.pam_status(), ServiceState::Ready);

    auth.try_unlock(1, SENTINEL);
    let FromAuth::UnlockPrompt {
        attempt: 1,
        echo: false,
        text,
    } = auth.recv()
    else {
        panic!("expected a prompt");
    };
    assert!(!text.is_empty());
    auth.send(ToAuth::UnlockRespond {
        attempt: 1,
        secret: Secret::from_bytes(SECOND.as_bytes()).unwrap(),
    });
    assert_eq!(auth.result(1), UnlockOutcome::Unlocked);

    // A wrong second answer.
    auth.try_unlock(2, SENTINEL);
    assert!(matches!(auth.recv(), FromAuth::UnlockPrompt { attempt: 2, .. }));
    auth.send(ToAuth::UnlockRespond {
        attempt: 2,
        secret: Secret::from_bytes(b"000000").unwrap(),
    });
    assert_eq!(auth.result(2), UnlockOutcome::Wrong);

    // A wrong first answer never gets to the second prompt.
    auth.try_unlock(3, "wrong");
    assert_eq!(auth.result(3), UnlockOutcome::Wrong);

    // Cancelled while PAM waits: the attempt fails, and an answer to another attempt is ignored.
    auth.try_unlock(4, SENTINEL);
    assert!(matches!(auth.recv(), FromAuth::UnlockPrompt { attempt: 4, .. }));
    auth.send(ToAuth::UnlockRespond {
        attempt: 3,
        secret: Secret::from_bytes(SECOND.as_bytes()).unwrap(),
    });
    auth.send(ToAuth::UnlockCancel { attempt: 4 });
    assert_eq!(auth.result(4), UnlockOutcome::Error("cancelled".into()));

    // A new attempt while one waits supersedes it.
    auth.try_unlock(5, SENTINEL);
    assert!(matches!(auth.recv(), FromAuth::UnlockPrompt { attempt: 5, .. }));
    auth.try_unlock(6, SENTINEL);
    assert_eq!(auth.result(5), UnlockOutcome::Error("cancelled".into()));
    assert!(matches!(auth.recv(), FromAuth::UnlockPrompt { attempt: 6, .. }));
    auth.send(ToAuth::UnlockRespond {
        attempt: 6,
        secret: Secret::from_bytes(SECOND.as_bytes()).unwrap(),
    });
    assert_eq!(auth.result(6), UnlockOutcome::Unlocked);
}

/// PAM's messages reach Skarn as `UnlockInfo`; a failing account step is an error, not "wrong".
#[test]
fn messages_and_account_failures() {
    let stacks = Stacks::new();
    let mut auth = Auth::started(stacks.config("info"));
    assert_eq!(auth.pam_status(), ServiceState::Ready);
    auth.try_unlock(1, "x");
    assert_eq!(
        auth.recv(),
        FromAuth::UnlockInfo {
            attempt: 1,
            error: false,
            text: "Hello from PAM".into()
        }
    );
    assert_eq!(auth.result(1), UnlockOutcome::Unlocked);

    let mut auth = Auth::started(stacks.config("expired"));
    auth.pam_status();
    auth.try_unlock(1, "x");
    assert!(matches!(auth.result(1), UnlockOutcome::Error(_)));
}

/// PN-37 and 04 §1.4: no service file, or an unsafe directory, makes PAM unavailable, and an
/// attempt then fails without unlocking; fixing the directory makes it ready at the next attempt.
#[test]
fn missing_or_unsafe_stacks_are_unavailable() {
    let stacks = Stacks::new();
    let mut auth = Auth::started(stacks.config("no-such-service"));
    let ServiceState::Unavailable {
        reason: Unavailable::NotInstalled,
        detail,
    } = auth.pam_status()
    else {
        panic!("expected NotInstalled");
    };
    assert!(detail.contains("no-such-service"), "{detail}");
    auth.try_unlock(1, SENTINEL);
    assert!(matches!(auth.result(1), UnlockOutcome::Error(_)));

    let mut auth = Auth::started(stacks.config("permit"));
    assert_eq!(auth.pam_status(), ServiceState::Ready);
    set_mode(&stacks.dir.path().join("permit"), 0o666);
    auth.try_unlock(1, "x");
    assert!(matches!(
        auth.pam_status(),
        ServiceState::Unavailable {
            reason: Unavailable::Denied,
            ..
        }
    ));
    assert!(matches!(auth.result(1), UnlockOutcome::Error(_)));
    set_mode(&stacks.dir.path().join("permit"), 0o644);
    auth.try_unlock(2, "x");
    assert_eq!(auth.pam_status(), ServiceState::Ready);
    assert_eq!(auth.result(2), UnlockOutcome::Unlocked);
}

/// 01 §8.4, contract A27: not dumpable (its `/proc` files are root's and its environment cannot
/// be read), no `no_new_privs` (`unix_chkpwd` is setuid), and after 100 attempts at most 64 KiB
/// locked, the 100th still unlocking.
#[test]
fn hardening_and_locked_memory_after_100_attempts() {
    let stacks = Stacks::new();
    let mut auth = Auth::started(stacks.config("sentinel"));
    assert_eq!(auth.pam_status(), ServiceState::Ready);

    let pid = auth.child.id();
    let err = fs::read(format!("/proc/{pid}/environ")).unwrap_err();
    assert_eq!(
        err.kind(),
        std::io::ErrorKind::PermissionDenied,
        "dumpable processes' environ is readable"
    );
    let me = rustix::process::getuid().as_raw();
    if me != 0 {
        let owner = fs::metadata(format!("/proc/{pid}/environ")).unwrap().uid();
        assert_ne!(owner, me, "a non-dumpable process's /proc files are not the user's");
    }
    if proc_status_field("/proc/self/status", "NoNewPrivs") == "0" {
        assert_eq!(auth.status_field("NoNewPrivs"), "0");
    } else {
        println!("SKIP: NoNewPrivs check (the test itself runs with no_new_privs)");
    }

    for attempt in 1..100 {
        auth.try_unlock(attempt, &format!("wrong-{attempt}"));
        assert_eq!(auth.result(attempt), UnlockOutcome::Wrong, "attempt {attempt}");
    }
    auth.try_unlock(100, SENTINEL);
    assert_eq!(auth.result(100), UnlockOutcome::Unlocked, "the 100th attempt");
    let locked = kib(&auth.status_field("VmLck"));
    println!("VmLck after 100 attempts: {locked} kB");
    assert!(locked <= 64, "VmLck {locked} kB after 100 attempts");
}

/// Contract A10: a skarn-auth whose canonical path is `<tree>/target/<profile>/skarn-auth`, with
/// `<tree>/Cargo.toml`, uses `<tree>/data/pam/` when the system has no such service, and says so
/// once; the same binary elsewhere does not.
#[test]
fn an_uninstalled_build_uses_its_trees_pam_directory() {
    let service = format!("skarn-auth-test-{}", std::process::id());
    for dir in ["/etc/pam.d", "/usr/lib/pam.d"] {
        assert!(!Path::new(dir).join(&service).exists());
    }
    let root = private_dir();
    let tree = root.path().join("tree");
    fs::create_dir_all(tree.join("target/debug")).unwrap();
    fs::create_dir_all(tree.join("data/pam")).unwrap();
    set_mode(&tree.join("data/pam"), 0o755);
    write(&tree.join("Cargo.toml"), "[workspace]\n", 0o644);
    write(
        &tree.join("data/pam").join(&service),
        "auth required pam_permit.so\naccount required pam_permit.so\n",
        0o644,
    );
    let exe = tree.join("target/debug/skarn-auth");
    if fs::hard_link(BINARY, &exe).is_err() {
        fs::copy(BINARY, &exe).unwrap();
    }
    let config = AuthHelperConfig {
        pam_service: service.clone(),
        pam_config_dir: None,
        polkit_agent: false,
    };

    let mut auth = Auth::started_binary(&exe, config.clone());
    assert_eq!(auth.pam_status(), ServiceState::Ready);
    auth.try_unlock(1, "x");
    assert_eq!(auth.result(1), UnlockOutcome::Unlocked);
    auth.send(ToAuth::Shutdown);
    auth.wait();
    let log = auth.log_text();
    let file = tree.join("data/pam").join(&service);
    // The helper names the file by its resolved path: the tree may sit behind a symlinked target
    // directory, so either spelling counts.
    let spellings = [file.display().to_string(), fs::canonicalize(&file).unwrap().display().to_string()];
    let named: Vec<&str> = log
        .lines()
        .filter(|line| line.contains(" INFO ") && spellings.iter().any(|path| line.contains(path.as_str())))
        .collect();
    assert_eq!(named.len(), 1, "one info line names the file: {log}");

    // The binary where cargo put it (a target directory of its own, not `<tree>/target`) has no
    // such tree, and nothing else is looked at.
    let mut auth = Auth::started(config);
    assert!(matches!(
        auth.pam_status(),
        ServiceState::Unavailable {
            reason: Unavailable::NotInstalled,
            ..
        }
    ));
}
