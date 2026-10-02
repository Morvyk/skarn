//! Landlock and `no_new_privs` cover every thread (contract A28, 01 §14.2 HLP.1).
//!
//! Both are per thread, inherited only by what a thread starts afterwards, so this test needs a
//! main thread of its own: it has no libtest harness (`harness = false`). The test process sets up
//! a temporary tree and runs itself again as the sandboxed child, which applies the sandbox exactly
//! as `main` does (from the environment's XDG directories) while it is the only thread, then starts
//! the runtime, a blocking task and a thread made like `panel-pw`, and checks from each that a write
//! outside the allowed directories fails and one inside succeeds, and that every task of the
//! process has `NoNewPrivs: 1`. The parent, unsandboxed, removes the tree afterwards.
//!
//! The same child checks the rfkill seam (05 §4.1: the device and nothing else beside it is
//! writable) and the hardening (`PR_SET_DUMPABLE 0`, `RLIMIT_CORE 0`, 05 §4.2).
//!
//! Skips (prints `SKIP: Landlock ...`) on a kernel without Landlock.

use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

use skarn_panel_helper::sandbox::{self, Outcome, Plan};
use skarn_panel_helper::{Dirs, Seams, runtime, spawn_thread};

/// Set in the child: the temporary tree's root.
const CHILD_ENV: &str = "SKARN_PANEL_HELPER_SANDBOX_CHILD";

/// The child's exit code for "Landlock is not supported here".
const SKIP: u8 = 77;

fn main() -> ExitCode {
    // libtest's arguments (`--nocapture`, a filter) are ignored: there is one test.
    match std::env::var_os(CHILD_ENV) {
        Some(root) => child(Path::new(&root)),
        None => parent(),
    }
}

fn parent() -> ExitCode {
    let dir = tempfile::tempdir().expect("a temporary directory");
    let root = dir.path();
    std::fs::create_dir_all(root.join("outside")).unwrap();
    let status = Command::new(std::env::current_exe().unwrap())
        .env_clear()
        .env(CHILD_ENV, root)
        .env("HOME", root.join("home"))
        .env("XDG_STATE_HOME", root.join("state"))
        .env("XDG_CACHE_HOME", root.join("cache"))
        .env("XDG_DATA_HOME", root.join("data"))
        .status()
        .expect("cannot run the sandboxed child");
    match status.code() {
        Some(0) => {
            println!("test sandbox_applies_to_every_thread ... ok");
            ExitCode::SUCCESS
        }
        Some(code) if code == i32::from(SKIP) => {
            println!("SKIP: Landlock is not supported by this kernel");
            ExitCode::SUCCESS
        }
        _ => {
            println!("test sandbox_applies_to_every_thread ... FAILED ({status})");
            ExitCode::FAILURE
        }
    }
}

/// A write of a new file at `path`: `Ok` or the error's kind.
fn write(path: &Path) -> Result<(), ErrorKind> {
    std::fs::write(path, b"x").map_err(|err| err.kind())
}

fn threads_have_no_new_privs() -> Vec<String> {
    let mut missing = Vec::new();
    for task in std::fs::read_dir("/proc/self/task").unwrap().flatten() {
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

/// The process is not dumpable and its core limit is 0, as `sandbox::harden` makes it.
fn check_hardening() {
    assert_eq!(
        rustix::process::dumpable_behavior().expect("PR_GET_DUMPABLE"),
        rustix::process::DumpableBehavior::NotDumpable
    );
    let limits = std::fs::read_to_string("/proc/self/limits").unwrap();
    let core = limits
        .lines()
        .find(|line| line.starts_with("Max core file size"))
        .expect("a core limit");
    let fields: Vec<&str> = core.split_whitespace().collect();
    assert_eq!(&fields[fields.len() - 3..], ["0", "0", "bytes"], "{core}");
}

fn thread_count() -> usize {
    std::fs::read_dir("/proc/self/task").unwrap().count()
}

fn child(root: &Path) -> ExitCode {
    assert_eq!(thread_count(), 1, "the child starts with one thread");
    let dirs = Dirs::from_env().expect("the XDG directories");
    let favourites = root.join("favourites/favourites.json");
    // The seam file must exist when the ruleset is made: a rule needs an open path.
    let rfkill = root.join("outside/rfkill");
    std::fs::write(&rfkill, b"").unwrap();
    let seams = Seams {
        rfkill: Some(rfkill.clone()),
        ..Seams::default()
    };
    let plan = Plan::new(&dirs, &favourites, &seams);
    assert!(sandbox::harden(false).is_empty(), "hardening failed");
    check_hardening();
    let (outcome, uncreated) = sandbox::apply(true, &plan).expect("the sandbox applies");
    assert!(uncreated.is_empty(), "{uncreated:?}");
    match outcome {
        Outcome::Unsupported => return ExitCode::from(SKIP),
        Outcome::Full | Outcome::Partial => {}
        Outcome::Off => panic!("the sandbox was asked for"),
    }

    let outside = root.join("outside");
    // The seam file is writable (appended to, as `rfkill::set_blocked` does), its neighbours are not.
    let seam = skarn_panel_helper::services::rfkill::set_blocked(
        &rfkill,
        skarn_panel_helper::services::rfkill::Kind::Bluetooth,
        true,
    );
    assert!(seam.is_ok(), "the rfkill seam is not writable: {seam:?}");
    assert_eq!(
        std::fs::read(&rfkill).unwrap().len(),
        skarn_panel_helper::services::rfkill::EVENT_SIZE
    );
    let neighbour = outside.join("rfkill-neighbour");
    assert_eq!(
        write(&neighbour),
        Err(ErrorKind::PermissionDenied),
        "a file beside the seam"
    );
    let allowed = [
        dirs.state.join("x"),
        dirs.cache.join("x"),
        dirs.thumbnails.join("x"),
        dirs.qalculate.join("x"),
        root.join("favourites/x"),
    ];
    let check = std::sync::Arc::new(move |who: &str| -> Result<(), String> {
        let denied = write(&outside.join(format!("{who}-file")));
        if denied != Err(ErrorKind::PermissionDenied) {
            return Err(format!(
                "{who}: a write outside the allowed directories gave {denied:?}"
            ));
        }
        let mkdir = std::fs::create_dir(outside.join(format!("{who}-dir"))).map_err(|err| err.kind());
        if mkdir != Err(ErrorKind::PermissionDenied) {
            return Err(format!("{who}: a directory outside gave {mkdir:?}"));
        }
        for path in &allowed {
            create_parent(path.parent().unwrap())?;
            let path: PathBuf = path.with_file_name(format!("{who}-ok"));
            write(&path).map_err(|err| format!("{who}: {} gave {err:?}", path.display()))?;
        }
        Ok(())
    });

    check("main").unwrap();
    let runtime = runtime().expect("the runtime");
    runtime
        .block_on(async {
            let blocking_check = check.clone();
            let blocking = tokio::task::spawn_blocking(move || blocking_check("blocking"))
                .await
                .unwrap();
            blocking?;
            // A thread made like `panel-pw`, which stays alive while the tasks are counted.
            let (ready_tx, ready) = std::sync::mpsc::channel();
            let (done_tx, done) = std::sync::mpsc::channel::<()>();
            let pw_check = check.clone();
            let pw = spawn_thread("panel-pw", move || {
                let result = pw_check("panel-pw");
                ready_tx.send(result).unwrap();
                let _ = done.recv();
            })
            .unwrap();
            ready.recv().unwrap()?;
            let missing = threads_have_no_new_privs();
            let threads = thread_count();
            drop(done_tx);
            pw.join().unwrap();
            if threads < 3 {
                return Err(format!(
                    "expected the main, blocking and panel-pw threads, saw {threads}"
                ));
            }
            if !missing.is_empty() {
                return Err(format!("tasks without NoNewPrivs: {missing:?}"));
            }
            Ok::<(), String>(())
        })
        .unwrap();
    ExitCode::SUCCESS
}

/// The directory of an allowed file (created beneath the allowed roots, as the services do).
fn create_parent(dir: &Path) -> Result<(), String> {
    std::fs::create_dir_all(dir).map_err(|err| format!("{}: {err}", dir.display()))
}
