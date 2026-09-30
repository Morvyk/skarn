//! The port under test (04 TD12, contract A30): copied read-only from `$SKARN_E2E_QS_CONFIG`
//! (default `~/.config/quickshell/skarn`; `make e2e` points it at a fresh export of the port's
//! `main`) into the session's `XDG_CONFIG_HOME`, started as `qs -c skarn`, and driven with
//! `qs -c skarn ipc call`.
//!
//! The copy differs from the port in one file: `pam/password.conf` authenticates with
//! `pam_exec` against [`TEST_PASSWORD`] instead of the user's password, so the lock screen can
//! be unlocked by a test and the user's account is never asked. The checking script lives
//! outside the copy. The source is only read; `.git` is not copied.
//!
//! **Offline and away from the user's files.** Every session's `qs` gets the port's test seams
//! ([`seams`]): no request leaves the machine (no place lookup, no forecast but the fixture's, no
//! exchange rates), the GPU dials read a command's fixed line instead of `nvidia-smi`, the
//! wallpaper picker lists a folder of the session's, and web searches and the power menu's
//! verbs are written to files of the session's instead of being carried out.

use std::ffi::{OsStr, OsString};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

use crate::dirs::{Env, PrivateDirs};
use crate::session::Session;
use crate::testctl::LogicalRect;
use crate::{PATIENCE, wait_until};

/// The variable naming the Quickshell config to test.
pub const CONFIG_VAR: &str = "SKARN_E2E_QS_CONFIG";
/// The password the copy's PAM configuration accepts.
pub const TEST_PASSWORD: &str = "skarn-e2e";

/// Log lines that mean a QML error (QS-1).
const PROBLEMS: &[&str] = &[
    "ReferenceError",
    "TypeError",
    "is not defined",
    "Cannot assign",
    "qCritical",
];
/// Problems that are expected in a session without PipeWire, a polkit agent's bus or a tray
/// watcher (QS-1's allowlist).
const EXPECTED: &[&str] = &[
    "PipeWire",
    "pipewire",
    "polkit",
    "Polkit",
    "StatusNotifierWatcher",
    "tray",
];

/// No lookup of the weather's place, no exchange-rate download: nothing leaves the machine.
pub const OFFLINE: &str = "QS_SKARN_OFFLINE";
/// The forecast's URL: [`weather_fixture`].
pub const WEATHER_URL: &str = "QS_SKARN_WEATHER_URL";
/// A shell command printing `utilization,used_mib,total_mib` lines in place of `nvidia-smi`.
pub const GPU_STATS: &str = "QS_SKARN_GPU_STATS";
/// The folder the wallpaper picker lists.
pub const WALLPAPER_DIR: &str = "QS_SKARN_WALLPAPER_DIR";
/// The file web searches are appended to instead of being opened.
pub const OPEN_URL: &str = "QS_SKARN_OPEN_URL";
/// The file the power menu writes suspend, reboot and power off to instead of doing them.
pub const POWER_DRYRUN: &str = "QS_SKARN_POWER_DRYRUN";

/// What [`GPU_STATS`]'s command prints: the GPU 42 % busy, 1024 of 32768 MiB of VRAM used.
pub const GPU_LINE: (u32, u32, u32) = (42, 1024, 32768);

/// The Open-Meteo answer the forecast comes from.
pub fn weather_fixture() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures/open-meteo.json")
}

/// The port's test seams for the session in `dirs` (each is described where the port reads
/// it): the whole environment `qs` needs on top of the clients' to stay offline and in the
/// session's directories. Makes the wallpaper folder.
pub fn seams(dirs: &PrivateDirs) -> io::Result<Env> {
    let wallpapers = dirs.pictures.join("wallpapers");
    fs::create_dir_all(&wallpapers)?;
    let (gpu, used, total) = GPU_LINE;
    // The command keeps running, as nvidia-smi does, until the dials stop it.
    let gpu_stats = format!("printf '{gpu},{used},{total}\\n'; exec sleep 3600");
    let mut weather = OsString::from("file://");
    weather.push(weather_fixture());
    let seams: [(&str, OsString); 6] = [
        (OFFLINE, "1".into()),
        (WEATHER_URL, weather),
        (GPU_STATS, gpu_stats.into()),
        (WALLPAPER_DIR, wallpapers.into()),
        (OPEN_URL, dirs.path().join("open-url").into()),
        (POWER_DRYRUN, dirs.path().join("power-dryrun").into()),
    ];
    Ok(seams.into_iter().map(|(name, value)| (name.into(), value)).collect())
}

/// Where the port's bar on `output` shows `button` (`launcher`, `clock`, `notifications`,
/// `mixer`, `controlcentre`), globally: the bar's place from Skarn's IPC, the button's in the
/// bar from the port's debug state. Waits until the bar has laid it out.
pub fn bar_button(s: &Session, output: &str, button: &str) -> LogicalRect {
    let bar = s.ipc().wait_for_layer(
        |layer| layer.namespace == "quickshell-bar" && layer.output.as_deref() == Some(output),
        PATIENCE,
    );
    wait_until(&format!("the bar's {button} button on {output}"), PATIENCE, || {
        let state = s.qs_state();
        let bars = state["bars"].as_array()?;
        let rect = bars.iter().find(|b| b["screen"] == output)?["buttons"][button]
            .as_array()?
            .clone();
        let [x, y, width, height] = <[i32; 4]>::try_from(
            rect.iter()
                .map(|v| v.as_i64().and_then(|v| i32::try_from(v).ok()))
                .collect::<Option<Vec<i32>>>()?,
        )
        .ok()?;
        (width > 0 && height > 0).then(|| LogicalRect::new(bar.geometry.x + x, bar.geometry.y + y, width, height))
    })
}

/// The middle of `rect`, where a click lands.
pub fn centre(rect: LogicalRect) -> (f64, f64) {
    (
        f64::from(rect.x) + f64::from(rect.width) / 2.0,
        f64::from(rect.y) + f64::from(rect.height) / 2.0,
    )
}

/// Where the port is taken from.
pub fn port_source() -> PathBuf {
    if let Some(dir) = std::env::var_os(CONFIG_VAR) {
        return PathBuf::from(dir);
    }
    let home = std::env::var_os("HOME").expect("HOME is not set");
    Path::new(&home).join(".config/quickshell/skarn")
}

/// Copies the config at `source` to `<config_home>/quickshell/skarn` and replaces the copy's
/// `pam/password.conf` (when it has one) with the test PAM, whose script goes to `pam_dir`.
/// Returns the copy's path.
pub fn install(source: &Path, config_home: &Path, pam_dir: &Path) -> io::Result<PathBuf> {
    if !source.join("shell.qml").is_file() {
        return Err(io::Error::new(io::ErrorKind::NotFound, "no shell.qml there"));
    }
    let dest = config_home.join("quickshell").join("skarn");
    copy_tree(source, &dest)?;
    let password = dest.join("pam").join("password.conf");
    if password.exists() {
        fs::create_dir_all(pam_dir)?;
        let script = pam_dir.join("check-password");
        fs::write(&script, check_script())?;
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755))?;
        fs::write(&password, pam_config(&script))?;
    }
    Ok(dest)
}

/// The copy's `pam/password.conf`. A wrong password must reach `pam_deny` (`PAM_AUTH_ERR`):
/// `pam_exec` alone answers a failing script with `PAM_SYSTEM_ERR`, "System error" (the stack of
/// `dirs.rs`'s `pam_stack`, L54).
fn pam_config(script: &Path) -> String {
    format!(
        "# skarn-e2e: the test password, never the user's (04 TD12).\n\
         auth [success=1 default=ignore] pam_exec.so type=auth expose_authtok quiet {}\n\
         auth requisite pam_deny.so\n\
         auth required pam_permit.so\n\
         account required pam_permit.so\n",
        script.display()
    )
}

/// The script `pam_exec` runs: the password arrives on stdin, NUL-terminated.
fn check_script() -> String {
    format!("#!/bin/sh\n[ \"$(tr -d '\\000')\" = \"{TEST_PASSWORD}\" ]\n")
}

/// Copies a directory tree (files by content, `.git` left out).
fn copy_tree(from: &Path, to: &Path) -> io::Result<()> {
    fs::create_dir_all(to)?;
    for entry in fs::read_dir(from)? {
        let entry = entry?;
        let name = entry.file_name();
        if name == OsStr::new(".git") {
            continue;
        }
        let path = entry.path();
        let meta = fs::metadata(&path)?;
        if meta.is_dir() {
            copy_tree(&path, &to.join(&name))?;
        } else if meta.is_file() {
            fs::copy(&path, to.join(&name))?;
        }
    }
    Ok(())
}

/// Runs `qs` with `args` in the session's environment, waiting at most `timeout`.
fn run_qs(env: &Env, args: &[&str], timeout: Duration) -> Result<Output, String> {
    let child = Command::new("qs")
        .args(args)
        .env_clear()
        .envs(env)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|err| format!("cannot run qs: {err}"))?;
    let pid = child.id();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(child.wait_with_output());
    });
    match rx.recv_timeout(timeout) {
        Ok(output) => output.map_err(|err| err.to_string()),
        Err(_) => {
            if let Some(pid) = rustix::process::Pid::from_raw(pid as i32) {
                let _ = rustix::process::kill_process(pid, rustix::process::Signal::KILL);
            }
            Err(format!("qs {} took longer than {timeout:?}", args.join(" ")))
        }
    }
}

/// `qs -c skarn ipc call <target> <function> <args…>`: its stdout, trimmed.
pub fn call(env: &Env, target: &str, function: &str, args: &[&str]) -> Result<String, String> {
    let mut argv = vec!["-c", "skarn", "ipc", "call", target, function];
    argv.extend_from_slice(args);
    let output = run_qs(env, &argv, PATIENCE)?;
    if !output.status.success() {
        return Err(format!(
            "{}: {}{}",
            output.status,
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        ));
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

/// Waits until the `qs -c skarn` instance answers IPC (`qs ipc show`).
pub fn wait_ready(env: &Env) -> Result<(), String> {
    let deadline = Instant::now() + PATIENCE;
    let mut last = String::new();
    while Instant::now() < deadline {
        match run_qs(env, &["-c", "skarn", "ipc", "show"], PATIENCE) {
            Ok(output) if output.status.success() => return Ok(()),
            Ok(output) => last = String::from_utf8_lossy(&output.stderr).into_owned(),
            Err(err) => last = err,
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    Err(format!("no instance answered within {PATIENCE:?}: {last}"))
}

/// The lines of a `qs` log that report QML errors, minus the expected ones (QS-1).
pub fn log_problems(log: &str) -> Vec<&str> {
    log.lines()
        .filter(|line| PROBLEMS.iter().any(|problem| line.contains(problem)))
        .filter(|line| !EXPECTED.iter().any(|expected| line.contains(expected)))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_copy_has_the_test_pam_and_no_git() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("port");
        fs::create_dir_all(source.join("pam")).unwrap();
        fs::create_dir_all(source.join(".git/objects")).unwrap();
        fs::create_dir_all(source.join("bar")).unwrap();
        fs::write(source.join("shell.qml"), "ShellRoot {}\n").unwrap();
        fs::write(source.join("bar/Bar.qml"), "Item {}\n").unwrap();
        fs::write(source.join("pam/password.conf"), "auth required pam_unix.so\n").unwrap();
        fs::write(source.join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();

        let config = dir.path().join("config");
        let pam = dir.path().join("pam-scripts");
        let dest = install(&source, &config, &pam).unwrap();
        assert_eq!(dest, config.join("quickshell/skarn"));
        assert_eq!(fs::read_to_string(dest.join("bar/Bar.qml")).unwrap(), "Item {}\n");
        assert!(!dest.join(".git").exists());
        let conf = fs::read_to_string(dest.join("pam/password.conf")).unwrap();
        assert!(conf.contains("pam_exec.so type=auth expose_authtok"), "{conf}");
        assert!(
            conf.contains("auth requisite pam_deny.so"),
            "a wrong password must be an auth error: {conf}"
        );
        assert!(!conf.contains("pam_unix"));
        // The source is untouched.
        assert_eq!(
            fs::read_to_string(source.join("pam/password.conf")).unwrap(),
            "auth required pam_unix.so\n"
        );

        // The script accepts the test password only (as pam_exec hands it over: NUL-ended).
        let check = |password: &str| {
            let mut child = Command::new(pam.join("check-password"))
                .stdin(Stdio::piped())
                .spawn()
                .unwrap();
            use std::io::Write;
            child
                .stdin
                .take()
                .unwrap()
                .write_all(format!("{password}\0").as_bytes())
                .unwrap();
            child.wait().unwrap().success()
        };
        assert!(check(TEST_PASSWORD));
        assert!(!check("wrong"));
        assert!(!check(""));
    }

    #[test]
    fn the_seams_keep_qs_offline_and_in_the_session() {
        let dirs = PrivateDirs::new().unwrap();
        let seams = seams(&dirs).unwrap();
        let get = |name: &str| seams.get(OsStr::new(name)).unwrap_or_else(|| panic!("no {name}"));
        assert_eq!(get(OFFLINE), "1");
        let weather = get(WEATHER_URL).to_str().unwrap();
        let fixture = weather.strip_prefix("file:///").expect("a file URL");
        assert!(Path::new("/").join(fixture).is_file(), "{weather}");
        for name in [WALLPAPER_DIR, OPEN_URL, POWER_DRYRUN] {
            assert!(
                Path::new(get(name)).starts_with(dirs.path()),
                "{name} is outside the session"
            );
        }
        assert!(Path::new(get(WALLPAPER_DIR)).is_dir());
        // The GPU command prints its line (and would then wait).
        let command = get(GPU_STATS).to_str().unwrap().replace("exec sleep 3600", "true");
        let out = Command::new("sh").args(["-c", &command]).output().unwrap();
        assert_eq!(String::from_utf8(out.stdout).unwrap(), "42,1024,32768\n");
    }

    #[test]
    fn a_config_without_shell_qml_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        assert!(install(dir.path(), &dir.path().join("c"), &dir.path().join("p")).is_err());
    }

    #[test]
    fn log_problems_skip_the_expected_ones() {
        let log = "qml: ok\nfile.qml:3: ReferenceError: foo is not defined\n\
                   WARN: TypeError in PipeWire node\nqCritical: tray watcher\nCannot assign to x\n";
        assert_eq!(
            log_problems(log),
            vec!["file.qml:3: ReferenceError: foo is not defined", "Cannot assign to x"]
        );
    }
}
