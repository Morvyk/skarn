//! Delivery (04 §2.3, §3.2, §3.3; contract S2.DEL.1): plain tests that start no session and so are
//! not gated. They run the repository's own `tools/cargo-runner.sh` and `Makefile` with fakes in
//! place of cargo and the binaries, so they prove what those files do without a release build:
//!
//! * `cargo run [--release]` builds the portal, the file chooser and both panel helpers with the
//!   profile Skarn was built with, and Skarn's one-shot tools build nothing;
//! * `make install` installs the helpers 0755 and the PAM service 0644 with exactly U6's two
//!   `pam_unix` lines, refuses a skarn-auth built with test seams before installing anything, and
//!   `make uninstall` takes every file back out.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::Mutex;

/// Held while a test writes its fake executables and runs them. A fork in one test thread while
/// another holds a new script open for writing would keep that file open in the child until it
/// execs, and executing the script meanwhile fails with ETXTBSY; this binary starts processes only
/// under the lock, so no such fork exists.
static PROCESSES: Mutex<()> = Mutex::new(());

/// The repository's root: e2e/ is one of its workspace members.
fn repo() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap().to_path_buf()
}

fn lock() -> std::sync::MutexGuard<'static, ()> {
    PROCESSES.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Writes an executable shell script.
fn script(path: &Path, body: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, format!("#!/bin/sh\n{body}")).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

fn describe(output: &Output) -> String {
    format!(
        "status {}\nstdout:\n{}\nstderr:\n{}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

/// A fake cargo that records each invocation's arguments as a line and exits with `status`, and a
/// fake `target/<profile>/skarn` that records its own.
struct Runner {
    dir: tempfile::TempDir,
}

impl Runner {
    fn new(cargo_status: u8) -> Runner {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        script(
            &root.join("cargo"),
            &format!("echo \"$*\" >> '{}/cargo.log'\nexit {cargo_status}\n", root.display()),
        );
        Runner { dir }
    }

    /// A binary cargo would run, at `<tmp>/target/<profile>/<name>`, recording its arguments.
    fn binary(&self, profile: &str, name: &str) -> PathBuf {
        let path = self.dir.path().join("target").join(profile).join(name);
        script(
            &path,
            &format!("echo \"$*\" >> '{}/ran.log'\n", self.dir.path().display()),
        );
        path
    }

    /// Runs the runner as cargo does: the binary, then its arguments.
    fn run(&self, binary: &Path, args: &[&str]) -> Output {
        Command::new(repo().join("tools/cargo-runner.sh"))
            .arg(binary)
            .args(args)
            .env("CARGO", self.dir.path().join("cargo"))
            .env("CARGO_MANIFEST_DIR", "/nonexistent/skarn")
            .output()
            .unwrap()
    }

    fn log(&self, name: &str) -> Vec<String> {
        fs::read_to_string(self.dir.path().join(name))
            .unwrap_or_default()
            .lines()
            .map(str::to_owned)
            .collect()
    }
}

/// The packages the runner builds before Skarn: everything Skarn starts itself.
const HELPERS: &str = "-p xdg-desktop-portal-skarn -p skarn-file-chooser -p skarn-panel-helper -p skarn-auth";

#[test]
fn the_runner_builds_every_helper_with_skarns_profile() {
    let _guard = lock();
    for (profile, profile_args) in [
        ("debug", ""),
        ("release", "--release "),
        ("profiling", "--profile profiling "),
    ] {
        let runner = Runner::new(0);
        let skarn = runner.binary(profile, "skarn");
        let output = runner.run(&skarn, &["--headless", "--config", "a b.toml"]);
        assert!(output.status.success(), "{profile}: {}", describe(&output));
        assert_eq!(
            runner.log("cargo.log"),
            [format!(
                "build {profile_args}--manifest-path /nonexistent/skarn/Cargo.toml {HELPERS}"
            )],
            "{profile}"
        );
        // Skarn itself then runs with its arguments untouched.
        assert_eq!(runner.log("ran.log"), ["--headless --config a b.toml"], "{profile}");
        // skarn-auth is never built with its test seams here (04 D8).
        assert!(!runner.log("cargo.log")[0].contains("test-seams"));
    }
}

#[test]
fn the_runner_builds_nothing_for_skarns_one_shot_tools() {
    let _guard = lock();
    for args in [
        &["--check-config", "config.toml"][..],
        &["--ui-preview", "out"],
        &["--test-renderer"],
        &["--help"],
        &["-h"],
        &["msg", "version"],
    ] {
        let runner = Runner::new(0);
        let skarn = runner.binary("release", "skarn");
        let output = runner.run(&skarn, args);
        assert!(output.status.success(), "{args:?}: {}", describe(&output));
        assert_eq!(
            runner.log("cargo.log"),
            Vec::<String>::new(),
            "{args:?} built something"
        );
        assert_eq!(runner.log("ran.log"), [args.join(" ")], "{args:?}");
    }
}

#[test]
fn the_runner_leaves_other_binaries_alone() {
    let _guard = lock();
    let runner = Runner::new(0);
    // A test binary (skarn-<hash>) and a helper run by `cargo run -p`.
    for name in ["skarn-0123456789abcdef", "skarn-panel-helper"] {
        let binary = runner.binary("debug", name);
        let output = runner.run(&binary, &["--build-info"]);
        assert!(output.status.success(), "{name}: {}", describe(&output));
    }
    assert_eq!(runner.log("cargo.log"), Vec::<String>::new());
    assert_eq!(runner.log("ran.log"), ["--build-info", "--build-info"]);
}

#[test]
fn a_failed_helper_build_stops_the_runner() {
    let _guard = lock();
    let runner = Runner::new(101);
    let skarn = runner.binary("debug", "skarn");
    let output = runner.run(&skarn, &[]);
    assert!(!output.status.success(), "{}", describe(&output));
    assert_eq!(runner.log("cargo.log").len(), 1);
    assert_eq!(
        runner.log("ran.log"),
        Vec::<String>::new(),
        "Skarn ran without its helpers"
    );
}

/// `make` on the repository's Makefile with a fake cargo (`true`: `build` does nothing) and a
/// target directory of fake release binaries, installing under a temporary DESTDIR. `make`
/// answers `None` when make is not installed.
struct Install {
    dir: tempfile::TempDir,
}

impl Install {
    fn new(auth_seams: &str) -> Install {
        let dir = tempfile::tempdir().unwrap();
        let release = dir.path().join("target/release");
        for name in [
            "skarn",
            "skarn-settings",
            "skarn-settings-hardware",
            "xdg-desktop-portal-skarn",
            "skarn-file-chooser",
            "skarn-panel-helper",
        ] {
            script(&release.join(name), "exit 0\n");
        }
        script(
            &release.join("skarn-auth"),
            &format!("[ \"$1\" = --build-info ] && echo 'skarn-auth 0.1.0 build=00 test-seams={auth_seams}'\n"),
        );
        Install { dir }
    }

    fn dest(&self) -> PathBuf {
        self.dir.path().join("dest")
    }

    fn make(&self, target: &str) -> Option<Output> {
        self.make_with(target, &[])
    }

    /// `make` with more variables on its command line.
    fn make_with(&self, target: &str, vars: &[&str]) -> Option<Output> {
        let output = Command::new("make")
            .arg("-C")
            .arg(repo())
            .arg(target)
            .arg("CARGO=true")
            .arg(format!("CARGO_TARGET_DIR={}", self.dir.path().join("target").display()))
            .arg(format!("DESTDIR={}", self.dest().display()))
            .args(["PREFIX=/usr", "LIBEXECDIR=/usr/lib"])
            .args(vars)
            // Nothing from the environment the tests run in: `make e2e` runs them under make.
            .env_remove("MAKEFLAGS")
            .env_remove("MFLAGS")
            .env_remove("MAKELEVEL")
            .env_remove("BINDIR")
            .env_remove("DATADIR")
            .env_remove("SKARN_LIBEXECDIR")
            .env_remove("PAMDIR")
            .output();
        match output {
            Ok(output) => Some(output),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                println!("SKIP: make is not installed");
                None
            }
            Err(err) => panic!("cannot run make: {err}"),
        }
    }

    /// Every file under DESTDIR, relative to it, with its permission bits.
    fn files(&self) -> Vec<(String, u32)> {
        fn walk(dir: &Path, root: &Path, out: &mut Vec<(String, u32)>) {
            let Ok(entries) = fs::read_dir(dir) else { return };
            for entry in entries {
                let path = entry.unwrap().path();
                let meta = fs::symlink_metadata(&path).unwrap();
                if meta.is_dir() {
                    walk(&path, root, out);
                } else {
                    let name = path.strip_prefix(root).unwrap().to_string_lossy().into_owned();
                    out.push((format!("/{name}"), meta.permissions().mode() & 0o7777));
                }
            }
        }
        let mut files = Vec::new();
        walk(&self.dest(), &self.dest(), &mut files);
        files.sort();
        files
    }
}

#[test]
fn make_install_installs_the_helpers_and_the_pam_service() {
    let _guard = lock();
    let install = Install::new("no");
    let Some(output) = install.make("install") else { return };
    assert!(output.status.success(), "{}", describe(&output));

    let files = install.files();
    for (path, mode) in [
        ("/usr/bin/skarn", 0o755),
        ("/usr/bin/skarn-settings", 0o755),
        ("/usr/lib/skarn/skarn-settings-hardware", 0o755),
        ("/usr/share/applications/skarn-settings.desktop", 0o644),
        ("/usr/share/icons/hicolor/scalable/apps/skarn-settings.svg", 0o644),
        ("/usr/lib/skarn/xdg-desktop-portal-skarn", 0o755),
        ("/usr/lib/skarn/skarn-file-chooser", 0o755),
        ("/usr/lib/skarn/skarn-panel-helper", 0o755),
        ("/usr/lib/skarn/skarn-auth", 0o755),
        // PAMDIR does not follow PREFIX: PAM reads /etc/pam.d whatever the prefix.
        ("/etc/pam.d/skarn-lock", 0o644),
    ] {
        assert!(
            files.contains(&(path.to_owned(), mode)),
            "{path} {mode:o} not in {files:?}"
        );
    }
    // Nothing is setuid, setgid or sticky, and nothing is writable but by its owner (04 §5).
    for (path, mode) in &files {
        assert_eq!(mode & 0o7022, 0, "{path} has mode {mode:o}");
    }

    // U6 (contract A10): pam_unix alone, no `include login`, so no pam_faillock.
    let pam = fs::read_to_string(install.dest().join("etc/pam.d/skarn-lock")).unwrap();
    let rules: Vec<Vec<&str>> = pam
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .map(|line| line.split_whitespace().collect())
        .collect();
    assert_eq!(
        rules,
        [
            ["auth", "required", "pam_unix.so"],
            ["account", "required", "pam_unix.so"]
        ]
    );
    assert_eq!(pam, fs::read_to_string(repo().join("data/pam/skarn-lock")).unwrap());

    let Some(output) = install.make("uninstall") else {
        return;
    };
    assert!(output.status.success(), "{}", describe(&output));
    assert_eq!(
        install.files(),
        Vec::<(String, u32)>::new(),
        "make uninstall left files behind"
    );
}

#[test]
fn make_install_refuses_a_skarn_auth_with_test_seams() {
    let _guard = lock();
    let install = Install::new("yes");
    let Some(output) = install.make("install") else { return };
    assert!(!output.status.success(), "{}", describe(&output));
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("test seams"),
        "{}",
        describe(&output)
    );
    // Refused before anything was installed, not after.
    assert_eq!(install.files(), Vec::<(String, u32)>::new());
}

#[test]
fn make_install_takes_the_pam_directory_from_pamdir() {
    let _guard = lock();
    let install = Install::new("no");
    let Some(output) = install.make_with("install", &["PAMDIR=/usr/lib/pam.d"]) else {
        return;
    };
    assert!(output.status.success(), "{}", describe(&output));
    assert!(
        install
            .files()
            .contains(&("/usr/lib/pam.d/skarn-lock".to_owned(), 0o644)),
        "{:?}",
        install.files()
    );
    assert!(!install.dest().join("etc").exists());
    let Some(output) = install.make_with("uninstall", &["PAMDIR=/usr/lib/pam.d"]) else {
        return;
    };
    assert!(output.status.success(), "{}", describe(&output));
    assert_eq!(install.files(), Vec::<(String, u32)>::new());
}
