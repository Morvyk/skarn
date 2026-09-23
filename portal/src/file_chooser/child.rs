//! The file chooser's process (contract §4.1).
//!
//! The chooser runs without arguments in a process group of its own, in `$HOME`. Its stdin is a
//! pipe that gets the request line and is then closed; its stdout a pipe for its one response
//! line; its stderr the portal's (Skarn's log). On the dialog path its Wayland connection is fd
//! 3, the chooser's end of the socket pair whose other end Skarn took as a dialog client
//! (`WAYLAND_SOCKET=3`, no `WAYLAND_DISPLAY`, so nothing in it can open a second, unparented
//! connection); without dialog clients it connects through the `WAYLAND_DISPLAY` it inherits.
//! Nothing else is inherited: whatever flags GBM, PipeWire or zbus opened their fds with, every
//! fd above the chooser's own is closed on exec.
//!
//! It gets SIGTERM when the portal dies, and is spawned from the portal's main thread for that:
//! the death signal follows the thread that spawned it. The first complete line on its stdout is
//! its answer; to end it before, the portal signals its group (SIGTERM, which the chooser does
//! not handle, then SIGKILL after [`KILL_DELAY`]), so that nothing it started outlives it.

use std::io;
use std::os::fd::{AsFd, AsRawFd, OwnedFd, RawFd};
use std::path::{Path, PathBuf};
use std::process::{ExitStatus, Stdio};
use std::time::Duration;

use rustix::process::{Pid, Signal};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdout, Command};
use tokio::task::JoinHandle;
use tokio::time::Instant;

/// How long a chooser has to exit after SIGTERM before its group is killed.
pub const KILL_DELAY: Duration = Duration::from_secs(1);

/// How long a chooser that answered has to exit before it is ended: it writes its state after
/// its answer (bounded by a 200 ms lock), and a window takes a moment to go.
pub const EXIT_GRACE: Duration = Duration::from_secs(5);

/// The most a chooser may write before its line ends: more is no answer.
pub const MAX_OUTPUT: usize = 16 << 20;

/// The fd of the dialog socket in the chooser.
const DIALOG_FD: RawFd = 3;

/// What a chooser's stdout brought.
#[derive(Debug)]
pub enum Output {
    /// A complete line, its `\n` included: the answer.
    Line(Vec<u8>),
    /// The end of its stdout without a complete line.
    Eof,
    /// More than [`MAX_OUTPUT`] bytes without a line's end.
    TooLong,
    /// Reading failed.
    Failed(io::Error),
}

/// A running file chooser. Dropped before it was reaped, its process group is killed.
pub struct Chooser {
    child: Child,
    /// Its pid, which is its process group's.
    group: Pid,
    stdout: BufReader<tokio::io::Take<ChildStdout>>,
    /// What [`Chooser::read_line`] read of an unfinished line.
    line: Vec<u8>,
    /// Writes the request to its stdin and closes it.
    writer: JoinHandle<()>,
    /// Set once it was reaped: its pid, and the group's id, may belong to others from then on.
    exited: Option<ExitStatus>,
}

impl Chooser {
    /// Runs `program` with `request` (one line) on its stdin, and `dialog`, the chooser's end
    /// of a dialog client's socket, as its Wayland connection; without, it connects through
    /// `WAYLAND_DISPLAY`. Must run on the portal's main thread (see the [module docs](self)).
    pub fn spawn(program: &Path, request: String, dialog: Option<OwnedFd>) -> io::Result<Chooser> {
        let mut command = Command::new(program);
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .current_dir(home())
            .process_group(0)
            .kill_on_drop(true);
        match &dialog {
            Some(_) => command
                .env("WAYLAND_SOCKET", DIALOG_FD.to_string())
                .env_remove("WAYLAND_DISPLAY"),
            None => command.env_remove("WAYLAND_SOCKET"),
        };
        // The child's stdio takes fds 0 to 2 before the socket moves to 3.
        let dialog = dialog.map(above_stdio).transpose()?;
        let dialog_fd = dialog.as_ref().map(AsRawFd::as_raw_fd);
        let portal = rustix::process::getpid();
        // SAFETY: `prepare` makes only async-signal-safe calls, and touches no memory of the
        // parent but the two values it is given.
        unsafe {
            command.pre_exec(move || prepare(dialog_fd, portal));
        }
        let mut child = command.spawn()?;
        // The chooser has its copy; the portal keeps none, so the socket closes with it.
        drop(dialog);
        let group = child
            .id()
            .and_then(|pid| Pid::from_raw(pid as i32))
            .ok_or_else(|| io::Error::other("the file chooser exited at once"))?;
        let mut stdin = child.stdin.take().expect("stdin is piped");
        let writer = tokio::spawn(async move {
            // A chooser that exits without reading its request has its reasons, which its
            // answer or its exit status tell.
            if let Err(err) = stdin.write_all(request.as_bytes()).await {
                tracing::debug!("cannot write the request to the file chooser: {err}");
            }
            // Dropping stdin closes it: the chooser reads to its end.
        });
        let stdout = child.stdout.take().expect("stdout is piped");
        Ok(Chooser {
            child,
            group,
            stdout: BufReader::new(stdout.take(MAX_OUTPUT as u64 + 1)),
            line: Vec::new(),
            writer,
            exited: None,
        })
    }

    /// Its process id.
    pub fn pid(&self) -> Pid {
        self.group
    }

    /// Reads its stdout until the first complete line, which is its answer. Cancel-safe: what
    /// was read of a line when the future is dropped stays for the next call.
    pub async fn read_line(&mut self) -> Output {
        match self.stdout.read_until(b'\n', &mut self.line).await {
            Ok(_) if self.line.last() == Some(&b'\n') => Output::Line(std::mem::take(&mut self.line)),
            Ok(_) if self.line.len() > MAX_OUTPUT => Output::TooLong,
            Ok(_) => Output::Eof,
            Err(err) => Output::Failed(err),
        }
    }

    /// Sends `signal` to its process group, unless it was reaped.
    pub fn signal(&self, signal: Signal) {
        if self.exited.is_some() {
            return;
        }
        match rustix::process::kill_process_group(self.group, signal) {
            // Gone already, the leader not yet reaped.
            Ok(()) | Err(rustix::io::Errno::SRCH) => {}
            Err(err) => tracing::warn!("cannot signal the file chooser's process group: {err}"),
        }
    }

    /// Waits for it to exit and reaps it.
    pub async fn wait(&mut self) -> Option<ExitStatus> {
        if self.exited.is_none() {
            match self.child.wait().await {
                Ok(status) => self.exited = Some(status),
                Err(err) => tracing::warn!("cannot wait for the file chooser: {err}"),
            }
        }
        self.exited
    }

    /// Ends it: SIGTERM to its group now, and SIGKILL to what is left of it after
    /// [`KILL_DELAY`]; returns once it is reaped.
    pub async fn end(&mut self) -> Option<ExitStatus> {
        self.signal(Signal::TERM);
        self.kill_at(Instant::now() + KILL_DELAY).await
    }

    /// Waits until `deadline` for it to exit (after the SIGTERM the caller sent), then kills
    /// what is left of its group, which is nothing unless it or a process it started ignored
    /// SIGTERM, and reaps it.
    pub async fn kill_at(&mut self, deadline: Instant) -> Option<ExitStatus> {
        let exited = tokio::time::timeout_at(deadline, self.child.wait()).await;
        if exited.is_err() {
            tracing::warn!("the file chooser did not exit on SIGTERM: killing it");
        }
        // Its pid names its group until it is reaped, and while a member is left; a group whose
        // leader was just reaped is most likely empty, and ESRCH is all this finds.
        match rustix::process::kill_process_group(self.group, Signal::KILL) {
            Ok(()) | Err(rustix::io::Errno::SRCH) => {}
            Err(err) => tracing::warn!("cannot kill the file chooser's process group: {err}"),
        }
        self.wait().await
    }

    /// Waits for a chooser that has answered to exit, ending it after [`EXIT_GRACE`].
    pub async fn exit_within(&mut self, grace: Duration) -> Option<ExitStatus> {
        match tokio::time::timeout(grace, self.wait()).await {
            Ok(status) => status,
            Err(_) => {
                tracing::warn!("the file chooser did not exit within {grace:?} of its answer: ending it");
                self.end().await
            }
        }
    }
}

impl Drop for Chooser {
    fn drop(&mut self) {
        self.writer.abort();
        // The leader has been killed on drop too, but not what it started.
        if self.exited.is_none() {
            let _ = rustix::process::kill_process_group(self.group, Signal::KILL);
        }
    }
}

/// The chooser's working directory: `$HOME`, or `/` without one.
fn home() -> PathBuf {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .filter(|home| home.is_absolute() && home.is_dir())
        .unwrap_or_else(|| PathBuf::from("/"))
}

/// `fd`, moved above the fds 0 to 2 if it is one of them (the portal's stdio closed): the
/// child's stdio would take its place before it moves to fd 3.
fn above_stdio(fd: OwnedFd) -> io::Result<OwnedFd> {
    if fd.as_raw_fd() > 2 {
        return Ok(fd);
    }
    Ok(rustix::io::fcntl_dupfd_cloexec(fd.as_fd(), DIALOG_FD)?)
}

/// Runs in the chooser between fork and exec, after its stdio, working directory and process
/// group are set: the death signal, the dialog socket as fd 3, and close-on-exec for every other
/// fd. Only async-signal-safe calls.
fn prepare(dialog: Option<RawFd>, portal: Pid) -> io::Result<()> {
    // SAFETY: plain system calls on fds and on this process.
    unsafe {
        if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM as libc::c_ulong) != 0 {
            return Err(io::Error::last_os_error());
        }
        // A portal that died before the death signal was set would never send it.
        if libc::getppid() != portal.as_raw_nonzero().get() {
            return Err(io::Error::from_raw_os_error(libc::ESRCH));
        }
        let first_closed = match dialog {
            // dup2 onto itself would keep FD_CLOEXEC.
            Some(DIALOG_FD) => {
                let flags = libc::fcntl(DIALOG_FD, libc::F_GETFD);
                if flags < 0 || libc::fcntl(DIALOG_FD, libc::F_SETFD, flags & !libc::FD_CLOEXEC) < 0 {
                    return Err(io::Error::last_os_error());
                }
                DIALOG_FD + 1
            }
            // The copy dup2 makes is inherited.
            Some(fd) => {
                if libc::dup2(fd, DIALOG_FD) < 0 {
                    return Err(io::Error::last_os_error());
                }
                DIALOG_FD + 1
            }
            None => DIALOG_FD,
        };
        // Close-on-exec rather than closed: std's pipe that reports a failed exec stays open
        // until the exec.
        if libc::close_range(
            first_closed as libc::c_uint,
            libc::c_uint::MAX,
            libc::CLOSE_RANGE_CLOEXEC as libc::c_int,
        ) != 0
        {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::net::UnixStream;

    /// A script running `body`, in `dir`.
    fn script(dir: &Path, body: &str) -> PathBuf {
        let path = dir.join("chooser.sh");
        std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    fn runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
    }

    /// The open fds of process `pid`.
    fn fds(pid: Pid) -> Vec<i32> {
        let mut fds: Vec<i32> = std::fs::read_dir(format!("/proc/{}/fd", pid.as_raw_nonzero()))
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_str().unwrap().parse().unwrap())
            .collect();
        fds.sort_unstable();
        fds
    }

    /// Whether process `pid` is gone (or a zombie nobody reaped yet).
    fn gone(pid: i32) -> bool {
        match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
            Err(_) => true,
            Ok(stat) => stat.rsplit_once(") ").is_some_and(|(_, rest)| rest.starts_with('Z')),
        }
    }

    #[test]
    fn the_request_goes_in_and_the_first_line_comes_out() {
        let dir = tempfile::tempdir().unwrap();
        // The request back as the answer, then a second line nobody reads.
        let program = script(dir.path(), "cat\necho second");
        runtime().block_on(async {
            let mut chooser = Chooser::spawn(&program, "{\"version\":1}\n".into(), None).unwrap();
            match chooser.read_line().await {
                Output::Line(line) => assert_eq!(line, b"{\"version\":1}\n"),
                output => panic!("{output:?}"),
            }
            assert!(chooser.wait().await.unwrap().success());
        });
    }

    #[test]
    fn half_a_line_is_no_answer() {
        let dir = tempfile::tempdir().unwrap();
        let program = script(dir.path(), "printf '{\"version\":1'\nexit 3");
        runtime().block_on(async {
            let mut chooser = Chooser::spawn(&program, String::new(), None).unwrap();
            assert!(matches!(chooser.read_line().await, Output::Eof));
            assert_eq!(chooser.wait().await.unwrap().code(), Some(3));
        });
    }

    #[test]
    fn endless_output_is_no_answer() {
        let dir = tempfile::tempdir().unwrap();
        let program = script(dir.path(), "exec cat /dev/zero");
        runtime().block_on(async {
            let mut chooser = Chooser::spawn(&program, String::new(), None).unwrap();
            assert!(matches!(chooser.read_line().await, Output::TooLong));
            chooser.end().await;
        });
    }

    /// The chooser has its stdio, the dialog socket as fd 3 and no other fd, runs in its own
    /// process group in `$HOME`, with `WAYLAND_SOCKET=3` and no `WAYLAND_DISPLAY`.
    #[test]
    fn the_dialog_socket_is_fd_3_and_nothing_else_leaks() {
        let dir = tempfile::tempdir().unwrap();
        let record = dir.path().join("record");
        let program = script(
            dir.path(),
            &format!(
                "cat > /dev/null\npwd -P > {0}.cwd\nenv > {0}.env\necho > {0}.done\nexec sleep 30",
                record.display()
            ),
        );
        // An fd without close-on-exec, which a library might leave.
        let leaky = UnixStream::pair().unwrap().0;
        rustix::io::fcntl_setfd(&leaky, rustix::io::FdFlags::empty()).unwrap();
        let (_skarn, chooser_end) = UnixStream::pair().unwrap();
        runtime().block_on(async {
            let mut chooser = Chooser::spawn(&program, "{}\n".into(), Some(chooser_end.into())).unwrap();
            let pid = chooser.pid();
            let deadline = std::time::Instant::now() + Duration::from_secs(10);
            // Until the script has become the sleep.
            while !(record.with_extension("done").exists()
                && std::fs::read_to_string(format!("/proc/{}/comm", pid.as_raw_nonzero()))
                    .is_ok_and(|comm| comm.trim() == "sleep"))
            {
                assert!(std::time::Instant::now() < deadline, "the script did not run");
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            assert_eq!(fds(pid), [0, 1, 2, 3]);
            let fd3 = std::fs::read_link(format!("/proc/{}/fd/3", pid.as_raw_nonzero())).unwrap();
            assert!(fd3.to_str().unwrap().starts_with("socket:"), "{fd3:?}");
            let env = std::fs::read_to_string(record.with_extension("env")).unwrap();
            assert!(env.lines().any(|line| line == "WAYLAND_SOCKET=3"), "{env}");
            assert!(!env.lines().any(|line| line.starts_with("WAYLAND_DISPLAY=")), "{env}");
            let cwd = std::fs::read_to_string(record.with_extension("cwd")).unwrap();
            assert_eq!(Path::new(cwd.trim()), std::fs::canonicalize(home()).unwrap());
            assert_eq!(rustix::process::getpgid(Some(pid)).unwrap(), pid);
            chooser.end().await;
        });
        drop(leaky);
    }

    /// A chooser that ignores SIGTERM, and a process it started, are gone a second later.
    #[test]
    fn the_whole_group_ends_within_two_seconds() {
        let dir = tempfile::tempdir().unwrap();
        let pids = dir.path().join("pids");
        let program = script(
            dir.path(),
            &format!(
                "trap '' TERM\nsleep 30 &\necho $$ $! > {0}.tmp\nmv {0}.tmp {0}\nexec sleep 30",
                pids.display()
            ),
        );
        runtime().block_on(async {
            let mut chooser = Chooser::spawn(&program, String::new(), None).unwrap();
            let deadline = std::time::Instant::now() + Duration::from_secs(10);
            while !pids.exists() {
                assert!(std::time::Instant::now() < deadline, "the script did not run");
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            let pids: Vec<i32> = std::fs::read_to_string(&pids)
                .unwrap()
                .split_whitespace()
                .map(|pid| pid.parse().unwrap())
                .collect();
            let started = std::time::Instant::now();
            let status = chooser.end().await.unwrap();
            assert!(started.elapsed() < Duration::from_secs(2), "{:?}", started.elapsed());
            assert_eq!(
                std::os::unix::process::ExitStatusExt::signal(&status),
                Some(libc::SIGKILL)
            );
            // The one it started is reaped by whoever inherited it.
            while !pids.iter().all(|pid| gone(*pid)) {
                assert!(started.elapsed() < Duration::from_secs(2), "{pids:?} still run");
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        });
    }
}
