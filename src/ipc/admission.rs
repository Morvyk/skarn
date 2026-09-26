//! Who is at the other end of an IPC connection, and whether it may stay (02 §12.2).
//!
//! Only programs of Skarn's own user that run outside a sandbox are trusted: they could edit the
//! config and start anything anyway. A sandboxed application (Flatpak, Snap) is refused unless
//! `[ipc] sandboxed_read` lists it, and then it may only read. So is a peer whose sandbox cannot
//! be told: admission fails closed.
//!
//! Most peers are settled at once on the main thread ([`identify_fast`]): the uid from
//! `SO_PEERCRED`, a pidfd from `SO_PEERPIDFD` (so a pid reused while Skarn looked is noticed),
//! and the mount namespace, read from procfs magic links, which never enter the peer's file
//! systems and so cannot hang. A peer in the same mount namespace as Skarn is a host process. One
//! in another namespace (bubblewrap, a unit with a private mount namespace, a toolbox) needs a
//! look inside its root for `.flatpak-info` ([`identify_sandbox`]), and that can block on a FUSE
//! root, so it runs on a `skarn-ipc-admit` worker thread with a one-second deadline kept by the
//! main thread ([`AdmissionPool`]). At most four workers exist; with four stuck, further slow-path
//! peers are refused at once.
//!
//! Every path is read under a `proc_root` (`/proc` except in tests, where a fixture tree stands
//! in for a sandboxed peer's).

use std::{
    io::Read,
    os::{
        fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd},
        unix::net::UnixStream,
    },
    path::{Path, PathBuf},
};

use rustix::{
    fs::{Mode, OFlags},
    io::Errno,
};
use smithay::reexports::calloop::channel::Sender;
use tracing::warn;

/// At most this many `skarn-ipc-admit` workers run (or hang) at once.
pub const MAX_WORKERS: usize = 4;

/// What a peer is.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PeerKind {
    /// A process of the user outside any sandbox.
    Host,
    /// A Flatpak application (`[Application] name=` and `[Instance] instance-id=` of its
    /// `/.flatpak-info`).
    Flatpak {
        app_id: Option<String>,
        instance: Option<String>,
    },
    /// A Snap application (from its cgroup).
    Snap { name: Option<String> },
    /// Could not tell; treated as sandboxed.
    Unknown { reason: String },
}

impl PeerKind {
    /// For the audit log.
    pub fn as_str(&self) -> &'static str {
        match self {
            PeerKind::Host => "host",
            PeerKind::Flatpak { .. } => "flatpak",
            PeerKind::Snap { .. } => "snap",
            PeerKind::Unknown { .. } => "unknown",
        }
    }

    /// The sandboxed application's id, which `[ipc] sandboxed_read` lists.
    pub fn app_id(&self) -> Option<&str> {
        match self {
            PeerKind::Flatpak { app_id, .. } => app_id.as_deref(),
            PeerKind::Snap { name } => name.as_deref(),
            PeerKind::Host | PeerKind::Unknown { .. } => None,
        }
    }

    pub fn is_sandboxed(&self) -> bool {
        !matches!(self, PeerKind::Host)
    }
}

/// An identified peer.
#[derive(Debug)]
pub struct PeerInfo {
    pub pid: Option<u32>,
    /// `/proc/<pid>/comm`.
    pub program: Option<String>,
    pub kind: PeerKind,
}

/// The main thread's verdict ([`identify_fast`]).
#[derive(Debug)]
pub enum Fast {
    /// A host process: admitted.
    Admit(PeerInfo),
    /// Closed without a word (another user, a peer that went away): why, for the log.
    Refuse(Refusal),
    /// In another mount namespace: [`identify_sandbox`] decides, on a worker.
    SlowPath {
        pid: i32,
        pidfd: Option<OwnedFd>,
        program: Option<String>,
    },
}

/// Why [`identify_fast`] refused a peer.
#[derive(Debug, PartialEq, Eq)]
pub enum Refusal {
    /// It runs as another user.
    OtherUser { uid: u32 },
    /// Its credentials or its process could not be read (it went away).
    Gone(String),
}

/// `SO_PEERPIDFD` (Linux 6.5); the libc crate may not name it.
const SO_PEERPIDFD: libc::c_int = 77;

/// A pidfd of the process at the other end of `stream` (`SO_PEERPIDFD`), `None` on kernels
/// without it.
pub fn peer_pidfd(stream: &UnixStream) -> Option<OwnedFd> {
    let mut fd: libc::c_int = -1;
    let mut len = std::mem::size_of::<libc::c_int>() as libc::socklen_t;
    // SAFETY: `fd` and `len` are valid for writes of the sizes given; the socket is borrowed for
    // the call.
    let ret = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            SO_PEERPIDFD,
            (&mut fd as *mut libc::c_int).cast(),
            &mut len,
        )
    };
    if ret != 0 || fd < 0 {
        return None;
    }
    // SAFETY: the kernel returned a new descriptor that nothing else owns.
    Some(unsafe { OwnedFd::from_raw_fd(fd) })
}

/// Whether the process behind `pidfd` still runs (`pidfd_send_signal(pidfd, 0)`).
pub fn pidfd_alive(pidfd: BorrowedFd<'_>) -> bool {
    // SAFETY: a plain system call on a borrowed descriptor, with no pointers but the null info.
    let ret = unsafe {
        libc::syscall(
            libc::SYS_pidfd_send_signal,
            pidfd.as_raw_fd(),
            0,
            std::ptr::null::<libc::siginfo_t>(),
            0,
        )
    };
    ret == 0
}

/// The mount namespace of `pid` under `proc_root` (`mnt:[4026531841]`), or of this process for
/// `"self"`.
pub fn mount_namespace(proc_root: &Path, pid: &str) -> Option<String> {
    let link = std::fs::read_link(proc_root.join(pid).join("ns/mnt")).ok()?;
    Some(link.to_string_lossy().into_owned())
}

/// `comm` of `pid` under `proc_root`.
fn program(proc_root: &Path, pid: i32) -> Option<String> {
    let comm = std::fs::read_to_string(proc_root.join(pid.to_string()).join("comm")).ok()?;
    Some(comm.trim().to_owned())
}

/// Steps 1–3 of admission, on the main thread (nothing here can block): the uid, the pidfd and
/// the mount namespace, compared with `own_mnt_ns` (this process's, read once at start).
pub fn identify_fast(stream: &UnixStream, own_mnt_ns: Option<&str>, proc_root: &Path, euid: u32) -> Fast {
    let cred = match rustix::net::sockopt::socket_peercred(stream.as_fd()) {
        Ok(cred) => cred,
        Err(err) => return Fast::Refuse(Refusal::Gone(format!("no peer credentials: {err}"))),
    };
    if cred.uid.as_raw() != euid {
        return Fast::Refuse(Refusal::OtherUser { uid: cred.uid.as_raw() });
    }
    let pid = rustix::process::Pid::as_raw(Some(cred.pid));
    let pidfd = peer_pidfd(stream);
    let Some(namespace) = mount_namespace(proc_root, &pid.to_string()) else {
        return Fast::Refuse(Refusal::Gone(format!("process {pid} is gone")));
    };
    if pidfd.as_ref().is_some_and(|pidfd| !pidfd_alive(pidfd.as_fd())) {
        return Fast::Refuse(Refusal::Gone(format!("process {pid} exited")));
    }
    let program = program(proc_root, pid);
    if own_mnt_ns.is_some_and(|own| own == namespace) {
        return Fast::Admit(PeerInfo {
            pid: u32::try_from(pid).ok(),
            program,
            kind: PeerKind::Host,
        });
    }
    Fast::SlowPath { pid, pidfd, program }
}

/// Step 4 of admission, on a worker: looks inside the peer's root for a sandbox's marks. May
/// block (a FUSE root), which is why it never runs on the main thread.
pub fn identify_sandbox(proc_root: &Path, pid: i32, pidfd: Option<BorrowedFd<'_>>) -> PeerKind {
    let process = proc_root.join(pid.to_string());
    let kind = match flatpak_info(&process) {
        Ok(Some(kind)) => kind,
        Ok(None) => match std::fs::read_to_string(process.join("cgroup")) {
            Ok(cgroup) => match snap_name(&cgroup) {
                Some(name) => PeerKind::Snap { name },
                None => PeerKind::Host,
            },
            Err(err) => PeerKind::Unknown {
                reason: format!("cannot read its cgroup: {err}"),
            },
        },
        Err(reason) => PeerKind::Unknown { reason },
    };
    if pidfd.is_some_and(|pidfd| !pidfd_alive(pidfd)) {
        return PeerKind::Unknown {
            reason: "the process exited while it was being identified".into(),
        };
    }
    kind
}

/// `.flatpak-info` in the peer's root: `Ok(Some)` for a Flatpak application, `Ok(None)` when
/// there is none (or its root cannot be entered: not Flatpak, whose roots are ordinary
/// directories), `Err` when the answer is unknown.
fn flatpak_info(process: &Path) -> Result<Option<PeerKind>, String> {
    let dir = match rustix::fs::open(
        process,
        OFlags::PATH | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
    ) {
        Ok(dir) => dir,
        Err(errno) => return Err(format!("cannot open its /proc entry: {errno}")),
    };
    let fd = match rustix::fs::openat(
        &dir,
        "root/.flatpak-info",
        OFlags::RDONLY | OFlags::CLOEXEC,
        Mode::empty(),
    ) {
        Ok(fd) => fd,
        Err(Errno::NOENT | Errno::ACCESS) => return Ok(None),
        Err(errno) => return Err(format!("cannot look for .flatpak-info: {errno}")),
    };
    let mut text = String::new();
    std::fs::File::from(fd)
        .take(64 * 1024)
        .read_to_string(&mut text)
        .map_err(|err| format!("cannot read .flatpak-info: {err}"))?;
    Ok(Some(PeerKind::Flatpak {
        app_id: ini_value(&text, "Application", "name"),
        instance: ini_value(&text, "Instance", "instance-id"),
    }))
}

/// `key=` of `[section]` in a key file.
fn ini_value(text: &str, section: &str, key: &str) -> Option<String> {
    let mut current = "";
    for line in text.lines() {
        let line = line.trim();
        if let Some(name) = line.strip_prefix('[').and_then(|rest| rest.strip_suffix(']')) {
            current = name;
        } else if current == section {
            if let Some((name, value)) = line.split_once('=') {
                if name.trim() == key {
                    return Some(value.trim().to_owned()).filter(|value| !value.is_empty());
                }
            }
        }
    }
    None
}

/// The Snap application of a process whose cgroup has a `/snap.` path: `Some(name)` (the part
/// after `snap.` up to the next `.`), `None` when it is no Snap.
fn snap_name(cgroup: &str) -> Option<Option<String>> {
    let at = cgroup.find("/snap.")?;
    let rest = &cgroup[at + "/snap.".len()..];
    let name = rest.split(['.', '/', '\n']).next().filter(|name| !name.is_empty());
    Some(name.map(str::to_owned))
}

/// A slow-path identification's answer, sent to the main thread: the ticket it was asked under.
pub type Answer = (u64, PeerKind);

/// The `skarn-ipc-admit` workers: one thread per slow-path peer, at most [`MAX_WORKERS`]
/// running (or stuck) at once. A worker's answer comes back through a calloop channel; one that
/// comes after the deadline is dropped, but only then is the worker counted as gone.
#[derive(Debug, Default)]
pub struct AdmissionPool {
    /// Workers started whose answers have not come back.
    busy: usize,
    /// The next ticket.
    next: u64,
}

impl AdmissionPool {
    /// Whether another worker may start.
    pub fn has_room(&self) -> bool {
        self.busy < MAX_WORKERS
    }

    /// Starts a worker identifying `pid`, which answers on `sender` with the returned ticket.
    /// `None` when no worker could be started (all busy, or the thread could not be created).
    pub fn start(
        &mut self,
        proc_root: &Path,
        pid: i32,
        pidfd: Option<&OwnedFd>,
        sender: &Sender<Answer>,
    ) -> Option<u64> {
        if !self.has_room() {
            return None;
        }
        let ticket = self.next;
        let proc_root: PathBuf = proc_root.to_owned();
        let pidfd = match pidfd.map(OwnedFd::try_clone).transpose() {
            Ok(pidfd) => pidfd,
            Err(err) => {
                warn!("cannot duplicate a pidfd for IPC admission: {err}");
                return None;
            }
        };
        let sender = sender.clone();
        let spawned = std::thread::Builder::new()
            .name("skarn-ipc-admit".into())
            .spawn(move || {
                let kind = identify_sandbox(&proc_root, pid, pidfd.as_ref().map(OwnedFd::as_fd));
                // The main loop may be gone (Skarn exiting); nothing to do then.
                let _ = sender.send((ticket, kind));
            });
        match spawned {
            Ok(_) => {
                self.next += 1;
                self.busy += 1;
                Some(ticket)
            }
            Err(err) => {
                warn!("cannot start an IPC admission worker: {err}");
                None
            }
        }
    }

    /// A worker answered (in time or not).
    pub fn finished(&mut self) {
        self.busy = self.busy.saturating_sub(1);
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use std::os::unix::fs::{symlink, PermissionsExt};

    use super::*;

    /// A fixture `/proc` for this process's pid, whose mount namespace is not Skarn's, so its
    /// peers take the slow path: `root/` and `cgroup` are for the test to fill.
    pub(crate) struct FakeProc {
        pub root: PathBuf,
        pub pid: i32,
    }

    impl FakeProc {
        pub(crate) fn new(name: &str) -> FakeProc {
            let root = std::env::temp_dir().join(format!("skarn-proc-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&root);
            let pid = std::process::id() as i32;
            let process = root.join(pid.to_string());
            std::fs::create_dir_all(process.join("ns")).unwrap();
            std::fs::create_dir_all(process.join("root")).unwrap();
            symlink("mnt:[1]", process.join("ns/mnt")).unwrap();
            std::fs::write(process.join("comm"), "sandboxed-app\n").unwrap();
            std::fs::write(process.join("cgroup"), "0::/user.slice/app.slice/app-foo.scope\n").unwrap();
            FakeProc { root, pid }
        }

        pub(crate) fn process(&self) -> PathBuf {
            self.root.join(self.pid.to_string())
        }

        pub(crate) fn flatpak(&self, app_id: &str) {
            std::fs::write(
                self.process().join("root/.flatpak-info"),
                format!(
                    "[Application]\nname={app_id}\nruntime=runtime/org.freedesktop.Platform\n\n\
                     [Instance]\ninstance-id=1234\n"
                ),
            )
            .unwrap();
        }
    }

    impl Drop for FakeProc {
        fn drop(&mut self) {
            let root = self.process().join("root");
            let _ = std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o755));
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    #[test]
    fn a_socket_pair_is_a_host_peer() {
        let (ours, _theirs) = UnixStream::pair().unwrap();
        let own = mount_namespace(Path::new("/proc"), "self");
        assert!(own.is_some());
        let euid = rustix::process::geteuid().as_raw();
        let Fast::Admit(peer) = identify_fast(&ours, own.as_deref(), Path::new("/proc"), euid) else {
            panic!("this process is a host peer");
        };
        assert_eq!(peer.pid, Some(std::process::id()));
        assert_eq!(peer.kind, PeerKind::Host);
        assert!(peer.program.is_some_and(|name| !name.is_empty()));
        // Another user is refused before anything else is looked at.
        assert_eq!(
            match identify_fast(&ours, own.as_deref(), Path::new("/proc"), euid + 1) {
                Fast::Refuse(refusal) => refusal,
                other => panic!("{other:?}"),
            },
            Refusal::OtherUser { uid: euid }
        );
    }

    #[test]
    fn another_mount_namespace_takes_the_slow_path() {
        let fake = FakeProc::new("fast");
        let (ours, _theirs) = UnixStream::pair().unwrap();
        let own = mount_namespace(Path::new("/proc"), "self");
        let euid = rustix::process::geteuid().as_raw();
        let Fast::SlowPath { pid, program, .. } = identify_fast(&ours, own.as_deref(), &fake.root, euid) else {
            panic!("a peer in another mount namespace needs a look inside");
        };
        assert_eq!(pid, fake.pid);
        assert_eq!(program.as_deref(), Some("sandboxed-app"));
    }

    #[test]
    fn sandboxes_are_told_from_their_proc_entries() {
        let fake = FakeProc::new("kinds");
        // A private mount namespace without a sandbox's marks.
        assert_eq!(identify_sandbox(&fake.root, fake.pid, None), PeerKind::Host);

        fake.flatpak("org.example.Shell");
        assert_eq!(
            identify_sandbox(&fake.root, fake.pid, None),
            PeerKind::Flatpak {
                app_id: Some("org.example.Shell".into()),
                instance: Some("1234".into())
            }
        );
        std::fs::remove_file(fake.process().join("root/.flatpak-info")).unwrap();

        std::fs::write(
            fake.process().join("cgroup"),
            "0::/user.slice/user-1000.slice/user@1000.service/app.slice/snap.firefox.firefox-1234.scope\n",
        )
        .unwrap();
        assert_eq!(
            identify_sandbox(&fake.root, fake.pid, None),
            PeerKind::Snap {
                name: Some("firefox".into())
            }
        );

        // A root that cannot be entered (EACCES, a FUSE root of another user) is not Flatpak.
        std::fs::write(fake.process().join("cgroup"), "0::/user.slice\n").unwrap();
        let root = fake.process().join("root");
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o000)).unwrap();
        if rustix::process::geteuid().as_raw() != 0 {
            assert_eq!(identify_sandbox(&fake.root, fake.pid, None), PeerKind::Host);
        }
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o755)).unwrap();

        // A process that is gone is unknown, which is refused.
        assert!(matches!(
            identify_sandbox(&fake.root, fake.pid + 1_000_000, None),
            PeerKind::Unknown { .. }
        ));
        // A cgroup that cannot be read is unknown too.
        std::fs::remove_file(fake.process().join("cgroup")).unwrap();
        assert!(matches!(
            identify_sandbox(&fake.root, fake.pid, None),
            PeerKind::Unknown { .. }
        ));
    }

    #[test]
    fn key_files_and_cgroups_parse() {
        let text = "[Application]\nname = org.a.B\n[Instance]\ninstance-id=7\n[Other]\nname=x\n";
        assert_eq!(ini_value(text, "Application", "name").as_deref(), Some("org.a.B"));
        assert_eq!(ini_value(text, "Instance", "instance-id").as_deref(), Some("7"));
        assert_eq!(ini_value(text, "Instance", "name"), None);
        assert_eq!(snap_name("0::/snap.code.code-1.scope\n"), Some(Some("code".into())));
        assert_eq!(snap_name("0::/snap.\n"), Some(None));
        assert_eq!(snap_name("0::/user.slice\n"), None);
    }

    #[test]
    fn the_peer_pidfd_is_of_a_live_process() {
        let (ours, _theirs) = UnixStream::pair().unwrap();
        // Kernels before 6.5 have no SO_PEERPIDFD; then there is nothing to check.
        if let Some(pidfd) = peer_pidfd(&ours) {
            assert!(pidfd_alive(pidfd.as_fd()));
        }
    }
}
