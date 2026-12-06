//! Finding, starting, watching and stopping a helper process ([`HelperSupervisor`]).

use std::{
    ffi::OsStr,
    io,
    os::{
        fd::{AsRawFd, OwnedFd},
        unix::{fs::PermissionsExt, process::CommandExt},
    },
    path::{Path, PathBuf},
    process::{Child, Stdio},
    sync::Arc,
    time::{Duration, Instant},
};

use rustix::process::{pidfd_open, pidfd_send_signal, Pid, PidfdFlags, Signal};
use smithay::reexports::calloop::{
    generic::Generic,
    timer::{TimeoutAction, Timer},
    Interest, LoopHandle, Mode, PostAction, RegistrationToken,
};
use tracing::{debug, warn};

use super::{
    policy::{Failure, HelperExit, RestartPolicy, Verdict},
    LIBEXECDIR,
};

/// How long a helper told to stop has between SIGTERM and SIGKILL.
pub const KILL_TIMEOUT: Duration = Duration::from_secs(2);

/// The variable naming the helper's end of its link socket (01 §3.2).
#[cfg_attr(not(test), allow(dead_code))] // The panel's helpers (CORE.2, CORE.5).
pub const HELPER_FD_ENV: &str = "SKARN_HELPER_FD";

/// The variable holding Skarn's pid, which the helper checks its parent and its link's peer
/// against (01 §3.2).
#[cfg_attr(not(test), allow(dead_code))] // The panel's helpers (CORE.2, CORE.5).
pub const PID_ENV: &str = "SKARN_PID";

/// What a helper never inherits: it talks to Skarn only over its link, and the programs it runs
/// itself (`qalc`, `curl`) need no display.
#[cfg_attr(not(test), allow(dead_code))] // The panel's helpers (CORE.2, CORE.5).
const NOT_FOR_HELPERS: [&str; 3] = ["WAYLAND_DISPLAY", "DISPLAY", "SKARN_SOCKET"];

/// One kind of helper: where it is found, which exits are final, and what the log calls it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HelperSpec {
    /// Its executable name, in every place it is looked for ("skarn-panel-helper").
    pub binary: &'static str,
    /// The variable naming another binary, for development and tests ("SKARN_PANEL_HELPER").
    pub env_override: &'static str,
    /// The exit codes that say it cannot run in this session: never restarted
    /// ([`RestartPolicy::after_exit`]).
    pub fatal_codes: &'static [i32],
    /// What the log calls it ("the panel helper").
    pub what: &'static str,
}

// ---------------------------------------------------------------------------------------------
// Binary lookup
// ---------------------------------------------------------------------------------------------

/// The helper `name` to start: `$env_var`, `name` next to Skarn's own executable (a dev tree's
/// `target/<profile>/`, where `cargo build --workspace` puts every binary), or the one in
/// [`LIBEXECDIR`], whichever is an executable file first. `None` when there is none.
///
/// `PATH` is never searched: a program named like the helper earlier in `PATH` would get the
/// privileged connection. A relative `$env_var` is taken relative to the directory Skarn was
/// started in, never looked up in `PATH`.
pub fn find_binary(name: &str, env_var: &str) -> Option<PathBuf> {
    let exe_dir = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(Path::to_path_buf));
    let cwd = std::env::current_dir().ok();
    let override_path = resolve_override(std::env::var_os(env_var).as_deref(), cwd.as_deref());
    let found = search(name, override_path.clone(), exe_dir.as_deref(), Path::new(LIBEXECDIR));
    if let Some(path) = override_path.filter(|path| found.as_ref() != Some(path)) {
        warn!(
            "{env_var}={} is not an executable file; looking for {name} elsewhere",
            path.display()
        );
    }
    found
}

/// The path an override variable names: relative to `cwd` unless absolute, `None` when unset or
/// empty.
pub(crate) fn resolve_override(value: Option<&OsStr>, cwd: Option<&Path>) -> Option<PathBuf> {
    let path = Path::new(value.filter(|value| !value.is_empty())?);
    if path.is_absolute() {
        Some(path.to_path_buf())
    } else {
        cwd.map(|cwd| cwd.join(path))
    }
}

/// The first executable of `override_path`, `exe_dir/name` and `libexecdir/name`.
pub(crate) fn search(
    name: &str,
    override_path: Option<PathBuf>,
    exe_dir: Option<&Path>,
    libexecdir: &Path,
) -> Option<PathBuf> {
    override_path
        .into_iter()
        .chain(exe_dir.map(|dir| dir.join(name)))
        .chain([libexecdir.join(name)])
        .find(|path| is_executable(path))
}

/// Whether `path` is a regular file (after symlinks) that someone may execute.
fn is_executable(path: &Path) -> bool {
    std::fs::metadata(path).is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
}

// ---------------------------------------------------------------------------------------------
// Starting and watching
// ---------------------------------------------------------------------------------------------

/// Held while a program is being started. Taking it marks every descriptor Skarn has open, but
/// for stdin, stdout and stderr, close-on-exec, so that the program inherits what is handed to
/// it after that (a helper's link, the portal's socket) and nothing else.
///
/// Skarn opens its own descriptors close-on-exec; the libraries it loads do not always (the
/// NVIDIA driver keeps a pipe that is not), and every program started from the panel, XWayland
/// and the helpers had those as well. It is held until the spawn returned so that, where
/// programs are started from several threads at once (the tests), no other start can take away
/// what this one hands on; Skarn itself starts them all on its main thread.
pub struct Spawning(#[allow(dead_code)] std::sync::MutexGuard<'static, ()>);

/// See [`Spawning`].
pub fn about_to_spawn() -> Spawning {
    static SPAWNING: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let guard = SPAWNING.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    close_strays_on_exec();
    Spawning(guard)
}

/// Marks every open descriptor from 3 on close-on-exec.
fn close_strays_on_exec() {
    // SAFETY: a system call on this process's own descriptor table; with this flag it closes
    // nothing here.
    let marked = unsafe {
        libc::syscall(
            libc::SYS_close_range,
            3 as libc::c_uint,
            libc::c_uint::MAX,
            libc::CLOSE_RANGE_CLOEXEC as libc::c_uint,
        )
    };
    if marked == 0 {
        return;
    }
    // A kernel without the flag (before 5.11): one by one.
    let Ok(entries) = std::fs::read_dir("/proc/self/fd") else {
        return;
    };
    let open: Vec<i32> = entries
        .flatten()
        .filter_map(|entry| entry.file_name().to_str()?.parse().ok())
        .filter(|fd| *fd > 2)
        .collect();
    for fd in open {
        // SAFETY: reading and setting the flags of a descriptor number; one that is closed by
        // now (the directory's own) fails and is left.
        unsafe {
            let flags = libc::fcntl(fd, libc::F_GETFD);
            if flags >= 0 {
                libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC);
            }
        }
    }
}

/// Starts `binary` as a helper with `link` as its end of the link socket (01 §3.2): Skarn's
/// environment without `WAYLAND_DISPLAY`, `DISPLAY` and `SKARN_SOCKET`, then `env` (what every
/// child gets, [`Skarn::child_env`](crate::state::Skarn::child_env), without the same three), then
/// `SKARN_HELPER_FD` naming the socket and `SKARN_PID`. Test overrides Skarn inherited
/// (`SKARN_PANEL_OFFLINE`, the private buses' addresses, ...) pass through unchanged; Skarn never
/// sets them. stdin and stdout are `/dev/null`, stderr is Skarn's own (a panic lands in Skarn's
/// log), and it gets a process group of its own like every child.
///
/// `link` is created close-on-exec, and made inheritable only right before the spawn, as the
/// portal's socket is: no `pre_exec` hook is needed, so `std` keeps spawning through
/// `posix_spawn` and reports a failed `exec` as an error, and every spawn happens on the main
/// thread, so no other child can inherit it in between. Skarn's copy is closed on return, leaving
/// the helper the only holder. The helper sets its own death signal and checks its parent and its
/// peer first thing.
#[cfg_attr(not(test), allow(dead_code))] // The panel's helpers (CORE.2, CORE.5).
pub fn spawn_helper(binary: &Path, link: OwnedFd, env: &[(&str, String)]) -> io::Result<Child> {
    let _spawning = about_to_spawn();
    rustix::io::fcntl_setfd(&link, rustix::io::FdFlags::empty())?;
    let mut command = std::process::Command::new(binary);
    command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::inherit());
    for name in NOT_FOR_HELPERS {
        command.env_remove(name);
    }
    command
        .envs(
            env.iter()
                .filter(|(name, _)| !NOT_FOR_HELPERS.contains(name))
                .map(|(name, value)| (*name, value.as_str())),
        )
        .env(HELPER_FD_ENV, link.as_raw_fd().to_string())
        .env(PID_ENV, std::process::id().to_string())
        .process_group(0)
        .spawn()
}

/// Watches `child` through a pidfd, calling `on_exit` from the event loop once it has exited (the
/// source then goes away). The pidfd is returned for signals: sent through it, a pid the kernel
/// has reused never gets one.
pub fn watch_exit<D: 'static>(
    handle: &LoopHandle<'static, D>,
    child: &Child,
    mut on_exit: impl FnMut(&mut D) + 'static,
) -> io::Result<Arc<OwnedFd>> {
    let pidfd = Arc::new(pidfd_open(Pid::from_child(child), PidfdFlags::empty())?);
    let exit = Generic::new(pidfd.clone(), Interest::READ, Mode::Level);
    handle
        .insert_source(exit, move |_, _, state| {
            on_exit(state);
            Ok(PostAction::Remove)
        })
        .map_err(|err| io::Error::other(err.error))?;
    Ok(pidfd)
}

/// A helper process Skarn started and has not reaped yet, with what its owner keeps for it
/// (`extra`: the portal's Wayland client, say).
#[derive(Debug)]
pub struct HelperProcess<X> {
    /// Tells this process's callbacks from those of the one before or after it.
    pub serial: u64,
    pub child: Child,
    /// The process's pidfd: the event loop watches it for the exit ([`watch_exit`]), and signals
    /// go through it, so a pid the kernel has reused never gets one.
    pub pidfd: Arc<OwnedFd>,
    /// When it was started, for the log.
    pub started: Instant,
    /// The timer following SIGTERM up with SIGKILL, once it was told to stop.
    pub kill_timer: Option<RegistrationToken>,
    /// What the log calls it ([`HelperSpec::what`]).
    pub what: &'static str,
    /// What the owner keeps for this process.
    pub extra: X,
}

impl<X: 'static> HelperProcess<X> {
    /// A process of `spec` just started and watched through `pidfd`.
    pub fn new(spec: &HelperSpec, serial: u64, child: Child, pidfd: Arc<OwnedFd>, extra: X) -> Self {
        HelperProcess {
            serial,
            child,
            pidfd,
            started: Instant::now(),
            kill_timer: None,
            what: spec.what,
            extra,
        }
    }

    /// Asks the process to stop: SIGTERM now, SIGKILL after [`KILL_TIMEOUT`] if it is still
    /// there ([`HelperSupervisor::kill`] on the supervisor `access` finds).
    pub fn terminate<D: 'static>(
        &mut self,
        handle: &LoopHandle<'static, D>,
        access: fn(&mut D) -> &mut HelperSupervisor<X>,
    ) {
        if self.kill_timer.is_some() {
            return;
        }
        self.signal_term();
        let serial = self.serial;
        match handle.insert_source(Timer::from_duration(KILL_TIMEOUT), move |_, _, state| {
            access(state).kill(serial);
            TimeoutAction::Drop
        }) {
            Ok(timer) => self.kill_timer = Some(timer),
            Err(err) => warn!("cannot arm the SIGKILL timer of {}: {}", self.what, err.error),
        }
    }

    /// SIGTERM, without a follow-up.
    fn signal_term(&self) {
        if let Err(err) = pidfd_send_signal(&*self.pidfd, Signal::TERM) {
            debug!(pid = self.child.id(), "cannot send SIGTERM to {}: {err}", self.what);
        }
    }

    /// Reaps the process, which has exited (its pidfd is readable), dropping its kill timer; its
    /// owner's `extra` comes back to be let go of.
    pub fn reap<D>(mut self, handle: &LoopHandle<'static, D>) -> (HelperExit, X) {
        if let Some(timer) = self.kill_timer.take() {
            handle.remove(timer);
        }
        let exit = match self.child.wait() {
            Ok(status) => HelperExit::from(status),
            Err(err) => {
                warn!(pid = self.child.id(), "cannot reap {}: {err}", self.what);
                HelperExit::Code(1)
            }
        };
        (exit, self.extra)
    }
}

// ---------------------------------------------------------------------------------------------
// The supervisor
// ---------------------------------------------------------------------------------------------

/// What a helper process is doing.
#[derive(Debug)]
pub enum ProcState<X> {
    /// Skarn has not started it yet (the configuration is applied before the helpers are started);
    /// the switch is only recorded.
    Idle,
    /// Switched off.
    Disabled,
    /// It runs.
    Running(HelperProcess<X>),
    /// It ended and waits for the restart timer.
    Backoff {
        /// The restart timer.
        timer: RegistrationToken,
    },
    /// Given up on until it is switched off and on again.
    Failed(Failure),
}

/// What follows the end of a helper ([`HelperSupervisor::after_exit`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AfterExit {
    /// It is restarted after this delay: the supervisor is in `Backoff`.
    Backoff(Duration),
    /// It is to be restarted at once: no timer could be armed (the policy still bounds the
    /// restarts).
    RestartNow,
    /// It is given up on: the owner enters `Failed`, doing what that means for it.
    Failed(Failure),
}

/// The process part of a helper's supervision: its state, whether it is switched on, its
/// restart history, the processes told to stop and not reaped yet. What starting a process means
/// (its socket, its client, its link) is the owner's, which calls in here for the rest.
#[derive(Debug)]
pub struct HelperSupervisor<X> {
    /// Which helper this is.
    pub spec: HelperSpec,
    pub state: ProcState<X>,
    /// The configuration's switch for it.
    pub enabled: bool,
    pub policy: RestartPolicy,
    /// Processes told to stop by switching the helper off, kept until they are reaped.
    pub stopping: Vec<HelperProcess<X>>,
    /// The serial of the last process started.
    pub serial: u64,
}

impl<X: 'static> HelperSupervisor<X> {
    /// An `Idle` supervisor of `spec`, switched on or off.
    pub fn new(spec: HelperSpec, enabled: bool) -> Self {
        HelperSupervisor {
            spec,
            state: ProcState::Idle,
            enabled,
            policy: RestartPolicy::default(),
            stopping: Vec::new(),
            serial: 0,
        }
    }

    /// Whether the helper has not been started yet.
    pub fn is_idle(&self) -> bool {
        matches!(self.state, ProcState::Idle)
    }

    /// Whether it waits for the restart timer.
    pub fn is_backing_off(&self) -> bool {
        matches!(self.state, ProcState::Backoff { .. })
    }

    /// The binary to start ([`find_binary`]).
    pub fn binary(&self) -> Option<PathBuf> {
        find_binary(self.spec.binary, self.spec.env_override)
    }

    /// The serial of a process about to be started.
    pub fn next_serial(&mut self) -> u64 {
        self.serial += 1;
        self.serial
    }

    /// Takes the running process out if it is the one with `serial` (it exited); the state is
    /// `Idle` until the caller decides what follows.
    pub fn take_running(&mut self, serial: u64) -> Option<HelperProcess<X>> {
        match std::mem::replace(&mut self.state, ProcState::Idle) {
            ProcState::Running(process) if process.serial == serial => Some(process),
            state => {
                self.state = state;
                None
            }
        }
    }

    /// Takes the stopping process with `serial` out (it exited).
    pub fn take_stopping(&mut self, serial: u64) -> Option<HelperProcess<X>> {
        let index = self.stopping.iter().position(|process| process.serial == serial)?;
        Some(self.stopping.swap_remove(index))
    }

    /// The running process.
    pub fn running_mut(&mut self) -> Option<&mut HelperProcess<X>> {
        match &mut self.state {
            ProcState::Running(process) => Some(process),
            _ => None,
        }
    }

    /// The running or stopping process with `serial`.
    pub fn process_mut(&mut self, serial: u64) -> Option<&mut HelperProcess<X>> {
        let running = match &mut self.state {
            ProcState::Running(process) => Some(process),
            _ => None,
        };
        running
            .into_iter()
            .chain(self.stopping.iter_mut())
            .find(|process| process.serial == serial)
    }

    /// Enters `Disabled`: a running process is told to stop ([`HelperProcess::terminate`]) and
    /// kept until it is reaped, a pending restart is dropped. `access` finds this supervisor
    /// again from the event loop's data.
    pub fn stop<D: 'static>(&mut self, handle: &LoopHandle<'static, D>, access: fn(&mut D) -> &mut Self) {
        match std::mem::replace(&mut self.state, ProcState::Disabled) {
            ProcState::Running(mut process) => {
                process.terminate(handle, access);
                self.stopping.push(process);
            }
            ProcState::Backoff { timer } => handle.remove(timer),
            ProcState::Idle | ProcState::Disabled | ProcState::Failed(_) => {}
        }
    }

    /// The process with `serial` did not stop within [`KILL_TIMEOUT`] of SIGTERM: SIGKILL.
    pub fn kill(&mut self, serial: u64) {
        let Some(process) = self.process_mut(serial) else {
            return;
        };
        // This timer is the one firing: it goes away on its own.
        process.kill_timer = None;
        warn!(
            pid = process.child.id(),
            "{} did not stop within {} s; killing it",
            process.what,
            KILL_TIMEOUT.as_secs()
        );
        if let Err(err) = pidfd_send_signal(&*process.pidfd, Signal::KILL) {
            debug!(pid = process.child.id(), "cannot kill {}: {err}", process.what);
        }
    }

    /// Compositor exit: SIGTERM to every process, running or stopping, without waiting.
    pub fn terminate_all(&self) {
        let running = match &self.state {
            ProcState::Running(process) => Some(process),
            _ => None,
        };
        for process in running.into_iter().chain(&self.stopping) {
            process.signal_term();
        }
    }

    /// The helper ended with `exit` (or never started): the policy decides, with the spec's
    /// fatal codes. A restart enters `Backoff` with a timer calling `on_restart`; a failure is
    /// left to the caller, which enters `Failed`.
    pub fn after_exit<D: 'static>(
        &mut self,
        handle: &LoopHandle<'static, D>,
        exit: HelperExit,
        mut on_restart: impl FnMut(&mut D) + 'static,
    ) -> AfterExit {
        match self.policy.after_exit(exit, Instant::now(), self.spec.fatal_codes) {
            Verdict::Restart(delay) => {
                let timer = handle.insert_source(Timer::from_duration(delay), move |_, _, state| {
                    on_restart(state);
                    TimeoutAction::Drop
                });
                match timer {
                    Ok(timer) => {
                        self.state = ProcState::Backoff { timer };
                        AfterExit::Backoff(delay)
                    }
                    Err(err) => {
                        warn!(
                            "cannot delay the restart of {}, restarting it now: {}",
                            self.spec.what, err.error
                        );
                        AfterExit::RestartNow
                    }
                }
            }
            Verdict::Fail(failure) => AfterExit::Failed(failure),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::io::{BufRead, BufReader};

    use rustix::net::{socketpair, sockopt::Timeout, AddressFamily, RecvFlags, SocketFlags, SocketType};
    use smithay::reexports::calloop::EventLoop;

    use super::*;

    const PANEL: HelperSpec = HelperSpec {
        binary: "skarn-panel-helper",
        env_override: "SKARN_PANEL_HELPER",
        fatal_codes: &[2],
        what: "the panel helper",
    };

    /// A directory of its own under the system's temporary directory.
    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("skarn-test-helpers-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// Creates `dir/name` (and `dir`) as a shell script with the permission bits `mode`.
    fn script(dir: &Path, name: &str, mode: u32, body: &str) -> PathBuf {
        std::fs::create_dir_all(dir).unwrap();
        let path = dir.join(name);
        std::fs::write(&path, format!("#!/bin/sh\n{body}")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
        path
    }

    /// Runs `spawn` until it did not fail with ETXTBSY: a script just written may still be open
    /// in a child another test forked and has not exec'd yet.
    fn retry_busy(mut spawn: impl FnMut() -> io::Result<Child>) -> Child {
        for _ in 0..100 {
            match spawn() {
                Err(err) if err.raw_os_error() == Some(libc::ETXTBSY) => std::thread::sleep(Duration::from_millis(10)),
                result => return result.expect("the stand-in helper starts"),
            }
        }
        panic!("the script stayed busy");
    }

    #[test]
    fn a_helper_is_looked_for_in_three_places_never_in_path() {
        let root = temp_dir("lookup");
        let exe_dir = root.join("target/debug");
        let libexec = root.join("lib/skarn");
        let elsewhere = root.join("elsewhere");
        std::fs::create_dir_all(&exe_dir).unwrap();
        std::fs::create_dir_all(&libexec).unwrap();
        let lookup = |name: &str, override_path: Option<&str>| {
            let override_path = resolve_override(override_path.map(OsStr::new), Some(&root));
            search(name, override_path, Some(&exe_dir), &libexec)
        };
        let name = PANEL.binary;

        assert_eq!(lookup(name, None), None, "nothing installed");
        // A bare name is never searched in PATH (where `sh` would be found), neither as the
        // override nor as the helper's own name.
        assert_eq!(lookup(name, Some("sh")), None);
        assert_eq!(lookup("sh", None), None);

        let installed = script(&libexec, name, 0o755, "");
        assert_eq!(lookup(name, None), Some(installed.clone()));
        // Each helper is found under its own name only.
        assert_eq!(lookup("skarn-auth", None), None);

        // The dev tree's sibling wins over the installed one, but only when it can run.
        let sibling = script(&exe_dir, name, 0o644, "");
        assert_eq!(lookup(name, None), Some(installed.clone()));
        std::fs::set_permissions(&sibling, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(lookup(name, None), Some(sibling.clone()));

        // The override wins when it is an executable, relative to where Skarn was started or
        // absolute; empty means unset, and anything else lets the search go on.
        let custom = script(&elsewhere, "probe", 0o700, "");
        assert_eq!(lookup(name, Some(custom.to_str().unwrap())), Some(custom.clone()));
        assert_eq!(lookup(name, Some("elsewhere/probe")), Some(custom.clone()));
        assert_eq!(lookup(name, Some("")), Some(sibling.clone()));
        assert_eq!(lookup(name, Some("elsewhere/missing")), Some(sibling.clone()));
        assert_eq!(lookup(name, Some("elsewhere")), Some(sibling.clone()), "a directory");

        // A directory named like the helper does not count.
        std::fs::remove_file(&sibling).unwrap();
        std::fs::create_dir(&sibling).unwrap();
        assert_eq!(lookup(name, None), Some(installed));
        assert!(Path::new(LIBEXECDIR).is_absolute(), "{LIBEXECDIR}");

        // The real lookup reads the override from the environment; a variable nobody sets
        // leaves the other two places, where a name nobody installs is not found.
        assert_eq!(
            find_binary("skarn-test-helper-nobody-installs", "SKARN_TEST_UNSET_HELPER"),
            None
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_helper_gets_its_link_and_skarns_pid_but_no_display() {
        let root = temp_dir("spawn");
        let out = root.join("out");
        let binary = script(
            &root,
            "helper",
            0o755,
            r#"{
    echo "link=$(readlink /proc/self/fd/$SKARN_HELPER_FD)"
    echo "pid=$SKARN_PID"
    echo "wayland=${WAYLAND_DISPLAY-unset} display=${DISPLAY-unset} socket=${SKARN_SOCKET-unset}"
    echo "desktop=$XDG_CURRENT_DESKTOP"
} > "$SKARN_TEST_OUT"
"#,
        );
        let env = [
            ("XDG_CURRENT_DESKTOP", "skarn".to_string()),
            // What every child gets, but a helper must not.
            ("SKARN_SOCKET", "/run/skarn.sock".to_string()),
            ("DISPLAY", ":7".to_string()),
            ("SKARN_TEST_OUT", out.display().to_string()),
        ];
        let mut skarn_end = None;
        let mut link_name = None;
        let mut child = retry_busy(|| {
            let (ours, theirs) = socketpair(AddressFamily::UNIX, SocketType::SEQPACKET, SocketFlags::CLOEXEC, None)?;
            link_name = Some(std::fs::read_link(format!("/proc/self/fd/{}", theirs.as_raw_fd())).unwrap());
            skarn_end = Some(ours);
            spawn_helper(&binary, theirs, &env)
        });
        assert!(child.wait().unwrap().success());

        let seen = std::fs::read_to_string(&out).unwrap();
        assert_eq!(
            seen,
            format!(
                "link={}\npid={}\nwayland=unset display=unset socket=unset\ndesktop=skarn\n",
                link_name.unwrap().display(),
                std::process::id()
            )
        );
        // Skarn kept no copy of the helper's end: with the helper gone, the link is. A child
        // another test forks holds a copy of it until it executes its program, hence the wait.
        let skarn_end = skarn_end.unwrap();
        rustix::net::sockopt::set_socket_timeout(&skarn_end, Timeout::Recv, Some(Duration::from_secs(5))).unwrap();
        let mut buffer = [0u8; 8];
        let (read, _) = rustix::net::recv(&skarn_end, &mut buffer, RecvFlags::empty()).unwrap();
        assert_eq!(read, 0, "end of file");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// The event loop's data in the tests below: the supervisor itself, and what its callbacks
    /// saw.
    #[derive(Debug)]
    struct Data {
        supervisor: HelperSupervisor<&'static str>,
        exited: Vec<(u64, HelperExit, &'static str)>,
        restarts: usize,
    }

    fn supervisor_of(data: &mut Data) -> &mut HelperSupervisor<&'static str> {
        &mut data.supervisor
    }

    /// Starts `sh -c body` as the running process, watched like a helper, once the shell has
    /// run `setup` (a trap set before the test signals it).
    fn start(event_loop: &EventLoop<'static, Data>, data: &mut Data, setup: &str, body: &str) {
        let mut child = std::process::Command::new("/bin/sh")
            .args(["-c", &format!("{setup}; echo ready; {body}")])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut ready = String::new();
        BufReader::new(child.stdout.take().unwrap())
            .read_line(&mut ready)
            .unwrap();
        assert_eq!(ready, "ready\n");
        let serial = data.supervisor.next_serial();
        let handle = event_loop.handle();
        let pidfd = watch_exit(&event_loop.handle(), &child, move |data: &mut Data| {
            let process = data
                .supervisor
                .take_running(serial)
                .or_else(|| data.supervisor.take_stopping(serial))
                .expect("a process of this supervisor");
            let (exit, extra) = process.reap(&handle);
            data.exited.push((serial, exit, extra));
        })
        .unwrap();
        data.supervisor.state = ProcState::Running(HelperProcess::new(&PANEL, serial, child, pidfd, "extra"));
    }

    /// Dispatches until `done` or 10 s.
    fn dispatch_until(event_loop: &mut EventLoop<'static, Data>, data: &mut Data, done: impl Fn(&Data) -> bool) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !done(data) && Instant::now() < deadline {
            event_loop.dispatch(Some(Duration::from_millis(50)), data).unwrap();
        }
    }

    #[test]
    fn a_stopped_helper_that_ignores_sigterm_is_killed_after_2_s() {
        let mut event_loop = EventLoop::<Data>::try_new().unwrap();
        let mut data = Data {
            supervisor: HelperSupervisor::new(PANEL, true),
            exited: Vec::new(),
            restarts: 0,
        };
        assert!(data.supervisor.is_idle());
        start(&event_loop, &mut data, "trap '' TERM", "read line");
        let handle = event_loop.handle();
        let started = Instant::now();
        data.supervisor.stop(&handle, supervisor_of);
        assert!(matches!(data.supervisor.state, ProcState::Disabled));
        assert_eq!(data.supervisor.stopping.len(), 1, "kept until reaped");

        dispatch_until(&mut event_loop, &mut data, |data| !data.exited.is_empty());
        assert_eq!(data.exited, [(1, HelperExit::Signal(libc::SIGKILL), "extra")]);
        assert!(started.elapsed() >= KILL_TIMEOUT, "SIGTERM was ignored for 2 s");
        assert!(data.supervisor.stopping.is_empty());
    }

    #[test]
    fn an_ended_helper_backs_off_then_restarts_and_a_fatal_code_fails() {
        let mut event_loop = EventLoop::<Data>::try_new().unwrap();
        let handle = event_loop.handle();
        let mut data = Data {
            supervisor: HelperSupervisor::new(PANEL, true),
            exited: Vec::new(),
            restarts: 0,
        };
        start(&event_loop, &mut data, ":", "exit 3");
        dispatch_until(&mut event_loop, &mut data, |data| !data.exited.is_empty());
        assert_eq!(data.exited, [(1, HelperExit::Code(3), "extra")]);

        // 3 is not the panel helper's fatal code: restarted after 1 s.
        let after = data
            .supervisor
            .after_exit(&handle, HelperExit::Code(3), |data: &mut Data| data.restarts += 1);
        assert_eq!(after, AfterExit::Backoff(Duration::from_secs(1)));
        assert!(data.supervisor.is_backing_off());
        dispatch_until(&mut event_loop, &mut data, |data| data.restarts > 0);
        assert_eq!(data.restarts, 1);

        // 2 is: given up on, and the state is the caller's to set.
        let after = data
            .supervisor
            .after_exit(&handle, HelperExit::Code(2), |data: &mut Data| data.restarts += 1);
        assert_eq!(after, AfterExit::Failed(Failure::FatalExit(2)));

        // Switching off during the backoff drops the pending restart.
        data.supervisor
            .after_exit(&handle, HelperExit::Code(1), |data: &mut Data| data.restarts += 1);
        assert!(data.supervisor.is_backing_off());
        data.supervisor.stop(&handle, supervisor_of);
        event_loop
            .dispatch(Some(Duration::from_millis(2500)), &mut data)
            .unwrap();
        assert_eq!(data.restarts, 1, "the restart was dropped");
        assert!(matches!(data.supervisor.state, ProcState::Disabled));
    }

    #[test]
    fn exit_statuses_become_codes_and_signals() {
        use std::os::unix::process::ExitStatusExt;
        use std::process::ExitStatus;

        assert_eq!(HelperExit::from(ExitStatus::from_raw(2 << 8)), HelperExit::Code(2));
        assert_eq!(
            HelperExit::from(ExitStatus::from_raw(libc::SIGTERM)),
            HelperExit::Signal(libc::SIGTERM)
        );
        assert_eq!(HelperExit::NotStarted.to_string(), "not started");
        let mut child = std::process::Command::new("/bin/true").spawn().unwrap();
        assert_eq!(HelperExit::from(child.wait().unwrap()), HelperExit::Code(0));
    }
}
